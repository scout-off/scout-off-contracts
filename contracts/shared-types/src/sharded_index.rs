//! Bounded, paginated sharded index shared by registration, scout_access and
//! verification.
//!
//! A logical collection is split into dense shards of at most [`SHARD_CAP`]
//! entries. Every shard is stored under its own persistent key, so no single
//! ledger entry grows with total collection size. Metadata tracks the live
//! length and shard count, and a per-member position key records `(shard, slot)`
//! so removal swaps in the globally-last member in O(1) without scanning.
//!
//! Because shards are dense (every shard except the last holds exactly
//! `SHARD_CAP` entries), a page at item offset `offset` seeks directly to
//! `shard = offset / SHARD_CAP`, `slot = offset % SHARD_CAP` and reads only the
//! shards overlapping the requested page. No already-consumed shard is read.

use crate::{ShardedIndexMeta, ShardedIndexPos};
use soroban_sdk::{Env, IntoVal, TryFromVal, Val, Vec};

/// Hard per-shard entry cap. Each shard is a separate persistent ledger entry,
/// keeping its encoded size far below Soroban's ~64 KB entry ceiling even for
/// 32-byte Address elements.
pub const SHARD_CAP: u32 = 64;

/// Contract-specific key mapping for one logical sharded index.
///
/// Each contract implements this once per migrated index, mapping its own
/// `DataKey` enum to the meta, shard, and per-member position storage slots.
pub trait ShardedIndexSpec {
    type Key: IntoVal<Env, Val>;
    type Id;
    type Item: IntoVal<Env, Val> + TryFromVal<Env, Val> + Clone + PartialEq;

    fn meta_key(id: &Self::Id) -> Self::Key;
    fn shard_key(id: &Self::Id, shard: u32) -> Self::Key;
    fn pos_key(id: &Self::Id, item: &Self::Item) -> Self::Key;
}

fn read_meta<S: ShardedIndexSpec>(env: &Env, id: &S::Id) -> ShardedIndexMeta {
    if let Some(meta) = env.storage().persistent().get(&S::meta_key(id)) {
        return meta;
    }
    // Single-shard indexes omit the meta entry: every small index (such as a
    // player's inbound contacts) then needs only its shard key, keeping
    // multi-index writes within Soroban's ledger-entry footprint limit.
    let shard0: Vec<S::Item> = env
        .storage()
        .persistent()
        .get(&S::shard_key(id, 0))
        .unwrap_or_else(|| Vec::new(env));
    if shard0.is_empty() {
        ShardedIndexMeta {
            len: 0,
            shard_count: 0,
        }
    } else {
        ShardedIndexMeta {
            len: shard0.len(),
            shard_count: 1,
        }
    }
}

fn store_meta<S: ShardedIndexSpec>(
    env: &Env,
    id: &S::Id,
    meta: &ShardedIndexMeta,
    ttl_min: u32,
    ttl_max: u32,
) {
    let key = S::meta_key(id);
    if meta.len == 0 || meta.shard_count <= 1 {
        env.storage().persistent().remove(&key);
    } else {
        env.storage().persistent().set(&key, meta);
        env.storage()
            .persistent()
            .extend_ttl(&key, ttl_min, ttl_max);
    }
}

fn read_shard<S: ShardedIndexSpec>(env: &Env, id: &S::Id, shard: u32) -> Vec<S::Item> {
    env.storage()
        .persistent()
        .get(&S::shard_key(id, shard))
        .unwrap_or_else(|| Vec::new(env))
}

fn write_shard<S: ShardedIndexSpec>(
    env: &Env,
    id: &S::Id,
    shard: u32,
    items: &Vec<S::Item>,
    ttl_min: u32,
    ttl_max: u32,
) {
    let key = S::shard_key(id, shard);
    env.storage().persistent().set(&key, items);
    env.storage()
        .persistent()
        .extend_ttl(&key, ttl_min, ttl_max);
}

fn read_pos<S: ShardedIndexSpec>(env: &Env, id: &S::Id, item: &S::Item) -> Option<ShardedIndexPos> {
    env.storage().persistent().get(&S::pos_key(id, item))
}

fn write_pos<S: ShardedIndexSpec>(
    env: &Env,
    id: &S::Id,
    item: &S::Item,
    pos: &ShardedIndexPos,
    ttl_min: u32,
    ttl_max: u32,
) {
    let key = S::pos_key(id, item);
    env.storage().persistent().set(&key, pos);
    env.storage()
        .persistent()
        .extend_ttl(&key, ttl_min, ttl_max);
}

/// Number of live members in `id`.
pub fn len<S: ShardedIndexSpec>(env: &Env, id: &S::Id, ttl_min: u32, ttl_max: u32) -> u32 {
    let meta = read_meta::<S>(env, id);
    if meta.len > 0 {
        let meta_key = S::meta_key(id);
        if env.storage().persistent().has(&meta_key) {
            env.storage()
                .persistent()
                .extend_ttl(&meta_key, ttl_min, ttl_max);
        } else {
            let shard_key = S::shard_key(id, 0);
            env.storage()
                .persistent()
                .extend_ttl(&shard_key, ttl_min, ttl_max);
        }
    }
    meta.len
}

fn find_in_shard0<S: ShardedIndexSpec>(env: &Env, id: &S::Id, item: &S::Item) -> Option<u32> {
    let shard: Vec<S::Item> = env
        .storage()
        .persistent()
        .get(&S::shard_key(id, 0))
        .unwrap_or_else(|| Vec::new(env));
    for i in 0..shard.len() {
        if &shard.get(i).unwrap() == item {
            return Some(i);
        }
    }
    None
}

/// Whether `item` is currently a member of `id`.
pub fn contains<S: ShardedIndexSpec>(env: &Env, id: &S::Id, item: &S::Item) -> bool {
    if read_pos::<S>(env, id, item).is_some() {
        return true;
    }
    // Shard 0 omits position keys to keep small indexes at one ledger entry
    // (important for multi-index transactions' footprint); it is bounded by
    // SHARD_CAP so this lookup is constant-time.
    find_in_shard0::<S>(env, id, item).is_some()
}

/// Look up one member by its position key in O(1) storage reads.
pub fn get<S: ShardedIndexSpec>(
    env: &Env,
    id: &S::Id,
    item: &S::Item,
    ttl_min: u32,
    ttl_max: u32,
) -> Option<S::Item> {
    if let Some(pos) = read_pos::<S>(env, id, item) {
        let key = S::shard_key(id, pos.shard);
        let shard: Vec<S::Item> = env.storage().persistent().get(&key)?;
        let value = shard.get(pos.slot)?;
        env.storage()
            .persistent()
            .extend_ttl(&key, ttl_min, ttl_max);
        return Some(value);
    }
    if find_in_shard0::<S>(env, id, item).is_none() {
        return None;
    }
    let key = S::shard_key(id, 0);
    let shard: Vec<S::Item> = env.storage().persistent().get(&key)?;
    let slot = find_in_shard0::<S>(env, id, item)?;
    let value = shard.get(slot)?;
    env.storage()
        .persistent()
        .extend_ttl(&key, ttl_min, ttl_max);
    Some(value)
}

/// Append `item` to `id`. Returns `false` without writing if it is already a
/// member. Touches only the tail shard, metadata and one position entry.
pub fn insert<S: ShardedIndexSpec>(
    env: &Env,
    id: &S::Id,
    item: &S::Item,
    ttl_min: u32,
    ttl_max: u32,
) -> bool {
    if contains::<S>(env, id, item) {
        return false;
    }
    let mut meta = read_meta::<S>(env, id);
    let shard_idx = meta.len / SHARD_CAP;
    let mut shard = read_shard::<S>(env, id, shard_idx);
    // Defensive: never append past the hard cap even if a caller's legacy
    // state was partially migrated.
    if shard.len() >= SHARD_CAP {
        return false;
    }
    let slot = shard.len();
    shard.push_back(item.clone());
    write_shard::<S>(env, id, shard_idx, &shard, ttl_min, ttl_max);
    meta.len = meta.len.saturating_add(1);
    if meta.shard_count <= shard_idx {
        meta.shard_count = shard_idx.saturating_add(1);
    }
    store_meta::<S>(env, id, &meta, ttl_min, ttl_max);
    if shard_idx > 0 {
        write_pos::<S>(
            env,
            id,
            item,
            &ShardedIndexPos {
                shard: shard_idx,
                slot,
            },
            ttl_min,
            ttl_max,
        );
    }
    true
}

/// Append several items to the same index, coalescing the metadata and tail
/// shard writes into one update per touched shard. Duplicates are skipped.
/// Returns the number of newly added members.
pub fn insert_many<S: ShardedIndexSpec>(
    env: &Env,
    id: &S::Id,
    items: &Vec<S::Item>,
    ttl_min: u32,
    ttl_max: u32,
) -> u32 {
    if items.is_empty() {
        return 0;
    }
    let mut meta = read_meta::<S>(env, id);
    let mut added = 0u32;
    let mut current_shard_idx = u32::MAX;
    let mut current_shard = Vec::new(env);
    let mut dirty = false;

    let flush = |env: &Env,
                 id: &S::Id,
                 shard_idx: u32,
                 shard: &Vec<S::Item>,
                 ttl_min: u32,
                 ttl_max: u32| {
        if shard_idx != u32::MAX {
            write_shard::<S>(env, id, shard_idx, shard, ttl_min, ttl_max);
        }
    };

    for i in 0..items.len() {
        let item = items.get(i).unwrap();
        if contains::<S>(env, id, &item) {
            continue;
        }
        let mut shard_idx = if meta.len == 0 {
            0
        } else if meta.len % SHARD_CAP == 0 {
            meta.len / SHARD_CAP
        } else {
            meta.len / SHARD_CAP
        };
        if dirty && shard_idx != current_shard_idx {
            flush(env, id, current_shard_idx, &current_shard, ttl_min, ttl_max);
            current_shard = Vec::new(env);
        }
        if !dirty || shard_idx != current_shard_idx {
            current_shard_idx = shard_idx;
            current_shard = read_shard::<S>(env, id, shard_idx);
        }
        if current_shard.len() >= SHARD_CAP {
            flush(env, id, current_shard_idx, &current_shard, ttl_min, ttl_max);
            current_shard_idx = current_shard_idx.saturating_add(1);
            shard_idx = current_shard_idx;
            current_shard = read_shard::<S>(env, id, shard_idx);
        }
        let slot = current_shard.len();
        current_shard.push_back(item.clone());
        if shard_idx > 0 {
            write_pos::<S>(
                env,
                id,
                &item,
                &ShardedIndexPos {
                    shard: shard_idx,
                    slot,
                },
                ttl_min,
                ttl_max,
            );
        }
        meta.len = meta.len.saturating_add(1);
        if meta.shard_count <= shard_idx {
            meta.shard_count = shard_idx.saturating_add(1);
        }
        added = added.saturating_add(1);
        dirty = true;
    }
    if dirty {
        flush(env, id, current_shard_idx, &current_shard, ttl_min, ttl_max);
        store_meta::<S>(env, id, &meta, ttl_min, ttl_max);
    }
    added
}

/// Remove `item` from `id` in O(1) storage reads/writes. The globally-last
/// member is moved into the vacated slot so shards remain dense.
pub fn remove<S: ShardedIndexSpec>(
    env: &Env,
    id: &S::Id,
    item: &S::Item,
    ttl_min: u32,
    ttl_max: u32,
) -> bool {
    let mut meta = read_meta::<S>(env, id);
    let pos = match read_pos::<S>(env, id, item) {
        Some(pos) => pos,
        None => match find_in_shard0::<S>(env, id, item) {
            Some(slot) => ShardedIndexPos { shard: 0, slot },
            None => return false,
        },
    };
    if meta.len == 0 {
        env.storage().persistent().remove(&S::pos_key(id, item));
        return false;
    }
    let last_index = meta.len - 1;
    let last_shard_idx = last_index / SHARD_CAP;
    let last_slot = last_index % SHARD_CAP;

    if pos.shard == last_shard_idx {
        let mut shard = read_shard::<S>(env, id, pos.shard);
        if pos.slot < last_slot {
            if let Some(moved) = shard.get(last_slot) {
                shard.set(pos.slot, moved.clone());
                if pos.shard > 0 {
                    write_pos::<S>(
                        env,
                        id,
                        &moved,
                        &ShardedIndexPos {
                            shard: pos.shard,
                            slot: pos.slot,
                        },
                        ttl_min,
                        ttl_max,
                    );
                }
            }
        }
        shard.pop_back();
        if shard.is_empty() {
            env.storage()
                .persistent()
                .remove(&S::shard_key(id, pos.shard));
            meta.shard_count = meta.shard_count.saturating_sub(1);
        } else {
            write_shard::<S>(env, id, pos.shard, &shard, ttl_min, ttl_max);
        }
    } else {
        let mut target = read_shard::<S>(env, id, pos.shard);
        let mut last = read_shard::<S>(env, id, last_shard_idx);
        if let Some(moved) = last.get(last_slot) {
            last.pop_back();
            if last.is_empty() {
                env.storage()
                    .persistent()
                    .remove(&S::shard_key(id, last_shard_idx));
                meta.shard_count = meta.shard_count.saturating_sub(1);
            } else {
                write_shard::<S>(env, id, last_shard_idx, &last, ttl_min, ttl_max);
            }
            target.set(pos.slot, moved.clone());
            write_shard::<S>(env, id, pos.shard, &target, ttl_min, ttl_max);
            if pos.shard > 0 {
                write_pos::<S>(
                    env,
                    id,
                    &moved,
                    &ShardedIndexPos {
                        shard: pos.shard,
                        slot: pos.slot,
                    },
                    ttl_min,
                    ttl_max,
                );
            } else {
                // Moved into shard 0, which does not maintain position keys.
                env.storage().persistent().remove(&S::pos_key(id, &moved));
            }
        }
    }

    env.storage().persistent().remove(&S::pos_key(id, item));
    meta.len = meta.len.saturating_sub(1);
    store_meta::<S>(env, id, &meta, ttl_min, ttl_max);
    true
}

/// Read at most `limit` entries starting at `offset`, reading only the shards
/// overlapping the requested window.
pub fn page<S: ShardedIndexSpec>(
    env: &Env,
    id: &S::Id,
    offset: u32,
    limit: u32,
    ttl_min: u32,
    ttl_max: u32,
) -> Vec<S::Item> {
    let mut out = Vec::new(env);
    let meta = read_meta::<S>(env, id);
    if limit == 0 || offset >= meta.len {
        return out;
    }
    let meta_key = S::meta_key(id);
    if env.storage().persistent().has(&meta_key) {
        env.storage()
            .persistent()
            .extend_ttl(&meta_key, ttl_min, ttl_max);
    }

    let end = offset.saturating_add(limit).min(meta.len);
    let mut index = offset;
    while index < end {
        let shard_idx = index / SHARD_CAP;
        let first_slot = index % SHARD_CAP;
        let shard_key = S::shard_key(id, shard_idx);
        let Some(shard) = env
            .storage()
            .persistent()
            .get::<S::Key, Vec<S::Item>>(&shard_key)
        else {
            break;
        };
        env.storage()
            .persistent()
            .extend_ttl(&shard_key, ttl_min, ttl_max);
        let mut slot = first_slot;
        while slot < shard.len() && index < end {
            out.push_back(shard.get(slot).unwrap());
            slot += 1;
            index += 1;
        }
    }
    out
}

/// Materialize the whole logical collection. Used only by legacy unbounded
/// getters kept for backwards compatibility.
pub fn all<S: ShardedIndexSpec>(env: &Env, id: &S::Id, ttl_min: u32, ttl_max: u32) -> Vec<S::Item> {
    let mut out = Vec::new(env);
    let meta = read_meta::<S>(env, id);
    if meta.len == 0 {
        return out;
    }
    let meta_key = S::meta_key(id);
    if env.storage().persistent().has(&meta_key) {
        env.storage()
            .persistent()
            .extend_ttl(&meta_key, ttl_min, ttl_max);
    }
    for shard_idx in 0..meta.shard_count {
        let key = S::shard_key(id, shard_idx);
        if let Some(shard) = env.storage().persistent().get::<S::Key, Vec<S::Item>>(&key) {
            env.storage()
                .persistent()
                .extend_ttl(&key, ttl_min, ttl_max);
            for i in 0..shard.len() {
                out.push_back(shard.get(i).unwrap());
            }
        }
    }
    out
}

/// Remove every shard, position entry and metadata entry for `id`.
/// Returns the number of members removed.
pub fn clear<S: ShardedIndexSpec>(env: &Env, id: &S::Id) -> u32 {
    let meta = read_meta::<S>(env, id);
    let mut removed = 0u32;
    for shard_idx in 0..meta.shard_count.max(1) {
        let shard_key = S::shard_key(id, shard_idx);
        if let Some(shard) = env
            .storage()
            .persistent()
            .get::<S::Key, Vec<S::Item>>(&shard_key)
        {
            for i in 0..shard.len() {
                if let Some(item) = shard.get(i) {
                    env.storage().persistent().remove(&S::pos_key(id, &item));
                    removed = removed.saturating_add(1);
                }
            }
        }
        env.storage().persistent().remove(&shard_key);
    }
    if env.storage().persistent().has(&S::meta_key(id)) {
        env.storage().persistent().remove(&S::meta_key(id));
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;
    use soroban_sdk::{contracttype, Env};

    #[soroban_sdk::contract]
    struct IndexHost;

    #[contracttype]
    enum TestKey {
        Meta,
        Shard(u32),
        Pos(u64),
    }

    struct TestSpec;

    impl ShardedIndexSpec for TestSpec {
        type Key = TestKey;
        type Id = ();
        type Item = u64;

        fn meta_key(_id: &()) -> TestKey {
            TestKey::Meta
        }

        fn shard_key(_id: &(), shard: u32) -> TestKey {
            TestKey::Shard(shard)
        }

        fn pos_key(_id: &(), item: &u64) -> TestKey {
            TestKey::Pos(*item)
        }
    }

    fn next(seed: &mut u64) -> u64 {
        *seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        *seed
    }

    #[test]
    fn property_random_insert_remove_pages_match_model() {
        let env = Env::default();
        env.host().set_invocation_resource_limits(None).unwrap();
        env.cost_estimate().budget().reset_unlimited();
        let host = env.register(IndexHost, ());
        env.as_contract(&host, || {
            let mut seed = 0x1234_5678u64;
            let mut present = [false; 128];
            let mut count = 0u32;
            for _ in 0..1_500 {
                let key = (next(&mut seed) % 128) as usize;
                let op = next(&mut seed) % 10;
                if op < 6 {
                    let inserted = insert::<TestSpec>(&env, &(), &(key as u64), 100, 1_000);
                    assert_eq!(inserted, !present[key]);
                    if inserted {
                        present[key] = true;
                        count += 1;
                    }
                } else {
                    let removed = remove::<TestSpec>(&env, &(), &(key as u64), 100, 1_000);
                    assert_eq!(removed, present[key]);
                    if removed {
                        present[key] = false;
                        count -= 1;
                    }
                }
                assert_eq!(len::<TestSpec>(&env, &(), 100, 1_000), count);
            }

            let all = all::<TestSpec>(&env, &(), 100, 1_000);
            assert_eq!(all.len(), count);
            for (i, key) in present.iter().enumerate() {
                assert_eq!(
                    contains::<TestSpec>(&env, &(), &(i as u64)),
                    *key,
                    "membership mismatch for {i}"
                );
            }

            let mut seen = [false; 128];
            let mut offset = 0u32;
            while offset < count {
                let chunk = page::<TestSpec>(&env, &(), offset, 17, 100, 1_000);
                assert!(!chunk.is_empty());
                for i in 0..chunk.len() {
                    let id = chunk.get(i).unwrap() as usize;
                    assert!(!seen[id], "duplicate id {id} across pages");
                    assert!(present[id], "unexpected id {id} in pages");
                    seen[id] = true;
                }
                offset += chunk.len();
            }
            assert_eq!(offset, count);
            for (i, key) in present.iter().enumerate() {
                assert_eq!(seen[i], *key, "page coverage mismatch for {i}");
            }
        });
    }

    #[test]
    fn large_index_5000_insert_remove_page_cost_is_bounded() {
        let env = Env::default();
        env.host().set_invocation_resource_limits(None).unwrap();
        env.cost_estimate().budget().reset_unlimited();
        let host = env.register(IndexHost, ());
        env.as_contract(&host, || {
            // Seed the 5,000-entry precondition directly into shards so the
            // test setup stays fast; the measured operations go through the
            // public sharded-index API.
            let shard_count = 5_000u32.div_ceil(SHARD_CAP);
            for shard in 0..shard_count {
                let mut items: Vec<u64> = Vec::new(&env);
                let start = shard * SHARD_CAP;
                let end = (start + SHARD_CAP).min(5_000);
                for i in start..end {
                    items.push_back(i as u64);
                }
                env.storage()
                    .persistent()
                    .set(&TestKey::Shard(shard), &items);
            }
            env.storage().persistent().set(
                &TestKey::Meta,
                &ShardedIndexMeta {
                    len: 5_000,
                    shard_count,
                },
            );
            env.storage().persistent().set(
                &TestKey::Pos(2_500),
                &ShardedIndexPos {
                    shard: 2_500 / SHARD_CAP,
                    slot: 2_500 % SHARD_CAP,
                },
            );

            env.cost_estimate().budget().reset_default();
            assert!(insert::<TestSpec>(&env, &(), &5_000u64, 100, 1_000));
            let cpu_insert = env.cost_estimate().budget().cpu_instruction_cost();
            assert!(cpu_insert < 15_000_000, "insert cost {cpu_insert}");

            env.cost_estimate().budget().reset_default();
            assert!(remove::<TestSpec>(&env, &(), &2_500u64, 100, 1_000));
            let cpu_remove = env.cost_estimate().budget().cpu_instruction_cost();
            assert!(cpu_remove < 15_000_000, "remove cost {cpu_remove}");

            env.cost_estimate().budget().reset_default();
            let chunk = page::<TestSpec>(&env, &(), 4_900, 50, 100, 1_000);
            let cpu_page = env.cost_estimate().budget().cpu_instruction_cost();
            assert_eq!(chunk.len(), 50);
            assert!(cpu_page < 15_000_000, "page cost {cpu_page}");

            assert_eq!(
                len::<TestSpec>(&env, &(), 100, 1_000),
                5_000u32,
                "5000 seed + 1 insert - 1 remove"
            );
            for shard in 0..78u32 {
                let s: Vec<u64> = env
                    .storage()
                    .persistent()
                    .get(&TestKey::Shard(shard))
                    .unwrap();
                assert_eq!(s.len(), SHARD_CAP, "shard {shard} must respect cap");
            }
        });
    }
}

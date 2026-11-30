# Player Erasure Procedure (GDPR Right-to-Erasure)

This document describes how to fully purge a player's on-chain data across all three data-holding contracts (`progress`, `verification`, `scout_access`) and how to verify completion.

> **Added in v1.2.0** (issue #1781). Prior to this release there was no on-chain record of erasure progress and a wrong cursor could silently skip entries.

---

## Background

Three contracts store player-specific data:

| Contract | Data removed |
|---|---|
| `progress` | `PlayerLevel`, `HistoryCounter`, `HistoryRoot`, `HistoryVec`, all `HistoryEntry` and `HistoryPage` records |
| `verification` | `MilestoneCounter`, `PlayerAffiliations`, `PlayerDisputes`, all `Milestone` and `MilestoneDispute` records |
| `scout_access` | `PlayerContacts`, `EvidenceAccessGrantCount`, `TrialCounter`, all `TrialOffer`, `TrialEscrow`, and `EvidenceAccessGrantPage` records |

The `registration` contract's `deregister_player` removes the core profile and indices. That should be called separately.

---

## On-chain cursor model

Each `purge_player_data(admin, player_id)` call:

1. On the **first call**: writes `PurgeCursor(player_id) = 0`, emits `player_purge_started`, removes scalar keys, then processes up to 20 indexed entries.
2. On **subsequent calls**: reads and resumes from `PurgeCursor(player_id)`. The caller-supplied arguments contain no cursor — there is no way to pass a wrong cursor and skip entries.
3. On the **last page**: emits `player_data_purged(entries_removed, more=false)` then `player_purge_completed`, writes `PurgeCompleted(player_id)`, and removes the cursor key.

`PurgeCompleted(player_id)` is a long-TTL tombstone (518,400 ledgers ≈ 30 days). It survives as proof that erasure completed even after the data itself is gone.

---

## Step-by-step procedure

### 1. Deregister the player profile

```bash
stellar contract invoke --id $REGISTRATION_CONTRACT_ID \
  -- deregister_player --player_id <PLAYER_ID>
```

### 2. Purge each data contract in turn

Repeat the call until `completed = true` (each call processes one page of up to 20 entries).

```bash
# progress
while true; do
  stellar contract invoke --id $PROGRESS_CONTRACT_ID \
    -- purge_player_data --admin $ADMIN_ADDRESS --player_id <PLAYER_ID>
  STATUS=$(stellar contract invoke --id $PROGRESS_CONTRACT_ID \
    -- get_purge_status --player_id <PLAYER_ID>)
  echo "progress: $STATUS"
  echo "$STATUS" | grep -q '"completed":true' && break
done

# verification
while true; do
  stellar contract invoke --id $VERIFICATION_CONTRACT_ID \
    -- purge_player_data --admin $ADMIN_ADDRESS --player_id <PLAYER_ID>
  STATUS=$(stellar contract invoke --id $VERIFICATION_CONTRACT_ID \
    -- get_purge_status --player_id <PLAYER_ID>)
  echo "verification: $STATUS"
  echo "$STATUS" | grep -q '"completed":true' && break
done

# scout_access
while true; do
  stellar contract invoke --id $SCOUT_ACCESS_CONTRACT_ID \
    -- purge_player_data --admin $ADMIN_ADDRESS --player_id <PLAYER_ID>
  STATUS=$(stellar contract invoke --id $SCOUT_ACCESS_CONTRACT_ID \
    -- get_purge_status --player_id <PLAYER_ID>)
  echo "scout_access: $STATUS"
  echo "$STATUS" | grep -q '"completed":true' && break
done
```

### 3. Verify completion with one call

If `registration.get_erasure_status` has been configured with all three contract addresses, one call answers the question:

```bash
stellar contract invoke --id $REGISTRATION_CONTRACT_ID \
  -- get_erasure_status --player_id <PLAYER_ID>
```

Expected response when complete:

```json
{
  "progress":      { "started": true, "cursor": 0, "completed": true },
  "verification":  { "started": true, "cursor": 0, "completed": true },
  "scout_access":  { "started": true, "cursor": 0, "completed": true },
  "all_completed": true
}
```

---

## Configuring the aggregator

Before `get_erasure_status` can cross-call the purge contracts, run once after deployment:

```bash
stellar contract invoke --id $REGISTRATION_CONTRACT_ID \
  -- set_verification_contract --addr $VERIFICATION_CONTRACT_ID

stellar contract invoke --id $REGISTRATION_CONTRACT_ID \
  -- set_scout_access_contract --addr $SCOUT_ACCESS_CONTRACT_ID
```

(`ProgressContract` is already set via the existing `set_progress_contract` admin call.)

---

## Events emitted

| Event | When | Data |
|---|---|---|
| `player_purge_started` | First `purge_player_data` call | `player_id` |
| `player_data_purged` | Every `purge_player_data` call | `(player_id, entries_removed, more)` |
| `player_purge_completed` | Last `purge_player_data` call | `player_id` |

All three events are emitted on **each** of the three purging contracts independently.

---

## `get_purge_status` response

```json
{
  "started":   true,   // set after first purge_player_data call
  "cursor":    42,     // next entry index to process; 0 when complete
  "completed": true    // true once all data is removed
}
```

`started=false, cursor=0, completed=false` means no purge has begun.

---

## Notes

- `purge_player_data` is **idempotent** after `completed=true`. Calling it again is safe and returns `Ok(())` immediately.
- Calling with a cursor argument is not supported — the function signature takes only `admin` and `player_id`. The stored cursor prevents any skip.
- The `PurgeCompleted` tombstone intentionally survives long enough for GDPR audit logs to reference it. It does not need to be manually removed.

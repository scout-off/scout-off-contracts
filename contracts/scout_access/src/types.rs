use scoutchain_shared_types::sharded_index::ShardedIndexSpec;
use soroban_sdk::{contracttype, Address, String};

pub use scoutchain_shared_types::WiringLink;

/// Paginated response for `get_scout_contacts_page`.
///
/// Follows the `{ entries, total }` convention established by
/// [`verification::GlobalMilestoneIndexPage`] so callers have a consistent
/// stop condition when walking pages.
///
/// `entries` contains at most 50 player IDs per page; `total` is the full
/// number of players the scout has ever contacted.
///
/// NOTE: this is intentionally kept as a contract-local struct rather than
/// migrated to `scoutchain_shared_types::U64Page`. Swapping the return type of
/// the existing `get_scout_contacts_page` would change the spec type name in
/// generated bindings (an ABI break). New paged getters should return
/// `U64Page` from shared-types instead of reinventing this shape.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct ScoutContactsPage {
    /// Page of contacted player IDs, in contact order (oldest first).
    pub entries: soroban_sdk::Vec<u64>,
    /// Total number of players this scout has contacted.
    pub total: u32,
}

/// Subscription tier for scouts
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub enum SubscriptionTier {
    /// Basic — browse verified players (Level 1+)
    Basic,
    /// Pro — browse all levels + contact up to 10 players/month
    Pro,
    /// Elite — unlimited contacts + trial offer logging
    Elite,
}

/// Active scout subscription record
#[contracttype]
#[derive(Clone, Debug)]
pub struct Subscription {
    /// Scout wallet that owns this subscription.
    pub scout: Address,
    /// Active subscription tier for authorization and fee checks.
    pub tier: SubscriptionTier,
    /// Ledger timestamp when the subscription expires, in Unix seconds.
    pub expires_at: u64,
    /// Ledger timestamp when the subscription started, in Unix seconds.
    pub subscribed_at: u64,
}

/// A recorded contact event from a scout to a player
#[contracttype]
#[derive(Clone, Debug)]
pub struct ContactRecord {
    /// Player identifier that the scout contacted.
    pub player_id: u64,
    /// Scout wallet that initiated the contact.
    pub scout: Address,
    /// Ledger timestamp at the moment the contact was recorded
    pub contacted_at: u64,
}

/// A logged trial offer from a scout to a player
#[contracttype]
#[derive(Clone, Debug)]
pub struct TrialOffer {
    /// Player identifier receiving the trial offer.
    pub player_id: u64,
    /// Scout wallet that logged the trial offer.
    pub scout: Address,
    /// IPFS/Arweave CID of the offer details document
    pub details_hash: String,
    /// Ledger timestamp when the trial offer was logged, in Unix seconds.
    pub logged_at: u64,
}

/// A trial offer paired with its per-player index (the value
/// `confirm_trial_offer` expects).
#[contracttype]
#[derive(Clone, Debug)]
pub struct TrialOfferEntry {
    /// 1-based per-player trial offer index.
    pub index: u32,
    /// The stored trial offer.
    pub offer: TrialOffer,
}

/// A page of trial offers returned by `get_trial_offers_page`.
///
/// `entries` holds at most `limit` (clamped to 1..=50) offers, newest first.
/// `total` is the player's trial-offer counter; use it to stop paging.
#[contracttype]
#[derive(Clone, Debug)]
pub struct TrialOfferPage {
    /// Offers in this page with their indices, newest first.
    pub entries: soroban_sdk::Vec<TrialOfferEntry>,
    /// Total number of trial offers logged for the player.
    pub total: u32,
}

/// Tracks the number of contacts a Pro-tier scout has made in their current
/// subscription period.  `period_start` is the `subscribed_at` timestamp of
/// the current subscription; when the scout renews, a new record is stored
/// (keyed by the new `subscribed_at`), effectively resetting the counter.
#[contracttype]
#[derive(Clone, Debug)]
pub struct ProContactPeriod {
    /// `subscribed_at` of the subscription this counter belongs to.
    /// Used to detect period rollovers on subscription renewal.
    pub period_start: u64,
    /// Number of contacts made in this period.
    pub count: u32,
}

/// Escrow record for a trial offer
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct TrialEscrow {
    /// Escrowed trial-offer amount in stroops, set from
    /// `FeeConfig.trial_offer_escrow_stroops` when `log_trial_offer` creates
    /// the escrow.
    pub amount: i128,
    /// Ledger timestamp deadline, in Unix seconds, computed as the current
    /// ledger timestamp plus `FeeConfig.trial_offer_expiry_secs`; checked by
    /// `confirm_trial_offer` when deciding whether the trial offer is still
    /// valid.
    pub expires_at: u64,
}

/// Proposed fee configuration awaiting activation after a delay
#[contracttype]
#[derive(Clone, Debug)]
pub struct FeeConfigProposal {
    /// The proposed fee configuration
    pub config: FeeConfig,
    /// Ledger timestamp when the proposal was created
    pub proposed_at: u64,
}

/// Platform fee configuration
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct FeeConfig {
    /// Contact fee in stroops (1 XLM = 10_000_000 stroops)
    pub contact_fee_stroops: i128,
    /// Basic subscription fee in stroops
    pub basic_sub_stroops: i128,
    /// Pro subscription fee in stroops
    pub pro_sub_stroops: i128,
    /// Elite subscription fee in stroops
    pub elite_sub_stroops: i128,
    /// Subscription duration in seconds (default: 30 days)
    pub sub_duration_secs: u64,
    /// Escrow amount for trial offers (stroops).
    /// Set to 0 to disable trial offers entirely; any positive value
    /// is the amount escrowed per trial offer.
    pub trial_offer_escrow_stroops: i128,
    /// Trial offer expiry window in seconds.
    /// Must be > 0; defines how long an escrowed trial offer remains valid.
    pub trial_offer_expiry_secs: u64,
    /// Maximum contacts per subscription period for Pro tier (default: 10). Resets on renewal.
    /// Elite-tier scouts are exempt from this cap (no limit applies).
    /// See `docs/CONTRACT_REFERENCE.md` — `FeeConfig` and `ProContactLimitReached`
    /// (error 20) for the full per-tier access semantics, and `docs/GLOSSARY.md`
    /// for the definition of "Pro tier" and the contact quota model.
    pub pro_contact_limit: u32,
}

/// A single entry in the bounded on-chain fee configuration history.
/// Stored in `DataKey::FeeConfigHistory` as a `Vec<FeeConfigHistoryEntry>`,
/// oldest-first, capped at `FEE_CONFIG_HISTORY_CAP` entries.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct FeeConfigHistoryEntry {
    /// The fee configuration that was active before this change.
    pub config: FeeConfig,
    /// Ledger timestamp (Unix seconds) when this config was set via `update_fee_config`.
    pub updated_at: u64,
}

/// On-chain proof that `scout` is authorized to request the off-chain
/// wrapped decryption key for `player_id`'s confidential evidence.
///
/// Written atomically by a successful `pay_to_contact` / `batch_contact_players`
/// call (see `docs/EVIDENCE_PRIVACY.md`). This is an append-only fact about
/// the past ("this scout was once entitled to see this evidence"), not a
/// live entitlement check — it is never mutated except by
/// `admin_revoke_evidence_access` or `revoke_evidence_access` flipping
/// `revoked`. Subscription downgrade or expiry does not touch it.
/// Revocation only ever gates *future* off-chain key-wrap requests; it
/// cannot claw back a key that was already delivered before the revoke.
#[contracttype]
#[derive(Clone, Debug)]
pub struct EvidenceAccessGrant {
    /// Player identifier whose evidence this grant authorizes access to.
    pub player_id: u64,
    /// Scout wallet authorized by this grant.
    pub scout: Address,
    /// Ledger timestamp (Unix seconds) when the grant was issued.
    pub granted_at: u64,
    /// Ledger timestamp (Unix seconds) at which the grant expires and is
    /// no longer considered active. `has_evidence_access` returns `false`
    /// once the current ledger time exceeds this value. The grant record
    /// itself is retained (append-only audit trail); only the *live*
    /// entitlement check changes.
    pub expires_at: u64,
    /// The scout's subscription tier at the moment the grant was issued.
    /// Recorded for audit purposes; it is not re-checked afterward.
    pub tier_at_grant: SubscriptionTier,
    /// True once a grant has been revoked via `admin_revoke_evidence_access`
    /// (admin-initiated) or `revoke_evidence_access` (player-initiated).
    /// The record is kept (never deleted) so the audit trail of who was
    /// ever granted access stays intact.
    pub revoked: bool,
    /// Ledger timestamp (Unix seconds) of revocation, if any.
    pub revoked_at: Option<u64>,
}

#[contracttype]
pub enum DataKey {
    Admin,
    /// Proposed replacement admin awaiting acceptance by that address.
    PendingAdmin,
    Initialized,
    Paused,
    /// Function-scoped pause flag for `pay_to_contact` (independent of the
    /// whole-contract `Paused` flag). Stored in instance storage, defaults to
    /// `false` when absent. Mirrors `verification`'s `PausedApproveMilestone`.
    PausedPayToContact,
    FeeConfig,
    /// Proposed fee configuration awaiting activation after a 7-day delay
    PendingFeeConfig,
    AccumulatedFees,
    /// Native XLM token contract address
    XlmToken,
    /// scout wallet → Subscription
    Subscription(Address),
    /// (player_id, scout) → bool (has contacted)
    ContactRecord(u64, Address),
    /// scout → ShardedIndexMeta of contacted player_ids
    ScoutContactsMeta(Address),
    /// (scout, shard) → Vec<u64> of contacted player_ids
    ScoutContactsShard(Address, u32),
    /// (scout, player_id) → ShardedIndexPos within ScoutContacts(scout)
    ScoutContactsPos(Address, u64),
    /// Monthly contact count for Pro tier: (scout, month_bucket) → count
    ContactCount(Address, u64),
    /// trial offer counter per player
    TrialCounter(u64),
    /// (player_id, trial_index) → TrialOffer
    TrialOffer(u64, u32),
    /// progress contract address for cross-contract advance_level call
    ProgressContract,
    /// registration contract address for cross-contract scout verification checks
    RegistrationContract,
    /// (scout, player_id) → u64 timestamp of the last trial offer sent
    /// Used to enforce the per-(scout, player) cooldown window.
    TrialOfferLastSent(Address, u64),
    /// tier → Vec<Address> of scouts subscribed at this tier
    TierSubscribers(SubscriptionTier),
    /// Pro-tier contact period counter: scout → ProContactPeriod
    ProContactCount(Address),
    /// player_id → ShardedIndexMeta of scouts who have contacted this player
    PlayerContactsMeta(u64),
    /// (player_id, shard) → Vec<Address> of scouts who contacted this player
    PlayerContactsShard(u64, u32),
    /// (player_id, scout) → ShardedIndexPos within PlayerContacts(player_id)
    PlayerContactsPos(u64, Address),
    /// scout → ShardedIndexMeta of all trial offers sent
    ScoutTrialOffersMeta(Address),
    /// (scout, shard) → Vec<(player_id, trial_index)> of trial offers sent
    ScoutTrialOffersShard(Address, u32),
    /// (scout, player_id, trial_index) → ShardedIndexPos within ScoutTrialOffers(scout)
    ScoutTrialOffersPos(Address, u64, u32),
    /// (player_id, trial_index) → TrialEscrow (holds escrow amount & expiry)
    TrialEscrow(u64, u32),
    /// Global Vec<(player_id, trial_index)> of TrialEscrow records that have
    /// not yet been confirmed or refunded. Maintained by `log_trial_offer`
    /// (push on creation) and `confirm_trial_offer` (remove on cleanup) so
    /// `expire_trial_offers` can sweep stale escrows without an off-chain index.
    OutstandingTrialEscrows,
    /// Idempotency marker written after a trial offer is successfully confirmed:
    /// (player_id, index) → bool.
    ///
    /// `confirm_trial_offer` checks this key before executing the escrow
    /// release and returns `Ok(())` immediately on a retry, without
    /// re-running the escrow release or the progress-contract call. The key
    /// is scoped to `(player_id, index)` so a confirmation for one offer
    /// cannot no-op a confirmation for a different offer.
    TrialOfferConfirmed(u64, u32),
    /// day-bucket index (Unix timestamp / 86400) → Vec<Address> of scouts
    /// whose subscription expires within that day. Updated by
    /// `write_subscription` on every subscription write so that
    /// `get_expiring_subscriptions` and keeper bots can find scouts
    /// cheaply without scanning all Subscription records.
    ExpiryBucket(u64),
    /// Bounded on-chain history of the last N FeeConfig values, oldest-first.
    /// Updated by `update_fee_config`. Exposed via `get_fee_config_history`.
    FeeConfigHistory,
    /// Idempotency nonce for `confirm_trial_offer` retries.
    /// Maps caller-supplied nonce → () so a retried call after a
    /// `ProgressCallFailed` can safely detect that the offer was already
    /// confirmed and skip the escrow cleanup / level-advance replay.
    ConfirmationNonce(String),
    /// scout wallet → bool; true if the scout has opted in to auto-renewal.
    /// Set by `set_auto_renew`, consumed by `renew_if_due`.
    AutoRenew(Address),

    /// Earliest day bucket (expires_at / 86_400) that may contain live
    /// subscriptions. Updated on `add_to_expiry_bucket` and lazily advanced
    /// when buckets are found empty during scans. Stored in instance storage
    /// to avoid a persistent read per query. Defaults to u64::MAX when no
    /// subscriptions exist.
    ExpiryMinDay,

    /// Boolean flag (`true`) written by `open_migration_window`; absent or
    /// `false` means the migration window is closed. All `admin_seed_*`
    /// functions on this contract (`admin_seed_subscription`,
    /// `admin_seed_contact`, `admin_seed_trial_offer`,
    /// `admin_seed_auto_renew`) check this flag before writing any state and
    /// return `MigrationWindowClosed` when it is not set.
    /// Cleared by `close_migration_window`. Stored in instance storage.
    MigrationActive,
    /// Irreversible flag set by `close_migration_window` after the window
    /// has been closed once. If present (true), `open_migration_window`
    /// will return `MigrationWindowSealed` error. This ensures the
    /// migration window can only be opened once per contract deployment, so
    /// the `admin_seed_*` surface can never be re-opened post-launch to
    /// fabricate subscriptions, contacts, trial offers or auto-renew flags.
    MigrationWindowSealed,
    /// Per-category seed progress marker written by the `admin_seed_*`
    /// entrypoints: `(category, key)` → `true` once that record has been
    /// seeded. Used to make re-running a seed call (or the whole
    /// `scripts/replay-state.sh` run) after a partial failure a no-op with
    /// respect to counters and derived indexes. Stored in persistent storage.
    SeedMarker(u32, u64),
    /// Re-wiring epoch for `DataKey::ProgressContract`, bumped by every
    /// `set_progress_contract` / `update_progress_contract` call. See
    /// `scoutchain_shared_types::WiringLink` and
    /// `docs/WIRING_REGISTRY_DESIGN.md` (issue #1041).
    ProgressContractEpoch,
    /// Re-wiring epoch for `DataKey::RegistrationContract`, bumped by every
    /// `set_registration_contract` call.
    RegistrationContractEpoch,
    /// (player_id, scout) → EvidenceAccessGrant. Canonical grant record;
    /// see `docs/EVIDENCE_PRIVACY.md`. Written once by `pay_to_contact` /
    /// `batch_contact_players` and only ever mutated by
    /// `admin_revoke_evidence_access` or `revoke_evidence_access` (player-initiated)
    /// flipping `revoked`/`revoked_at`.
    EvidenceAccessGrant(u64, Address),
    /// Monotonic count of grants ever issued for `player_id`, used to place
    /// the next grant into `EvidenceAccessGrantPage(player_id, count / PAGE_SIZE)`.
    /// Never decremented (grants are append-only, so revoking one does not
    /// free its enumeration slot).
    EvidenceAccessGrantCount(u64),
    /// (player_id, page_index) → Vec<Address> of scouts, in issuance order,
    /// fixed-size-paged so `get_player_access_grants` can seek directly to
    /// the page(s) covering a given `offset`/`limit` window instead of
    /// scanning every grant a popular player has ever accumulated. See
    /// `ACCESS_GRANT_PAGE_SIZE` in `lib.rs`.
    EvidenceAccessGrantPage(u64, u32),
    /// (player_id, scout) → `true` when the grant was revoked by the admin
    /// (compliance takedown). A player cannot reinstate such a grant.
    EvidenceAccessAdminRevoked(u64, Address),
    /// The next accepted cursor for a player's paged erasure. Absent before
    /// erasure starts and after it completes.
    PurgeCursor(u64),

    /// Tombstone flag set by `registration.deregister_player` via
    /// `mark_player_erased`. Once set, all player-scoped writes are permanently
    /// blocked for this player_id. This is the push-model erasure guard —
    /// registration pushes the tombstone to each contract rather than each
    /// contract pulling from registration on every write (issue #1622).
    Erased(u64),
}

/// Seed category discriminants used with `DataKey::SeedMarker`.
///
/// Kept as plain `u32` constants (rather than a `#[contracttype]` enum) so
/// that adding a category never changes the discriminant of an existing one.
pub mod seed_category {
    /// `admin_seed_subscription` — one marker per scout address hash.
    pub const SUBSCRIPTION: u32 = 1;
    /// `admin_seed_contact` — one marker per `(player_id, scout)` pair.
    pub const CONTACT: u32 = 2;
    /// `admin_seed_trial_offer` — one marker per `(player_id, trial_index)`.
    pub const TRIAL_OFFER: u32 = 3;
    /// `admin_seed_auto_renew` — one marker per scout address hash.
    pub const AUTO_RENEW: u32 = 4;
}

/// Composite input for `admin_seed_subscription`.
///
/// Reconstructs the full on-chain shape of a scout subscription: the
/// `Subscription` record, the `TierSubscribers` index entry, the
/// `ExpiryBucket` entry and the `ExpiryMinDay` watermark.
#[contracttype]
#[derive(Clone, Debug)]
pub struct SeedSubscriptionInput {
    /// Scout wallet that owns the subscription.
    pub scout: Address,
    /// Subscription tier to restore.
    pub tier: SubscriptionTier,
    /// Ledger timestamp (Unix seconds) when the subscription expires.
    pub expires_at: u64,
    /// Ledger timestamp (Unix seconds) when the subscription started.
    pub subscribed_at: u64,
}

/// Composite input for `admin_seed_contact`.
///
/// Reconstructs the full on-chain shape of a recorded contact: the
/// `ContactRecord(player_id, scout)` entry, the `ScoutContacts(scout)` index,
/// the `PlayerContacts(player_id)` index and the `ContactCount` bucket.
#[contracttype]
#[derive(Clone, Debug)]
pub struct SeedContactInput {
    /// Player identifier that the scout contacted.
    pub player_id: u64,
    /// Scout wallet that initiated the contact.
    pub scout: Address,
    /// Ledger timestamp (Unix seconds) at the moment the contact was recorded.
    pub contacted_at: u64,
    /// Month bucket (`contacted_at / 2_592_000`) the contact counts against.
    pub month_bucket: u64,
}

/// Composite input for `admin_seed_trial_offer`.
///
/// Reconstructs the full on-chain shape of a logged trial offer: the
/// `TrialOffer(player_id, index)` record, the `TrialCounter(player_id)`
/// counter, the `ScoutTrialOffers(scout)` index, the
/// `TrialOfferLastSent(scout, player_id)` cooldown marker and, when present,
/// the `TrialEscrow(player_id, index)` plus its `OutstandingTrialEscrows`
/// entry.
#[contracttype]
#[derive(Clone, Debug)]
pub struct SeedTrialOfferInput {
    /// Player identifier receiving the trial offer.
    pub player_id: u64,
    /// 1-based per-player trial offer index.
    pub index: u32,
    /// Scout wallet that logged the trial offer.
    pub scout: Address,
    /// IPFS/Arweave CID of the offer details document.
    pub details_hash: String,
    /// Ledger timestamp (Unix seconds) when the trial offer was logged.
    pub logged_at: u64,
    /// Escrow to restore for this offer, if it is still outstanding.
    pub escrow: Option<TrialEscrow>,
}

/// Composite input for `admin_seed_auto_renew`.
///
/// Reconstructs the `AutoRenew(scout)` opt-in flag.
#[contracttype]
#[derive(Clone, Debug)]
pub struct SeedAutoRenewInput {
    /// Scout wallet whose auto-renew flag is being restored.
    pub scout: Address,
    /// Whether the scout had opted in to auto-renewal.
    pub enabled: bool,
}

/// Snapshot of both cross-contract peer address pointers held by the
/// scout_access contract, each with its address and re-wiring epoch.
/// Returned by `ScoutAccessContract::get_wiring_state`. See
/// `docs/WIRING_REGISTRY_DESIGN.md` for the full cross-contract picture.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct ScoutAccessWiringState {
    /// Peer link to the progress contract, set via `set_progress_contract`
    /// (or its `update_progress_contract` alias). Used so `log_trial_offer`
    /// can atomically advance a player to Level 3.
    pub progress_contract: WiringLink,
    /// Peer link to the registration contract, set via
    /// `set_registration_contract`. Used for Pro-tier scout verification
    /// gating.
    pub registration_contract: WiringLink,
}

impl ScoutAccessWiringState {
    /// Returns `true` iff both peer links are configured.
    pub fn is_fully_wired(&self) -> bool {
        self.progress_contract.is_configured() && self.registration_contract.is_configured()
    }
}

/// Sharded-index mapping for `ScoutContacts(scout)`.
pub struct ScoutContactsIndex;

impl ShardedIndexSpec for ScoutContactsIndex {
    type Key = DataKey;
    type Id = Address;
    type Item = u64;

    fn meta_key(scout: &Address) -> DataKey {
        DataKey::ScoutContactsMeta(scout.clone())
    }

    fn shard_key(scout: &Address, shard: u32) -> DataKey {
        DataKey::ScoutContactsShard(scout.clone(), shard)
    }

    fn pos_key(scout: &Address, item: &u64) -> DataKey {
        DataKey::ScoutContactsPos(scout.clone(), *item)
    }
}

/// Sharded-index mapping for `PlayerContacts(player_id)`.
pub struct PlayerContactsIndex;

impl ShardedIndexSpec for PlayerContactsIndex {
    type Key = DataKey;
    type Id = u64;
    type Item = Address;

    fn meta_key(player_id: &u64) -> DataKey {
        DataKey::PlayerContactsMeta(*player_id)
    }

    fn shard_key(player_id: &u64, shard: u32) -> DataKey {
        DataKey::PlayerContactsShard(*player_id, shard)
    }

    fn pos_key(player_id: &u64, item: &Address) -> DataKey {
        DataKey::PlayerContactsPos(*player_id, item.clone())
    }
}

/// Sharded-index mapping for `ScoutTrialOffers(scout)`.
pub struct ScoutTrialOffersIndex;

impl ShardedIndexSpec for ScoutTrialOffersIndex {
    type Key = DataKey;
    type Id = Address;
    type Item = (u64, u32);

    fn meta_key(scout: &Address) -> DataKey {
        DataKey::ScoutTrialOffersMeta(scout.clone())
    }

    fn shard_key(scout: &Address, shard: u32) -> DataKey {
        DataKey::ScoutTrialOffersShard(scout.clone(), shard)
    }

    fn pos_key(scout: &Address, item: &(u64, u32)) -> DataKey {
        DataKey::ScoutTrialOffersPos(scout.clone(), item.0, item.1)
    }
}

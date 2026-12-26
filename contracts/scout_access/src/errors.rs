use scoutchain_shared_types::AdminError;
use soroban_sdk::contracterror;

/// Errors for the ScoutAccess contract.
///
/// Append-only: do not renumber existing variants. See docs/CONTRIBUTING.md.
#[contracterror]
#[derive(Copy, Clone, Debug, PartialEq)]
#[repr(u32)]
pub enum ScoutAccessError {
    // ── Initialization & lifecycle ──
    /// The contract has already been initialized.
    AlreadyInitialized = 1,
    /// The contract has not been initialized.
    NotInitialized = 2,
    /// The contract is currently paused.
    ContractPaused = 3,

    // ── Authorization ──
    /// The caller is not authorized to perform this action.
    Unauthorized = 4,

    // ── Subscription & tier ──
    /// The scout is not subscribed to any tier.
    ScoutNotSubscribed = 6,
    /// The scout's subscription has expired.
    SubscriptionExpired = 7,
    /// The provided subscription tier is invalid.
    InvalidTier = 9,
    /// Scout attempted to downgrade to a cheaper tier while subscription is still active.
    SubscriptionDowngradeNotAllowed = 12,
    // Code 13 is intentionally reserved and must not be reassigned. It was
    // never assigned to a live variant but is held open to prevent future
    // contributors from accidentally colliding with any external consumers
    // that may already treat 13 as an expected (if undocumented) gap.
    // See docs/VERSIONING.md — error-code compatibility.
    /// Scout attempted to upgrade/renew before the minimum interval elapsed.
    UpgradeTooSoon = 17,

    // ── Fees & payments ──
    /// The provided fee is insufficient for the requested action.
    InsufficientFee = 5,
    /// A fee field is zero or negative, or sub_duration_secs is zero.
    InvalidInput = 15,
    /// No accumulated fees available to withdraw, or a partial withdrawal
    /// (`withdraw_fees_amount`) asked for more than `AccumulatedFees`.
    NoFeesToWithdraw = 16,

    // ── Contact & trial offers ──
    /// The scout has already contacted this player.
    AlreadyContacted = 8,
    /// The trial offer record was not found.
    TrialOfferNotFound = 11,
    /// Pro tier scout has exceeded monthly contact limit.
    ///
    /// DEPRECATED: this error code is no longer returned by any contract
    /// function. It is retained here only to reserve slot 18 and prevent
    /// accidental reassignment, matching the code-13 reservation pattern.
    /// Callers should handle `ProContactLimitReached` (20) instead.
    ContactQuotaExceeded = 18,
    /// Scout sent a trial offer to the same player within the cooldown window.
    TrialOfferRateLimited = 19,
    /// Pro-tier scout has reached the contact limit for the current subscription period.
    ProContactLimitReached = 20,
    /// The trial offer has already been confirmed.
    TrialOfferAlreadyConfirmed = 22,
    /// Legacy compatibility code for an expired offer. The current expiry
    /// path commits the refund and returns `Ok(())` because returning this
    /// error would roll back the refund under Soroban transaction semantics.
    TrialOfferExpired = 23,

    // ── Cross-contract & arithmetic ──
    /// Arithmetic overflow occurred.
    Overflow = 10,
    /// A cross-contract call into the progress contract failed.
    ///
    /// Returned by `confirm_trial_offer` when `try_advance_level` fails, and
    /// by `check_tier_level_access` (used by `pay_to_contact` and
    /// `batch_contact_players`) when `try_get_level` fails — e.g. the progress
    /// contract is paused, archived, mis-wired to a non-progress contract, or
    /// otherwise traps. Callers and indexers receive this decodable code
    /// instead of an opaque host trap.
    ProgressCallFailed = 14,

    // ── Admin transfer ──
    /// `accept_admin` called before an admin transfer was proposed.
    PendingAdminNotSet = 21,

    // ── Fee config proposal ──
    /// No pending fee config proposal exists for `activate_fee_config`.
    NoPendingFeeConfig = 24,
    /// Pending fee config proposal activation delay has not yet elapsed.
    FeeConfigProposalNotReady = 25,
    /// A fee config proposal already exists; must activate or replace it.
    PendingFeeConfigAlreadyExists = 26,

    // ── Sybil resistance ──
    /// Scout is not verified; cannot subscribe to Pro or Elite tier.
    ScoutNotVerified = 27,
    /// batch_contact_players input exceeds the maximum allowed batch size.
    BatchTooLarge = 40,

    // ── Auto-renewal ──
    /// `renew_if_due` was called but auto-renewal is not enabled for this scout.
    AutoRenewNotEnabled = 28,

    // ── Migration ──
    /// Migration window is not currently active on this contract.
    /// Call `open_migration_window` (admin-only) before seeding state.
    MigrationNotActive = 29,
    /// A `Subscription` already exists for this scout address with different
    /// content. Identical replays are no-ops; conflicting replays are rejected.
    SubscriptionAlreadyExists = 30,
    /// A `ContactRecord` already exists for `(player_id, scout)` with different
    /// content. Identical replays are no-ops.
    ContactAlreadyExists = 31,
    /// A `TrialOffer` already exists at `(player_id, trial_index)` with
    /// different content. Identical replays are no-ops.
    TrialOfferAlreadyExists = 32,
    /// An `AutoRenew` flag already exists for this scout with a different value.
    /// Identical replays are no-ops.
    AutoRenewAlreadyExists = 33,
    /// A fee-config history replay conflicts with history already stored.
    FeeConfigHistoryAlreadyExists = 34,
    /// `restore_subscription_record` targeted a subscription entry whose
    /// archival grace period has fully elapsed (evicted, not merely archived)
    /// and is unrecoverable. (Codes 13 and 18 are reserved by tests.)
    SubscriptionRecordEvicted = 35,

    // ── Function-scoped pausing ──
    /// The `pay_to_contact` function is paused independently of the
    /// whole-contract pause (issue #1056). Mirrors `verification`'s
    /// `ApproveMilestonePaused`.
    PayToContactPaused = 36,

    // ── Trial escrow rescue ──
    /// `admin_refund_trial_escrow` targeted a `(player_id, offer_index)` pair
    /// with no outstanding `TrialEscrow` entry: it was never created, or was
    /// already released by `confirm_trial_offer` or `expire_trial_offers`
    /// (or by a prior `admin_refund_trial_escrow` call).
    TrialEscrowNotOutstanding = 37,

    // ── Evidence access grants ──
    /// `admin_revoke_evidence_access` targeted a (player_id, scout) pair for
    /// which no `EvidenceAccessGrant` record exists.
    GrantNotFound = 38,

    // ── Scout deactivation ──
    /// The scout has been deactivated by the registration admin and cannot
    /// use paid services (subscribe, pay_to_contact, log_trial_offer).
    ScoutDeactivated = 39,

    // ── Tier access enforcement (issue #1357) ──
    /// `pay_to_contact` or `batch_contact_players` called by a Basic-tier scout,
    /// or by a Pro-tier scout attempting to contact a Level-3 player.
    /// Basic tier has no contact entitlement; Pro tier is capped at Level 2.
    TierNotPermitted = 41,

    /// `revoke_evidence_access` attempted to revoke a grant that was already
    /// revoked (by admin or player).
    ///
    /// DEPRECATED: both revoke paths are now idempotent and return `Ok(())`
    /// when the grant is already revoked (issue #1675). Retained to reserve
    /// slot 42 and avoid reassignment.
    GrantAlreadyRevoked = 42,
    /// `revoke_evidence_access` caller's wallet does not own the `player_id`
    /// passed to the function, or the player is not registered.
    ///
    /// DEPRECATED: superseded by `NotPlayerOwner` (50) for ownership
    /// mismatches and `RegistrationContractNotSet` (44) for unwired
    /// registration (issue #1675). Retained to reserve slot 43.
    PlayerNotVerified = 43,

    /// Registration contract is not wired; Pro/Elite subscriptions require it.
    /// (Originally shipped as a duplicate `28`; renumbered so it no longer
    /// collides with `AutoRenewNotEnabled`.)
    RegistrationContractNotSet = 44,
    /// `open_migration_window` was called after the window was permanently
    /// closed by `close_migration_window`.
    MigrationWindowSealed = 45,
    /// The registration contract is wired but has no scout profile for this
    /// wallet (never registered, or erased via `deregister_scout`). Fails
    /// closed so a deregistered scout cannot keep acting (issue #1641).
    ScoutNotRegistered = 46,
    /// `log_trial_offer` was called while `trial_offer_escrow_stroops` is 0
    /// (trial offers disabled).
    TrialOffersDisabled = 47,
    /// The payment token's `decimals()` is not 7; fee bounds assume XLM stroops.
    UnsupportedTokenDecimals = 48,
    /// Wiring target failed the `contract_kind`/`version` handshake (#1610).
    InvalidPeerContract = 49,

    /// `revoke_evidence_access` caller's wallet does not own the `player_id`
    /// passed to the function (ownership mismatch). Distinct from
    /// `RegistrationContractNotSet` (44), which signals an unwired
    /// registration contract (issue #1675).
    NotPlayerOwner = 50,

    /// Progress contract is not wired; `confirm_trial_offer` requires it to
    /// advance the player's level. This is a deployment-wiring problem, not
    /// invalid caller input (issue #1676).
    ProgressContractNotSet = 51,

    // ── Player contactability (issue #1645) ──
    /// The target player has been deactivated by the registration admin and
    /// is no longer discoverable; contacts and trial offers are rejected
    /// without charging the scout.
    PlayerDeactivated = 52,
    /// The target player is not registered (unknown `player_id`). Closes #301.
    PlayerNotFound = 53,

    // ── Evidence-access renewal (issue #1607) ──
    /// `renew_evidence_access` was called while the grant is still active.
    GrantNotExpired = 54,
    /// `reinstate_evidence_access` was called on a grant that is not revoked.
    GrantNotRevoked = 55,
    /// `reinstate_evidence_access` cannot undo an admin takedown.
    GrantAdminRevoked = 56,
    /// `renew_evidence_access` requires an existing `ContactRecord` for the pair.
    ContactNotFound = 57,

    // ── Migration seeding (issue #1679) ──
    /// `admin_seed_trial_offer` was called with a `trial_index` that is not
    /// exactly `TrialCounter + 1` for the target player. Mirrors progress's
    /// `InvalidHistoryIndex` for the same contiguity violation.
    InvalidTrialIndex = 58,

    // ── Player erasure (issue #1824) ──
    /// `purge_player_data` found an unexpired, non-zero `TrialEscrow` for the
    /// player. The escrow must be refunded or allowed to expire before the
    /// player's data can be erased.
    TrialEscrowOutstanding = 59,
    /// `purge_player_data` was called with a cursor other than the next
    /// expected cursor for this player.
    InvalidPurgeCursor = 60,
    // ── Player erasure tombstone ──
    /// The player has been erased via `registration.deregister_player`; all
    /// player-scoped writes are permanently blocked for this player_id.
    PlayerErased = 61,
    /// `purge_player_data` was called but the registration contract is not
    /// wired or did not confirm a pending erasure for the player (#1807).
    ErasureNotAuthorized = 62,

    // ── Migration seeding invariants (issue #1038) ──
    /// An `admin_seed_*` entrypoint was called with data that violates a
    /// reconstructed on-chain invariant (e.g. a contact record whose
    /// `ScoutContacts`/`PlayerContacts` index entry is inconsistent, or a
    /// subscription whose tier/expiry combination is impossible). The seed is
    /// rejected and nothing is committed.
    SeedInvariantViolation = 63,
    /// An `admin_seed_*` entrypoint was called with a counter value that does
    /// not match the next expected value (e.g. `TrialCounter` contiguity
    /// violation during trial-offer replay). Mirrors progress's
    /// `InvalidHistoryIndex`.
    SeedCounterMismatch = 64,
}

impl AdminError for ScoutAccessError {
    fn not_initialized() -> Self {
        ScoutAccessError::NotInitialized
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scout_access_error_code_13_remains_reserved() {
        let mut in_error_enum = false;
        let mut next_implicit_code: Option<u32> = None;

        for raw_line in include_str!("errors.rs").lines() {
            let line = raw_line.trim();

            if line.starts_with("pub enum ScoutAccessError") {
                in_error_enum = true;
                continue;
            }

            if !in_error_enum {
                continue;
            }

            if line.starts_with('}') {
                break;
            }

            if line.starts_with("//") || line.is_empty() {
                continue;
            }

            if let Some((name, code)) = line.split_once('=') {
                let code = code.trim().trim_end_matches(',').trim();
                if let Ok(code) = code.parse::<u32>() {
                    assert_ne!(code, 13, "error code 13 must remain reserved");
                    next_implicit_code = Some(code + 1);
                }
                let _ = name;
            }
        }

        assert!(in_error_enum, "failed to locate ScoutAccessError enum");
        let _ = next_implicit_code;
    }

    #[test]
    fn contact_quota_exceeded_is_deprecated_slot_18_reserved() {
        assert_eq!(ScoutAccessError::ContactQuotaExceeded as u32, 18);
    }

    #[test]
    fn pro_contact_limit_reached_is_code_20() {
        assert_eq!(ScoutAccessError::ProContactLimitReached as u32, 20);
    }

    #[test]
    fn grant_not_found_is_code_38() {
        assert_eq!(ScoutAccessError::GrantNotFound as u32, 38);
    }

    #[test]
    fn grant_already_revoked_is_code_42() {
        assert_eq!(ScoutAccessError::GrantAlreadyRevoked as u32, 42);
    }

    #[test]
    fn player_not_verified_is_code_43() {
        assert_eq!(ScoutAccessError::PlayerNotVerified as u32, 43);
    }

    #[test]
    fn scout_deactivated_is_code_39() {
        assert_eq!(ScoutAccessError::ScoutDeactivated as u32, 39);
    }

    #[test]
    fn trial_escrow_outstanding_is_code_59() {
        assert_eq!(ScoutAccessError::TrialEscrowOutstanding as u32, 59);
    }

    #[test]
    fn seed_invariant_violation_is_code_63() {
        assert_eq!(ScoutAccessError::SeedInvariantViolation as u32, 63);
    }

    #[test]
    fn seed_counter_mismatch_is_code_64() {
        assert_eq!(ScoutAccessError::SeedCounterMismatch as u32, 64);
    }

    #[test]
    fn migration_seed_error_codes_are_stable() {
        assert_eq!(ScoutAccessError::MigrationNotActive as u32, 29);
        assert_eq!(ScoutAccessError::SubscriptionAlreadyExists as u32, 30);
        assert_eq!(ScoutAccessError::ContactAlreadyExists as u32, 31);
        assert_eq!(ScoutAccessError::TrialOfferAlreadyExists as u32, 32);
        assert_eq!(ScoutAccessError::AutoRenewAlreadyExists as u32, 33);
        assert_eq!(ScoutAccessError::FeeConfigHistoryAlreadyExists as u32, 34);
        assert_eq!(ScoutAccessError::SubscriptionRecordEvicted as u32, 35);
        assert_eq!(ScoutAccessError::MigrationWindowSealed as u32, 45);
        assert_eq!(ScoutAccessError::InvalidTrialIndex as u32, 58);
    }
}

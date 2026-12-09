//! In-memory index of on-chain cranks. Populated at bootstrap by
//! `getProgramAccounts` and kept fresh by `programSubscribe` notifications
//! in [`crate::watch`]. The [`Cache`] itself is `Arc<Mutex<HashMap<..>>>`
//! — both the WS thread and the trigger loop hold a clone.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use solana_pubkey::Pubkey;

use hydra_api::{
    consts::{self, CRANK_HEADER_SIZE},
    SERIALIZED_META_SIZE,
};

use crate::mode;

/// Minimal decoded projection of a Crank account — just the fields we need
/// for eligibility checks. The full raw bytes live in `data` so the trigger
/// loop can rebuild the scheduled instruction.
#[derive(Clone)]
pub struct CrankEntry {
    pub pubkey: Pubkey,
    pub lamports: u64,
    /// `[0; 32]` = no cancel authority; `Close` is then free to pick any
    /// recipient. Non-zero = `Close` must refund the remainder to this pubkey.
    pub authority: [u8; 32],
    pub next_exec_slot: u64,
    /// Slots between executions. `Trigger` advances `next_exec_slot` by exactly
    /// this much on-chain, so the cranker can replay that advance locally the
    /// instant it submits — without waiting for the `programSubscribe` echo.
    pub interval_slots: u64,
    pub remaining: u64,
    pub priority_tip: u64,
    pub rent_min: u64,
    /// `0` = cranker omits `SetComputeUnitLimit`.
    pub cu_limit: u32,
    pub data: Vec<u8>,
    /// Set while `next_exec_slot` holds a locally-replayed `Trigger` advance
    /// that no on-chain update has confirmed yet. Always `None` on an entry
    /// decoded from account bytes, so any authoritative update clears it.
    pub optimistic: Option<Optimistic>,
}

/// A `Trigger` advance applied to the cache on submit, before the chain has
/// confirmed it. Kept so the advance can be undone if it never lands.
#[derive(Clone, Copy)]
pub struct Optimistic {
    /// `next_exec_slot` before the advance, restored on re-arm.
    pub prev_next_exec_slot: u64,
    /// Slot the advance was applied at; the re-arm window runs from here.
    pub at_slot: u64,
}

fn cranker_reward() -> u64 {
    if mode::is_ephemeral() {
        consts::ephemeral::CRANKER_REWARD
    } else {
        consts::base::CRANKER_REWARD
    }
}

fn staleness_threshold_slots() -> u64 {
    if mode::is_ephemeral() {
        consts::ephemeral::STALENESS_THRESHOLD_SLOTS
    } else {
        consts::base::STALENESS_THRESHOLD_SLOTS
    }
}

impl CrankEntry {
    /// Decode the header offsets from the raw account bytes. Returns `None`
    /// if the buffer is too small or malformed.
    pub fn from_raw(pubkey: Pubkey, lamports: u64, data: &[u8]) -> Option<Self> {
        if data.len() < CRANK_HEADER_SIZE {
            return None;
        }
        let authority: [u8; 32] = data[0..32].try_into().ok()?;
        let next_exec_slot = u64::from_le_bytes(data[64..72].try_into().ok()?);
        let interval_slots = u64::from_le_bytes(data[72..80].try_into().ok()?);
        let remaining = u64::from_le_bytes(data[80..88].try_into().ok()?);
        let priority_tip = u64::from_le_bytes(data[88..96].try_into().ok()?);
        let rent_min = u64::from_le_bytes(data[104..112].try_into().ok()?);
        let cu_limit = u32::from_le_bytes(data[115..119].try_into().ok()?);
        Some(Self {
            pubkey,
            lamports,
            authority,
            next_exec_slot,
            interval_slots,
            remaining,
            priority_tip,
            rent_min,
            cu_limit,
            data: data.to_vec(),
            optimistic: None,
        })
    }

    /// The newest `next_exec_slot` the *chain* has reported: `next_exec_slot`
    /// with any still-unconfirmed local advance backed out.
    ///
    /// Failure bookkeeping keys on this rather than on `next_exec_slot`, so an
    /// accepted-but-dropped submit cannot pass for on-chain progress and reset
    /// a crank's consecutive-failure count.
    pub fn confirmed_next_exec_slot(&self) -> u64 {
        match self.optimistic {
            Some(o) => o.prev_next_exec_slot,
            None => self.next_exec_slot,
        }
    }

    /// Mirrors Hydra's on-chain Trigger pre-flight: slot reached, not
    /// exhausted, enough lamports to cover reward + tip above the rent floor.
    pub fn is_eligible(&self, current_slot: u64) -> bool {
        if current_slot < self.next_exec_slot {
            return false;
        }
        if self.remaining == 0 {
            return false;
        }
        let reward = cranker_reward().saturating_add(self.priority_tip);
        self.lamports >= self.rent_min.saturating_add(reward)
    }

    /// True if any scheduled instruction lists `account` among its metas,
    /// regardless of the stored read/write flag. Such a crank is unsafe to run
    /// when `account` is the cranker's own pubkey: as the tx fee payer the
    /// cranker is signer + writable, so the runtime promotes every reference to
    /// it and the crank can never fire (and must not, since it would grant a
    /// scheduled ix write access to the cranker's account).
    ///
    /// Scans the stored tail bytes in place.
    pub fn references_account(&self, account: &Pubkey) -> bool {
        let target: &[u8] = account.as_ref();
        let Some(tail) = self.data.get(CRANK_HEADER_SIZE..) else {
            return false;
        };
        // Tail blobs, back-to-back:
        // [num_accounts u16][ [flag u8][pk 32] * n ][program_id 32][data_len u16][data]
        let mut off = 0usize;
        while off < tail.len() {
            if off + 2 > tail.len() {
                return false;
            }
            let num_accounts = u16::from_le_bytes([tail[off], tail[off + 1]]) as usize;
            off += 2;
            let metas_len = num_accounts * SERIALIZED_META_SIZE;
            // Need the metas, the program id, and the data-len field.
            if off + metas_len + 32 + 2 > tail.len() {
                return false;
            }
            for i in 0..num_accounts {
                let pk_start = off + i * SERIALIZED_META_SIZE + 1; // skip flag byte
                if &tail[pk_start..pk_start + 32] == target {
                    return true;
                }
            }
            off += metas_len + 32;
            let data_len = u16::from_le_bytes([tail[off], tail[off + 1]]) as usize;
            off += 2;
            if off + data_len > tail.len() {
                return false;
            }
            off += data_len;
        }
        false
    }

    /// Whether `cranker` is an acceptable `reporter` for the *ephemeral*
    /// `Close`, which is permissionless only for unowned cranks.
    pub fn close_reporter_allowed(&self, cranker: &Pubkey) -> bool {
        self.authority == [0u8; 32] || self.authority == cranker.to_bytes()
    }

    /// Mirrors on-chain `Close` pre-condition: exhausted OR underfunded OR
    /// stuck (`current_slot - next_exec_slot > STALENESS_THRESHOLD_SLOTS`).
    pub fn is_closable(&self, current_slot: u64) -> bool {
        if self.remaining == 0 {
            return true;
        }
        let next_reward = cranker_reward().saturating_add(self.priority_tip);
        if self.lamports < self.rent_min.saturating_add(next_reward) {
            return true;
        }
        // `saturating_sub` keeps future-scheduled cranks trivially not stale.
        current_slot.saturating_sub(self.next_exec_slot) > staleness_threshold_slots()
    }
}

/// Shared cache handle. Cheap to clone.
pub type Cache = Arc<Mutex<HashMap<Pubkey, CrankEntry>>>;

pub fn new_cache() -> Cache {
    Arc::new(Mutex::new(HashMap::new()))
}

/// Outcome of a cache mutation, used by callers to drive metrics labels.
pub enum CacheOutcome {
    Inserted,
    Updated,
    Removed,
    Unchanged,
}

/// Replay `Trigger`'s on-chain effect on the cached entry the moment we submit,
/// so re-fire timing follows the crank's own `interval_slots` instead of waiting
/// for the `programSubscribe` echo (which lags by an unbounded number of slots).
///
/// Mirrors `processor/*/trigger.rs`'s `next_exec_slot += interval_slots`. Guarded
/// by an equality check on `next_exec_slot`: if a notification already advanced the
/// entry past the snapshot we fired on, that authoritative update wins and we don't
/// double-advance. A late, *pre*-trigger notification can still overwrite this with
/// a stale value — that self-heals, because the next fire then lands as
/// `NotYetExecutable` and the caller's backoff absorbs it.
///
/// The advance is only a guess — an accepted submit is not a landed transaction —
/// so it is recorded as [`Optimistic`] and undone by [`rearm_unconfirmed`] if no
/// on-chain update ever confirms it.
pub fn advance_after_trigger(cache: &Cache, pubkey: Pubkey, fired_at_next_exec: u64, slot: u64) {
    let mut guard = cache.lock().expect("cache poisoned");
    if let Some(e) = guard.get_mut(&pubkey) {
        // Only the entry we actually fired on; a newer echo supersedes us.
        if e.next_exec_slot != fired_at_next_exec {
            return;
        }
        e.next_exec_slot = e.next_exec_slot.saturating_add(e.interval_slots);
        e.optimistic = Some(Optimistic {
            prev_next_exec_slot: fired_at_next_exec,
            at_slot: slot,
        });
    }
}

/// Undo optimistic advances that no on-chain update has confirmed within
/// `limit` slots, and return the cranks re-armed.
///
/// A submitted `Trigger` can be dropped after the RPC accepts it (a blockhash
/// race, a leader drop, congestion — and with preflight on there is no
/// confirmation at all). Nothing then changes on-chain, so no
/// `programSubscribe` notification ever arrives to correct the cache, and
/// without this the crank would sit out a full `interval_slots` — hours, for a
/// long-interval crank — on a fire that never happened.
///
/// Re-arming an advance that *did* land is harmless: the crank is simply
/// re-offered once its real `next_exec_slot` has passed, and an early re-fire
/// reverts as `NotYetExecutable` into the caller's backoff.
pub fn rearm_unconfirmed(cache: &Cache, current_slot: u64, limit: u64) -> Vec<Pubkey> {
    let mut guard = cache.lock().expect("cache poisoned");
    let mut rearmed = Vec::new();
    for (pk, e) in guard.iter_mut() {
        let Some(opt) = e.optimistic else { continue };
        if current_slot.saturating_sub(opt.at_slot) < limit {
            continue;
        }
        e.next_exec_slot = opt.prev_next_exec_slot;
        e.optimistic = None;
        rearmed.push(*pk);
    }
    rearmed
}

/// Apply a single account update to the cache. Removes entries that have
/// been closed (zero lamports / empty data) or are no longer well-formed
/// Crank accounts; otherwise inserts/updates the decoded entry.
///
/// Shared between the WS `programSubscribe` path and the gRPC stream so
/// the two stay byte-for-byte consistent.
pub fn apply_update(cache: &Cache, pubkey: Pubkey, lamports: u64, data: &[u8]) -> CacheOutcome {
    let mut guard = cache.lock().expect("cache poisoned");
    if data.is_empty() || (!crate::mode::is_ephemeral() && lamports == 0) {
        return if guard.remove(&pubkey).is_some() {
            CacheOutcome::Removed
        } else {
            CacheOutcome::Unchanged
        };
    }
    match CrankEntry::from_raw(pubkey, lamports, data) {
        Some(e) => {
            if guard.insert(pubkey, e).is_some() {
                CacheOutcome::Updated
            } else {
                CacheOutcome::Inserted
            }
        }
        None => {
            if guard.remove(&pubkey).is_some() {
                CacheOutcome::Removed
            } else {
                CacheOutcome::Unchanged
            }
        }
    }
}

/// Drop `pubkey` from the cache if its account, as just re-read from the chain
/// (`account` = `(owner, data)`, `None` when it does not exist), is no longer
/// a live crank of `program_id`. Returns whether the entry was removed.
///
/// Needed because a close is not always announced: on the ephemeral rollup,
/// closing a crank resets its owner to the system program, and
/// `programSubscribe(program_id)` only notifies subscribers of an account's
/// *new* owner. Without this the cranker keeps a closed crank cached and fires
/// it until it parks.
pub fn evict_if_gone(
    cache: &Cache,
    pubkey: Pubkey,
    program_id: &Pubkey,
    account: Option<(&Pubkey, &[u8])>,
) -> bool {
    let gone = match account {
        None => true,
        Some((owner, data)) => owner != program_id || data.is_empty(),
    };
    gone && cache
        .lock()
        .expect("cache poisoned")
        .remove(&pubkey)
        .is_some()
}

#[cfg(test)]
mod tests {
    use hydra_api::{consts::REMAINING_INFINITE, META_FLAG_WRITABLE};

    use super::*;

    /// Build a raw crank buffer (120-byte header + one scheduled ix that lists
    /// `metas` in the on-chain tail wire layout).
    fn crank_with_metas(metas: &[(Pubkey, bool)]) -> Vec<u8> {
        let mut data = vec![0u8; CRANK_HEADER_SIZE];
        // tail: [num_accounts u16][ [flag u8][pk 32] * n ][program_id 32][data_len u16][data]
        data.extend_from_slice(&(metas.len() as u16).to_le_bytes());
        for (pk, writable) in metas {
            data.push(if *writable { META_FLAG_WRITABLE } else { 0 });
            data.extend_from_slice(pk.as_ref());
        }
        data.extend_from_slice(Pubkey::new_unique().as_ref()); // program_id
        data.extend_from_slice(&0u16.to_le_bytes()); // data_len = 0
        data
    }

    fn entry(next_exec_slot: u64, interval_slots: u64, remaining: u64) -> CrankEntry {
        CrankEntry {
            pubkey: Pubkey::new_unique(),
            lamports: u64::MAX,
            authority: [0u8; 32],
            next_exec_slot,
            interval_slots,
            remaining,
            priority_tip: 0,
            rent_min: 0,
            cu_limit: 0,
            data: Vec::new(),
            optimistic: None,
        }
    }

    fn seed(cache: &Cache, e: CrankEntry) -> Pubkey {
        let pk = e.pubkey;
        cache.lock().unwrap().insert(pk, e);
        pk
    }

    fn snapshot(cache: &Cache, pk: &Pubkey) -> (u64, u64) {
        let g = cache.lock().unwrap();
        let e = g.get(pk).unwrap();
        (e.next_exec_slot, e.remaining)
    }

    #[test]
    fn advance_replays_the_schedule_but_not_the_countdown() {
        let cache = new_cache();
        let pk = seed(&cache, entry(100, 5, 3));
        advance_after_trigger(&cache, pk, 100, 100);
        assert_eq!(
            snapshot(&cache, &pk),
            (105, 3),
            "next_exec += interval; remaining is left to the authoritative update"
        );
    }

    #[test]
    fn advance_never_exhausts_the_last_execution_locally() {
        mode::init(false);
        let cache = new_cache();
        let pk = seed(&cache, entry(100, 5, 1));
        advance_after_trigger(&cache, pk, 100, 100);
        assert_eq!(snapshot(&cache, &pk), (105, 1), "remaining stays 1");
        let g = cache.lock().unwrap();
        let e = g.get(&pk).unwrap();
        assert!(e.is_eligible(105), "still triggerable at 105");
        assert!(!e.is_closable(105), "must not be treated as exhausted");
    }

    #[test]
    fn only_the_authority_may_report_a_close_of_an_owned_crank() {
        let cranker = Pubkey::new_unique();
        let mut e = entry(100, 5, 0);
        assert!(
            e.close_reporter_allowed(&cranker),
            "unowned crank stays permissionlessly closable"
        );

        e.authority = Pubkey::new_unique().to_bytes();
        assert!(
            !e.close_reporter_allowed(&cranker),
            "someone else's crank is not ours to close"
        );

        e.authority = cranker.to_bytes();
        assert!(
            e.close_reporter_allowed(&cranker),
            "we are the authority, so the gate accepts us"
        );
    }

    #[test]
    fn advance_is_skipped_when_a_newer_echo_already_moved_the_entry() {
        let cache = new_cache();
        // A `programSubscribe` update landed first, advancing the entry to 105.
        let pk = seed(&cache, entry(105, 5, 2));
        // We fired on the older snapshot (100); the guard must not double-advance.
        advance_after_trigger(&cache, pk, 100, 100);
        assert_eq!(
            snapshot(&cache, &pk),
            (105, 2),
            "stale fire must not advance"
        );
    }

    #[test]
    fn advance_keeps_the_infinite_remaining_sentinel() {
        let cache = new_cache();
        let pk = seed(&cache, entry(100, 1, REMAINING_INFINITE));
        advance_after_trigger(&cache, pk, 100, 100);
        assert_eq!(
            snapshot(&cache, &pk),
            (101, REMAINING_INFINITE),
            "infinite cranks advance the schedule but never decrement remaining"
        );
    }

    #[test]
    fn unconfirmed_advance_is_undone_once_the_window_lapses() {
        let cache = new_cache();
        let pk = seed(&cache, entry(100, 1_000, 5));
        advance_after_trigger(&cache, pk, 100, 100);
        assert_eq!(snapshot(&cache, &pk), (1_100, 5));

        assert!(
            rearm_unconfirmed(&cache, 129, 30).is_empty(),
            "still inside the window; the echo may yet arrive"
        );
        assert_eq!(snapshot(&cache, &pk), (1_100, 5));

        assert_eq!(rearm_unconfirmed(&cache, 130, 30), vec![pk]);
        assert_eq!(
            snapshot(&cache, &pk),
            (100, 5),
            "a submit that never landed must not cost a whole interval"
        );
        assert!(
            rearm_unconfirmed(&cache, 200, 30).is_empty(),
            "re-arming is one-shot"
        );
    }

    #[test]
    fn an_optimistic_advance_is_not_confirmed_progress() {
        let cache = new_cache();
        let pk = seed(&cache, entry(100, 5, 5));
        advance_after_trigger(&cache, pk, 100, 100);

        let g = cache.lock().unwrap();
        let e = g.get(&pk).unwrap();
        assert_eq!(e.next_exec_slot, 105, "the schedule moved for firing");
        assert_eq!(
            e.confirmed_next_exec_slot(),
            100,
            "but a failure record taken at 100 must not read as stale"
        );
    }

    #[test]
    fn a_confirmed_advance_is_never_re_armed() {
        let cache = new_cache();
        let pk = seed(&cache, entry(100, 1_000, 5));
        advance_after_trigger(&cache, pk, 100, 100);

        // The `programSubscribe` echo lands: the entry is rebuilt from account
        // bytes, which clears the optimistic marker.
        let mut raw = vec![0u8; CRANK_HEADER_SIZE];
        raw[64..72].copy_from_slice(&1_100u64.to_le_bytes());
        raw[80..88].copy_from_slice(&4u64.to_le_bytes());
        apply_update(&cache, pk, 1, &raw);

        assert!(rearm_unconfirmed(&cache, 500, 30).is_empty());
        assert_eq!(
            snapshot(&cache, &pk),
            (1_100, 4),
            "the chain's own schedule stands"
        );
    }

    #[test]
    fn references_account_detects_metas_regardless_of_flag() {
        let cranker = Pubkey::new_unique();
        let other = Pubkey::new_unique();

        // Read-only reference is still a reference.
        let ro = CrankEntry::from_raw(
            Pubkey::new_unique(),
            1,
            &crank_with_metas(&[(cranker, false)]),
        )
        .unwrap();
        assert!(ro.references_account(&cranker));
        assert!(!ro.references_account(&other));

        // Writable reference too.
        let rw = CrankEntry::from_raw(
            Pubkey::new_unique(),
            1,
            &crank_with_metas(&[(cranker, true)]),
        )
        .unwrap();
        assert!(rw.references_account(&cranker));

        // A schedule that does not mention the cranker is safe.
        let clean =
            CrankEntry::from_raw(Pubkey::new_unique(), 1, &crank_with_metas(&[(other, true)]))
                .unwrap();
        assert!(!clean.references_account(&cranker));
    }

    /// One scheduled ix spec: its `(pubkey, is_writable)` metas plus its data.
    type IxSpec<'a> = (&'a [(Pubkey, bool)], &'a [u8]);

    /// Build a raw crank buffer holding several scheduled ixs back-to-back, each
    /// with its own metas + non-empty data. Exercises the scanner's blob-to-blob
    /// advance (num_accounts, metas, program_id, data_len, data).
    fn crank_with_ixs(ixs: &[IxSpec]) -> Vec<u8> {
        let mut data = vec![0u8; CRANK_HEADER_SIZE];
        for (metas, ix_data) in ixs {
            data.extend_from_slice(&(metas.len() as u16).to_le_bytes());
            for (pk, writable) in *metas {
                data.push(if *writable { META_FLAG_WRITABLE } else { 0 });
                data.extend_from_slice(pk.as_ref());
            }
            data.extend_from_slice(Pubkey::new_unique().as_ref()); // program_id
            data.extend_from_slice(&(ix_data.len() as u16).to_le_bytes());
            data.extend_from_slice(ix_data);
        }
        data
    }

    #[test]
    fn references_account_walks_across_multiple_ixs() {
        let target = Pubkey::new_unique();
        let a = Pubkey::new_unique();
        let b = Pubkey::new_unique();

        // Target only appears in the *third* ix, after two blobs with data.
        let raw = crank_with_ixs(&[
            (&[(a, true)], b"first"),
            (&[(b, false)], b"second-longer"),
            (&[(a, false), (target, true)], b"third"),
        ]);
        let entry = CrankEntry::from_raw(Pubkey::new_unique(), 1, &raw).unwrap();
        assert!(entry.references_account(&target));
        assert!(entry.references_account(&a));
        assert!(entry.references_account(&b));
        assert!(!entry.references_account(&Pubkey::new_unique()));
    }

    #[test]
    fn references_account_false_on_malformed_tail() {
        // Header claims one scheduled account but the tail is truncated.
        let mut raw = vec![0u8; CRANK_HEADER_SIZE];
        raw.extend_from_slice(&1u16.to_le_bytes()); // num_accounts = 1
        raw.push(0); // flag, then the 32-byte pubkey is missing
        let entry = CrankEntry::from_raw(Pubkey::new_unique(), 1, &raw).unwrap();
        assert!(!entry.references_account(&Pubkey::new_unique()));
    }

    #[test]
    fn a_closed_crank_is_evicted_but_a_live_one_is_kept() {
        let program = Pubkey::new_unique();
        let system = Pubkey::default();
        let live = [0u8; CRANK_HEADER_SIZE];

        // Account gone, re-owned to the system program (an ephemeral close), or
        // emptied: each is a closed crank and must leave the cache.
        for account in [None, Some((&system, &live[..])), Some((&program, &[][..]))] {
            let cache = new_cache();
            let pk = seed(&cache, entry(100, 5, 1));
            assert!(evict_if_gone(&cache, pk, &program, account));
            assert!(!cache.lock().unwrap().contains_key(&pk));
        }

        // Still owned by the program with data: the failure came from
        // somewhere else (e.g. the scheduled ix), so the crank stays.
        let cache = new_cache();
        let pk = seed(&cache, entry(100, 5, 1));
        assert!(!evict_if_gone(
            &cache,
            pk,
            &program,
            Some((&program, &live[..]))
        ));
        assert!(cache.lock().unwrap().contains_key(&pk));
    }
}

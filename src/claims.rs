//! The claim map: which diffs some worker is building right now, shared by the
//! prefetch pool, the foreground workers and the diff pane's loader. A build claims its
//! key before it starts and the claim is released when it is dropped, so two workers
//! never build the same diff at once; and a warm's claim records whether the reader has
//! adopted it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::diff_key::DiffCacheKey;

/// Cache keys currently being computed by some worker (prefetch or diff-load),
/// shared across all of them. A worker claims a key before computing and the claim
/// releases on drop (so a panic can't leak it); a prefetch finding a key already
/// claimed skips it. Without this, overlapping prefetch dispatches — and a
/// selection landing on a commit whose prefetch is mid-flight — compute the same
/// diff concurrently (observed: one 30k-line diff diffed + highlighted three times
/// at once, every pass slower for the contention). Best-effort by design: a claim
/// releases when the result is sent, a frame before the drain caches it, so an
/// exactly-raced dispatch can still duplicate — harmless, the cache insert is
/// idempotent.
///
/// The set records WHAT each claim is (`ClaimKind`), not only that it exists: the
/// UI may adopt a warm that one blob dominates instead of building the same diff
/// a second time.
pub type InflightKeys = Arc<Mutex<HashMap<DiffCacheKey, ClaimKind>>>;

/// What holds a key in an `InflightKeys` set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClaimKind {
    /// The clicked diff's own load; the user is waiting on it.
    Foreground,
    /// A speculative warm. `adoptable` is decided when it is claimed (one blob
    /// dominates the row); `adopted` is set by the UI when it chooses to wait for it.
    Warm { adoptable: bool, adopted: bool },
}

/// Lock an `InflightKeys` set, recovering the guard from poisoning. The set is
/// never poisoned in practice (holders only insert/remove), but a poisoned
/// dedupe set must degrade to duplicate work, not panic every worker.
pub fn lock_inflight(
    set: &InflightKeys,
) -> std::sync::MutexGuard<'_, HashMap<DiffCacheKey, ClaimKind>> {
    set.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The UI's side: adopt the warm holding `key`, if it is adoptable. `true` once adopted.
pub fn adopt_warm(set: &InflightKeys, key: &DiffCacheKey) -> bool {
    match lock_inflight(set).get_mut(key) {
        Some(ClaimKind::Warm {
            adoptable: true,
            adopted,
        }) => {
            *adopted = true;
            true
        }
        _ => false,
    }
}

/// The UI's side again: the reader left an adopted warm, so it is speculative once
/// more — coloured, ranked, and an oversized or unconverted row dropped on the worker
/// rather than sent. A no-op on anything but a `Warm` claim. The claim itself stays, so
/// a return to the row adopts it again.
pub fn unadopt_warm(set: &InflightKeys, key: &DiffCacheKey) {
    if let Some(ClaimKind::Warm { adopted, .. }) = lock_inflight(set).get_mut(key) {
        *adopted = false;
    }
}

/// Is anything claiming `key`?
pub fn is_claimed(set: &InflightKeys, key: &DiffCacheKey) -> bool {
    lock_inflight(set).contains_key(key)
}

/// RAII claim on one `DiffCacheKey` in an `InflightKeys` set.
pub struct InflightClaim {
    pub set: InflightKeys,
    pub key: DiffCacheKey,
}

impl InflightClaim {
    /// Claim `key` as `kind`, or `None` when another worker already holds it.
    pub fn try_claim(set: &InflightKeys, key: DiffCacheKey, kind: ClaimKind) -> Option<Self> {
        match lock_inflight(set).entry(key.clone()) {
            std::collections::hash_map::Entry::Occupied(_) => None,
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(kind);
                Some(Self {
                    set: Arc::clone(set),
                    key,
                })
            }
        }
    }

    /// Has the UI adopted this (warm) claim? `false` for a foreground claim.
    pub fn adopted(&self) -> bool {
        matches!(
            lock_inflight(&self.set).get(&self.key),
            Some(ClaimKind::Warm { adopted: true, .. })
        )
    }
}

impl Drop for InflightClaim {
    fn drop(&mut self) {
        lock_inflight(&self.set).remove(&self.key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prefetch::tests::test_key;

    #[test]
    fn only_an_adoptable_warm_can_be_adopted_and_adoption_is_visible_to_its_holder() {
        let set = InflightKeys::default();
        let (fg, warm_one, warm_many) = (test_key(1), test_key(2), test_key(3));
        let _f = InflightClaim::try_claim(&set, fg.clone(), ClaimKind::Foreground).unwrap();
        let one = InflightClaim::try_claim(
            &set,
            warm_one.clone(),
            ClaimKind::Warm {
                adoptable: true,
                adopted: false,
            },
        )
        .unwrap();
        let _m = InflightClaim::try_claim(
            &set,
            warm_many.clone(),
            ClaimKind::Warm {
                adoptable: false,
                adopted: false,
            },
        )
        .unwrap();
        assert!(!adopt_warm(&set, &fg), "a foreground load is never adopted");
        assert!(
            !adopt_warm(&set, &warm_many),
            "a warm the split could beat is not adopted"
        );
        assert!(!one.adopted());
        assert!(adopt_warm(&set, &warm_one));
        assert!(one.adopted(), "the warm's holder sees it was adopted");
        assert!(!adopt_warm(&set, &test_key(9)), "nothing to adopt");
        drop(one);
        assert!(!is_claimed(&set, &warm_one));
    }

    /// A reader who leaves an adopted warm takes the adoption with them: the warm goes
    /// back to being speculative (coloured, ranked, its oversized row dropped on the
    /// worker), keeps its claim, and can be adopted again by a return to the row.
    #[test]
    fn unadopting_a_warm_returns_it_to_speculative_and_it_can_be_adopted_again() {
        let set = InflightKeys::default();
        let (fg, warm) = (test_key(1), test_key(2));
        let _f = InflightClaim::try_claim(&set, fg.clone(), ClaimKind::Foreground).unwrap();
        let held = InflightClaim::try_claim(
            &set,
            warm.clone(),
            ClaimKind::Warm {
                adoptable: true,
                adopted: false,
            },
        )
        .unwrap();
        assert!(adopt_warm(&set, &warm));
        assert!(held.adopted());

        unadopt_warm(&set, &warm);
        assert!(!held.adopted(), "the holder sees the reader left");
        assert_eq!(
            lock_inflight(&set).get(&warm),
            Some(&ClaimKind::Warm {
                adoptable: true,
                adopted: false
            }),
            "still claimed, still adoptable"
        );
        assert!(adopt_warm(&set, &warm), "a return to the row re-adopts it");
        assert!(held.adopted());

        unadopt_warm(&set, &fg);
        assert_eq!(
            lock_inflight(&set).get(&fg),
            Some(&ClaimKind::Foreground),
            "a foreground claim is untouched"
        );
        unadopt_warm(&set, &test_key(9));
        assert!(!is_claimed(&set, &test_key(9)), "nothing is claimed by it");
    }

    /// The shared in-flight claim set: one claim per key at a time, released on
    /// drop — including a panicking worker's unwind — so overlapping prefetch /
    /// diff-load dispatches dedupe without ever leaking a claim.
    #[test]
    fn inflight_claim_excludes_duplicates_and_releases_on_drop() {
        let set: InflightKeys = Arc::default();

        let claim = InflightClaim::try_claim(&set, test_key(1), ClaimKind::Foreground)
            .expect("first claim wins");
        assert!(
            InflightClaim::try_claim(&set, test_key(1), ClaimKind::Foreground).is_none(),
            "second claim on the same key must be refused"
        );
        assert!(
            InflightClaim::try_claim(&set, test_key(2), ClaimKind::Foreground).is_some(),
            "a different key is independent"
        );
        drop(claim);
        assert!(
            InflightClaim::try_claim(&set, test_key(1), ClaimKind::Foreground).is_some(),
            "dropping the claim must release the key"
        );

        // A worker that panics mid-compute still releases its claim on unwind.
        let panicked: InflightKeys = Arc::default();
        let inner = Arc::clone(&panicked);
        let _ = std::panic::catch_unwind(move || {
            let _claim =
                InflightClaim::try_claim(&inner, test_key(1), ClaimKind::Foreground).unwrap();
            panic!("worker died");
        });
        assert!(
            InflightClaim::try_claim(&panicked, test_key(1), ClaimKind::Foreground).is_some(),
            "a panicked holder must not leak its claim"
        );
    }
}

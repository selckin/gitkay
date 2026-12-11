//! The claim map: which diffs some worker is building right now, shared by the
//! prefetch pool, the foreground workers and the diff pane's loader. A build claims its
//! key before it starts and the claim is released when it is dropped, so two workers
//! never build the same diff at once; and a warm's claim records whether the reader has
//! adopted it.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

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
/// The map records WHAT each claim is (`ClaimKind`), not only that it exists: the
/// UI may adopt a warm that one blob dominates instead of building the same diff
/// a second time.
#[derive(Clone, Default)]
pub struct ClaimMap(Arc<Mutex<HashMap<DiffCacheKey, ClaimKind>>>);

/// What holds a key in the claim map.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClaimKind {
    /// The clicked diff's own load; the user is waiting on it.
    Foreground,
    /// A speculative warm. `adoptable` is decided when it is claimed (one blob
    /// dominates the row); `adopted` is set by the UI when it chooses to wait for it.
    Warm { adoptable: bool, adopted: bool },
}

impl ClaimMap {
    /// Lock the map, recovering the guard from poisoning. It is never poisoned in
    /// practice (holders only insert/remove), but a poisoned dedupe map must degrade to
    /// duplicate work, not panic every worker.
    fn lock(&self) -> MutexGuard<'_, HashMap<DiffCacheKey, ClaimKind>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Claim `key` as `kind`, or `None` when another worker already holds it. Never
    /// overwrites a holder.
    pub fn try_claim(&self, key: DiffCacheKey, kind: ClaimKind) -> Option<InflightClaim> {
        match self.lock().entry(key.clone()) {
            Entry::Occupied(_) => None,
            Entry::Vacant(slot) => {
                slot.insert(kind);
                Some(InflightClaim {
                    map: self.clone(),
                    key,
                })
            }
        }
    }

    /// The UI's side: adopt the warm holding `key`, if it is adoptable. `true` once
    /// adopted.
    pub fn adopt(&self, key: &DiffCacheKey) -> bool {
        match self.lock().get_mut(key) {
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
    /// more — coloured, ranked, and an oversized or unconverted row dropped on the
    /// worker rather than sent. A no-op on anything but a `Warm` claim. The claim
    /// itself stays, so a return to the row adopts it again.
    pub fn unadopt(&self, key: &DiffCacheKey) {
        if let Some(ClaimKind::Warm { adopted, .. }) = self.lock().get_mut(key) {
            *adopted = false;
        }
    }

    /// Is anything claiming `key`?
    pub fn is_claimed(&self, key: &DiffCacheKey) -> bool {
        self.lock().contains_key(key)
    }

    /// Keep only the items whose key nothing is claiming, under one lock rather than
    /// one per item: a prefetch band asks this of every target.
    pub fn retain_unclaimed<T>(&self, items: &mut VecDeque<T>, key: impl Fn(&T) -> &DiffCacheKey) {
        let claims = self.lock();
        items.retain(|item| !claims.contains_key(key(item)));
    }
}

/// RAII claim on one `DiffCacheKey` in a `ClaimMap`, released when dropped — a
/// panicking holder's unwind included.
pub struct InflightClaim {
    map: ClaimMap,
    key: DiffCacheKey,
}

impl InflightClaim {
    /// Has the UI adopted this (warm) claim? `false` for a foreground claim.
    pub fn adopted(&self) -> bool {
        matches!(
            self.map.lock().get(&self.key),
            Some(ClaimKind::Warm { adopted: true, .. })
        )
    }
}

impl Drop for InflightClaim {
    fn drop(&mut self) {
        self.map.lock().remove(&self.key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prefetch::tests::test_key;

    #[test]
    fn only_an_adoptable_warm_can_be_adopted_and_adoption_is_visible_to_its_holder() {
        let set = ClaimMap::default();
        let (fg, warm_one, warm_many) = (test_key(1), test_key(2), test_key(3));
        let _f = set.try_claim(fg.clone(), ClaimKind::Foreground).unwrap();
        let one = set
            .try_claim(
                warm_one.clone(),
                ClaimKind::Warm {
                    adoptable: true,
                    adopted: false,
                },
            )
            .unwrap();
        let _m = set
            .try_claim(
                warm_many.clone(),
                ClaimKind::Warm {
                    adoptable: false,
                    adopted: false,
                },
            )
            .unwrap();
        assert!(!set.adopt(&fg), "a foreground load is never adopted");
        assert!(
            !set.adopt(&warm_many),
            "a warm the split could beat is not adopted"
        );
        assert!(!one.adopted());
        assert!(set.adopt(&warm_one));
        assert!(one.adopted(), "the warm's holder sees it was adopted");
        assert!(!set.adopt(&test_key(9)), "nothing to adopt");
        drop(one);
        assert!(!set.is_claimed(&warm_one));
    }

    /// A reader who leaves an adopted warm takes the adoption with them: the warm goes
    /// back to being speculative (coloured, ranked, its oversized row dropped on the
    /// worker), keeps its claim, and can be adopted again by a return to the row.
    #[test]
    fn unadopting_a_warm_returns_it_to_speculative_and_it_can_be_adopted_again() {
        let set = ClaimMap::default();
        let (fg, warm) = (test_key(1), test_key(2));
        let _f = set.try_claim(fg.clone(), ClaimKind::Foreground).unwrap();
        let held = set
            .try_claim(
                warm.clone(),
                ClaimKind::Warm {
                    adoptable: true,
                    adopted: false,
                },
            )
            .unwrap();
        assert!(set.adopt(&warm));
        assert!(held.adopted());

        set.unadopt(&warm);
        assert!(!held.adopted(), "the holder sees the reader left");
        assert_eq!(
            set.lock().get(&warm),
            Some(&ClaimKind::Warm {
                adoptable: true,
                adopted: false
            }),
            "still claimed, still adoptable"
        );
        assert!(set.adopt(&warm), "a return to the row re-adopts it");
        assert!(held.adopted());

        set.unadopt(&fg);
        assert_eq!(
            set.lock().get(&fg),
            Some(&ClaimKind::Foreground),
            "a foreground claim is untouched"
        );
        set.unadopt(&test_key(9));
        assert!(!set.is_claimed(&test_key(9)), "nothing is claimed by it");
    }

    /// A band's early cut keeps exactly the targets nothing claims, and a released
    /// claim stops filtering its key.
    #[test]
    fn retain_unclaimed_keeps_only_the_unclaimed_keys() {
        let set = ClaimMap::default();
        let held = set.try_claim(test_key(2), ClaimKind::Foreground).unwrap();
        let mut keys: VecDeque<DiffCacheKey> = (1..=3).map(test_key).collect();
        set.retain_unclaimed(&mut keys, |k| k);
        assert!(keys == [test_key(1), test_key(3)]);
        drop(held);
        let mut keys: VecDeque<DiffCacheKey> = (1..=3).map(test_key).collect();
        set.retain_unclaimed(&mut keys, |k| k);
        assert_eq!(keys.len(), 3, "a released claim filters nothing");
    }

    /// The shared in-flight claim set: one claim per key at a time, released on
    /// drop — including a panicking worker's unwind — so overlapping prefetch /
    /// diff-load dispatches dedupe without ever leaking a claim.
    #[test]
    fn inflight_claim_excludes_duplicates_and_releases_on_drop() {
        let set = ClaimMap::default();

        let claim = set
            .try_claim(test_key(1), ClaimKind::Foreground)
            .expect("first claim wins");
        assert!(
            set.try_claim(test_key(1), ClaimKind::Foreground).is_none(),
            "second claim on the same key must be refused"
        );
        assert!(
            set.try_claim(test_key(2), ClaimKind::Foreground).is_some(),
            "a different key is independent"
        );
        drop(claim);
        assert!(
            set.try_claim(test_key(1), ClaimKind::Foreground).is_some(),
            "dropping the claim must release the key"
        );

        // A worker that panics mid-compute still releases its claim on unwind.
        let panicked = ClaimMap::default();
        let inner = panicked.clone();
        let _ = std::panic::catch_unwind(move || {
            let _claim = inner.try_claim(test_key(1), ClaimKind::Foreground).unwrap();
            panic!("worker died");
        });
        assert!(
            panicked
                .try_claim(test_key(1), ClaimKind::Foreground)
                .is_some(),
            "a panicked holder must not leak its claim"
        );
    }
}

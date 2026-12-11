//! A supersession token shared between the UI thread and the workers it dispatches.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// A monotonic supersession token shared between the UI thread and a background worker.
/// The UI calls `bump()` on each dispatch to get a fresh token that supersedes every
/// earlier one; a worker (holding a clone) keeps its dispatch token and calls
/// `is_current(token)` to check it hasn't been superseded — before running and before
/// applying its result. Arc-backed, so it clones cheaply into worker closures. Replaces
/// the three hand-rolled `Arc<AtomicU64>` counters, so the "bump once per dispatch;
/// workers compare, never write" invariant lives in one place.
#[derive(Clone, Default)]
pub struct Epoch(Arc<AtomicU64>);

impl Epoch {
    /// Advance to a fresh token, superseding all earlier ones, and return it.
    pub fn bump(&self) -> u64 {
        self.0.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// The latest token issued (0 before any `bump`). For callers that remember a value
    /// and watch it change, rather than validating a token they hold.
    pub fn current(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }

    /// Whether `token` is still the latest issued — i.e. no later `bump()` has run.
    pub fn is_current(&self, token: u64) -> bool {
        self.current() == token
    }
}

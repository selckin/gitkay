//! The commit list's background loads, and the **reveal** that rides on them.
//!
//! The list loads a window at a time: the startup walk, a page more each time the
//! reader scrolls near the end, a whole rebuild when `.git` changes, and — when a hash
//! typed into the search box lies past the loaded rows — whatever it takes to reach it.
//! `HistoryLoader` owns what decides those loads: the epoch that supersedes them,
//! whether one is in flight, the oids a sorted walk cached, whether the list holds the
//! whole history, and the reveal's state.
//!
//! Pure in `pane_loader`'s way: the app tells it events — a page wanted, the search
//! text changed, a result landed, a list installed — together with what the commit
//! list looks like (`Rows`), and what is to be done comes back as a value: a
//! `HistoryDispatch` to send to a worker, or a `Settle` saying whether to jump to the
//! search's match. It never sees a commit or a repository.
//!
//! Every rule below was once a comment on one of `GitkApp`'s methods, each of which
//! wrote some of these fields — the reveal bumping the epoch and clearing the in-flight
//! flag of the history-load protocol directly — and the reveal's tests needed a whole
//! headless app over a real repository to reach any of them.

use crate::epoch::Epoch;
use crate::history::{HISTORY_OID_CAP, SeekMiss};
use crate::workers::{HistoryJobKind, HistoryLoad, next_history_page};
use crate::{LOAD_BATCH, oid_hex_starts_with};

/// A hash search that has to reach past the loaded rows, and what the search bar shows
/// in place of the match count while it does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShaReveal {
    /// Another history load is in flight, and the reveal waits for it. Dispatching
    /// would supersede it: a watcher rebuild superseded that way is simply lost, with
    /// nothing to re-arm it. So the reveal looks again once that load lands, against
    /// the rows it brought. The load can also be the reveal's own walk for a prefix of
    /// this query or one extending it, kept across the keystroke (`query_changed`): its
    /// rows are looked in the same way.
    Queued,
    /// The reveal's own load is in flight; its result selects the match.
    Searching,
    /// The reveal's own load is in flight a second time, after the first was lost: it
    /// failed, or the walk no longer lined up and came back as a rebuild. Losing this
    /// one too ends the reveal, so a load that keeps failing is retried once and is not
    /// re-dispatched for ever.
    Retrying,
    /// The search came back without the commit.
    Missed(SeekMiss),
}

/// A load to hand to a worker, under the epoch that supersedes it.
#[derive(Debug)]
pub struct HistoryDispatch {
    pub kind: HistoryJobKind,
    pub epoch: u64,
}

/// What the commit list looks like, for the loader's decisions.
#[derive(Clone, Copy)]
pub struct Rows<'a> {
    /// The search box's text, lowercased.
    pub query: &'a str,
    /// Whether any loaded row matches it.
    pub matched: bool,
    /// How many real commits are loaded — the virtual rows are not part of the walk.
    pub real: usize,
    /// The last loaded real commit, which a resumed walk anchors on.
    pub last_real: Option<git2::Oid>,
    /// Whether the list on screen is the real one, as opposed to the provisional
    /// stand-in or nothing yet. A provisional list cannot be extended: its order is
    /// approximate, and a resume skips a prefix it assumes the real walk produced.
    pub real_list: bool,
    /// Whether the scope can be revealed into at all: a path filter's rewrite and the
    /// reflog's numbering are whole-list computations with no prefix to resume.
    pub plain_scope: bool,
}

/// What a landed result turned out to be, as far as the loader is concerned. The app
/// installs the rows; this is only what they mean for the next load.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Landing {
    /// The worker failed, and brought nothing.
    Failed,
    /// A hash seek's answer: no commit has the prefix (up to the cap).
    Missed(SeekMiss),
    /// Rows appended below the loaded ones.
    Extended,
    /// The whole list replaced.
    Rebuilt,
}

impl Landing {
    pub const fn of(load: Option<&HistoryLoad>) -> Self {
        match load {
            None => Self::Failed,
            Some(HistoryLoad::Missed(miss)) => Self::Missed(*miss),
            Some(HistoryLoad::Extend { .. }) => Self::Extended,
            Some(HistoryLoad::Rebuild { .. }) => Self::Rebuilt,
        }
    }
}

/// A current result, taken off the in-flight slot by `arrive`: what the reveal was
/// doing when it landed, for `settle` to finish once the rows are installed.
#[must_use]
#[derive(Clone, Copy)]
pub struct Arrival {
    reveal: Option<ShaReveal>,
    rebuilt: bool,
    lost: bool,
}

/// What the app does once a landed result is installed.
#[derive(Debug, Default)]
pub struct Settle {
    /// Jump to the search's first match: the reveal found it.
    pub jump: bool,
    /// The reveal looks again.
    pub dispatch: Option<HistoryDispatch>,
}

/// The commit list's background loads and its reveal. See the module doc.
pub struct HistoryLoader {
    /// Supersedes a stale result; shared with each job so a deep walk can stop itself
    /// once it is no longer wanted.
    epoch: Epoch,
    /// A load of the current epoch is in flight. Stops the scroll extension
    /// re-dispatching every frame, and is what a reveal waits behind.
    inflight: bool,
    /// The ordered oids the last full sorted walk produced, when the scope has one.
    /// Pages after the first are hydrated from this instead of re-walking — ~2ms
    /// against a fresh ordering pass per page — and a reveal looks a hash up in it.
    oids: Option<Vec<git2::Oid>>,
    /// The list holds the whole history: the last load asked for more real commits
    /// than it brought.
    all_loaded: bool,
    /// Where a reveal stands, and what the search bar says about it.
    reveal: Option<ShaReveal>,
    /// The hash prefix the reveal's own load in flight is for: set by the dispatch a
    /// reveal makes, and cleared by any other dispatch, by the landing of the current
    /// result and by abandoning it. So `Some` means the load in flight is the reveal's,
    /// whatever `reveal` says.
    walk: Option<String>,
    /// The shortest hash prefix a search found in no commit of the whole history. A
    /// query extending it is absent too, so it is answered without walking again;
    /// typing the rest of a missing hash would otherwise walk the history once a
    /// keystroke. Forgotten whenever the list is replaced, since a new history may hold
    /// it, and never set for a capped miss, which says nothing past the cap.
    absent: Option<String>,
}

impl HistoryLoader {
    pub fn new() -> Self {
        Self {
            epoch: Epoch::default(),
            inflight: false,
            oids: None,
            all_loaded: true,
            reveal: None,
            walk: None,
            absent: None,
        }
    }

    /// The epoch a job checks itself against.
    pub const fn epoch(&self) -> &Epoch {
        &self.epoch
    }

    #[cfg(test)]
    pub const fn inflight(&self) -> bool {
        self.inflight
    }

    #[cfg(test)]
    pub const fn all_loaded(&self) -> bool {
        self.all_loaded
    }

    #[cfg(test)]
    pub const fn reveal(&self) -> Option<ShaReveal> {
        self.reveal
    }

    /// Whether the walk's oids are cached — the route a reveal or a page takes.
    #[cfg(test)]
    pub const fn cached(&self) -> bool {
        self.oids.is_some()
    }

    /// What the search bar says in place of the match count while a hash is searched
    /// for past the loaded rows, or once that search came back without it.
    pub fn status(&self) -> Option<String> {
        self.reveal.map(|reveal| match reveal {
            ShaReveal::Queued | ShaReveal::Searching | ShaReveal::Retrying => {
                "searching history…".to_string()
            }
            ShaReveal::Missed(SeekMiss::Absent) => "not in this history".to_string(),
            ShaReveal::Missed(SeekMiss::Capped) => {
                format!("not in the first {} commits", digits_grouped(seek_cap()))
            }
        })
    }

    /// Start a load. It supersedes whatever is in flight, the reveal's own walk
    /// included, so the reveal goes back to waiting and looks again against whatever
    /// this one brings.
    pub fn dispatch(&mut self, kind: HistoryJobKind) -> HistoryDispatch {
        let epoch = self.epoch.bump();
        self.inflight = true;
        self.walk = None;
        if matches!(
            self.reveal,
            Some(ShaReveal::Searching | ShaReveal::Retrying)
        ) {
            self.reveal = Some(ShaReveal::Queued);
        }
        HistoryDispatch { kind, epoch }
    }

    /// The reader scrolled near the end of the list: the next page, from the cached
    /// walk where it lines up, else by resuming the walk. Nothing while a load is in
    /// flight (it would be superseded, and the gate stops a dispatch per frame), once
    /// the whole history is loaded, or over a provisional list.
    pub fn page(&mut self, rows: &Rows<'_>) -> Option<HistoryDispatch> {
        if self.all_loaded || self.inflight || !rows.real_list {
            return None;
        }
        let last = rows.last_real?;
        let kind = next_history_page(self.oids.as_deref(), rows.real, last, LOAD_BATCH);
        Some(self.dispatch(kind))
    }

    /// The search text changed — `rows` already rematched against it. Whatever the
    /// previous text was waiting for is not what this one wants: the reveal starts
    /// over, and the reveal's own walk in flight is kept or abandoned.
    ///
    /// It is kept when the new query needs a load (the look went `Queued` behind the
    /// walk) and it and the walk's prefix are prefixes of one another: typing more of
    /// the hash, or backspacing while it is still a hash. Such a query matches on the
    /// path the walk is taking — a longer one at or after the walk's match, a shorter
    /// one at or before it — so the walk is progress, and its rows are looked in once
    /// they land. Restarting it from the loaded tail on every keystroke would reach a
    /// deep hash last, and on the cached route leave every earlier page building beside
    /// the reader's diff load.
    ///
    /// Anything else abandons it: appended, the rows of a search nobody wants any more
    /// would grow the list for good, up to the cap. The epoch moves, which drops its
    /// result and stops the walk, and nothing is in flight any more. Only the reveal's
    /// OWN load is ever abandoned: any other dispatch clears `walk`, so a load the
    /// reveal merely waits on is never lost.
    pub fn query_changed(&mut self, rows: &Rows<'_>) -> Option<HistoryDispatch> {
        self.reveal = None;
        // Taken before looking, so a walk this text dispatches is not mistaken for one
        // it found running.
        let walking = self.walk.clone();
        let dispatch = self.look(rows);
        let Some(walk) = walking else {
            return dispatch;
        };
        let wanted = self.reveal == Some(ShaReveal::Queued)
            && sha_query(rows.query)
                .is_some_and(|q| q.starts_with(walk.as_str()) || walk.starts_with(q));
        if wanted {
            return dispatch;
        }
        self.walk = None;
        self.epoch.bump();
        self.inflight = false;
        // It waited on the walk just abandoned, and nothing else is in flight now.
        if self.reveal == Some(ShaReveal::Queued) {
            return self.look(rows);
        }
        dispatch
    }

    /// Look for the query past the loaded rows: the first commit whose hash starts with
    /// it, to be loaded down to (and a page past, so it can be centred) and selected.
    ///
    /// Nothing unless the query is hash-shaped, no loaded row matched it, the scope is
    /// plain and the list is the real one. Answered without a load where it can be: the
    /// whole history already loaded, a prefix known absent, or a cached walk that lacks
    /// it. Otherwise it waits behind a load in flight, or dispatches its own — a page off
    /// the cached walk where the position is known, else a seek that resumes the walk.
    pub fn look(&mut self, rows: &Rows<'_>) -> Option<HistoryDispatch> {
        let prefix = sha_query(rows.query)?;
        if rows.matched || !rows.plain_scope || !rows.real_list {
            return None;
        }
        let known_absent = self
            .absent
            .as_deref()
            .is_some_and(|absent| prefix.starts_with(absent));
        // Every commit is already a row and none matched, or a shorter prefix of this
        // one is in no commit at all.
        if self.all_loaded || known_absent {
            self.record_miss(SeekMiss::Absent, rows.query);
            return None;
        }
        if self.inflight {
            self.reveal = Some(ShaReveal::Queued);
            return None;
        }
        let last_real = rows.last_real?;
        let skip = rows.real;
        let cap = seek_cap();
        let kind = if let Some(oids) = self.oids.as_deref() {
            let searched = &oids[..oids.len().min(cap)];
            let Some(position) = history_position(searched, prefix, skip) else {
                // A cache shorter than the cap is the whole history; one that reached
                // it stopped where the walk did.
                let miss = if oids.len() >= cap {
                    SeekMiss::Capped
                } else {
                    SeekMiss::Absent
                };
                self.record_miss(miss, rows.query);
                return None;
            };
            // Through the match and a page past it, so it can be centred rather than
            // sit on the last row. A cache that ends sooner hands over a short page,
            // which reads as the end of the history only where the cache is complete
            // (`next_history_page`).
            let max_new = position + 1 - skip + LOAD_BATCH;
            next_history_page(Some(oids), skip, last_real, max_new)
        } else {
            HistoryJobKind::Seek {
                prefix: prefix.to_string(),
                skip,
                expect_last: last_real,
                cap,
            }
        };
        let dispatch = self.dispatch(kind);
        self.reveal = Some(ShaReveal::Searching);
        self.walk = Some(prefix.to_string());
        Some(dispatch)
    }

    /// The search came back without the commit: say so, and remember an absent
    /// prefix so that typing more of it walks nothing.
    fn record_miss(&mut self, miss: SeekMiss, query: &str) {
        if miss == SeekMiss::Absent
            && let Some(query) = sha_query(query)
            // Keep the SHORTER prefix: it answers for every query the longer one
            // does, and for the ones backspacing returns to as well.
            && !self
                .absent
                .as_deref()
                .is_some_and(|absent| query.starts_with(absent))
        {
            self.absent = Some(query.to_string());
        }
        self.reveal = Some(ShaReveal::Missed(miss));
    }

    /// A result landed under `epoch`. `None` when it is superseded — the newer dispatch
    /// is still in flight — and the app drops it. Otherwise nothing is in flight any
    /// more, and the reveal's state is taken for `settle`: its own result brings the
    /// match or the miss, and any other load leaves it to look again.
    ///
    /// A seek's miss is answered here, before anything installs, and only to the reveal
    /// still waiting on it: a miss for text since retyped is nobody's answer. Unless the
    /// text only grew — a walk kept across the keystrokes that typed more of its hash
    /// found no commit with the shorter prefix, so none has the longer one either,
    /// absent or within the cap alike.
    pub fn arrive(&mut self, epoch: u64, landing: Landing, query: &str) -> Option<Arrival> {
        if !self.epoch.is_current(epoch) {
            return None;
        }
        self.inflight = false;
        let mut reveal = self.reveal.take();
        let walk = self.walk.take();
        if let Landing::Missed(miss) = landing {
            let answers = match reveal {
                Some(ShaReveal::Searching | ShaReveal::Retrying) => true,
                Some(ShaReveal::Queued) => walk
                    .as_deref()
                    .is_some_and(|w| sha_query(query).is_some_and(|q| q.starts_with(w))),
                Some(ShaReveal::Missed(_)) | None => false,
            };
            if answers {
                self.record_miss(miss, query);
                reveal = self.reveal;
            }
        }
        // A failed load, or a rebuild in place of the page the reveal asked for (its
        // walk no longer lined up), brought it nothing to select.
        let rebuilt = landing == Landing::Rebuilt;
        if rebuilt {
            // A new history may hold what the old one lacked.
            self.absent = None;
        }
        Some(Arrival {
            reveal,
            rebuilt,
            lost: rebuilt || landing == Landing::Failed,
        })
    }

    /// Rows were appended or the list re-derived: it now holds `real` real commits,
    /// after asking for `requested`. Fewer than asked means the history ended.
    pub const fn loaded(&mut self, real: usize, requested: usize) {
        self.all_loaded = real < requested;
    }

    /// A rebuilt list replaced the current one, with the oids its walk cached —
    /// assigned, not merged: the rows and the cache must describe the same walk, and
    /// `None` (a reflog, a path filter) means the scope has no cacheable prefix.
    pub fn rebuilt(&mut self, oids: Option<Vec<git2::Oid>>) {
        self.oids = oids;
    }

    /// The startup walk's list is installed: the real one, or the provisional stand-in.
    /// A provisional list is never "all there is", however short — the real walk decides
    /// that — and has no cacheable walk behind it. Any reveal state was about the list
    /// this one replaces; the app looks again (`look`) once it has rematched.
    pub fn installed_startup(
        &mut self,
        provisional: bool,
        real: usize,
        initial: usize,
        oids: Option<Vec<git2::Oid>>,
    ) {
        self.all_loaded = !provisional && real < initial;
        self.oids = oids;
        self.reveal = None;
        self.absent = None;
    }

    /// The landed result is installed and the list rematched (`rows`): finish the
    /// reveal it found pending.
    ///
    /// A pending reveal jumps to a match the rows brought. Without one it looks again
    /// when it was waiting on another load (`Queued`), and when its own load was lost —
    /// the second look being `Retrying`, and a loss there ending it. Every look is one
    /// dispatch for one landed result, and only `Queued` resets the retry, so a load
    /// that keeps failing is retried once rather than once a frame.
    ///
    /// A miss is put back while it is still true: across an extension or a failed
    /// load, which change no history, and across a rebuild when it is `Capped` — new
    /// commits almost never move it, and asking again would walk up to the cap on
    /// every `.git` change. A rebuild asks an `Absent` one again, since new commits may
    /// hold it, and any miss gives way to a loaded match, which a rebuild jumps to (an
    /// extension only adds rows below, and does not move the reader). With nothing
    /// pending, a rebuild still looks: it installs a new history, and a hash typed
    /// before the real list arrived was not looked for yet.
    pub fn settle(&mut self, arrival: Arrival, rows: &Rows<'_>) -> Settle {
        let Arrival {
            reveal,
            rebuilt,
            lost,
        } = arrival;
        let look = |this: &mut Self| Settle {
            jump: false,
            dispatch: this.look(rows),
        };
        match reveal {
            Some(ShaReveal::Queued | ShaReveal::Searching | ShaReveal::Retrying)
                if rows.matched =>
            {
                Settle {
                    jump: true,
                    dispatch: None,
                }
            }
            Some(ShaReveal::Queued) => look(self),
            Some(ShaReveal::Searching) if lost => {
                let settle = look(self);
                if self.reveal == Some(ShaReveal::Searching) {
                    self.reveal = Some(ShaReveal::Retrying);
                }
                settle
            }
            Some(ShaReveal::Missed(_)) if rows.matched => Settle {
                jump: rebuilt,
                dispatch: None,
            },
            Some(ShaReveal::Missed(SeekMiss::Absent)) | None if rebuilt => look(self),
            Some(missed @ ShaReveal::Missed(_)) => {
                self.reveal = Some(missed);
                Settle::default()
            }
            Some(ShaReveal::Searching | ShaReveal::Retrying) | None => Settle::default(),
        }
    }
}

/// The query as a hash prefix worth looking up past the loaded rows: 7–40 chars, all
/// lowercase hex. `q` is already lowercased.
///
/// Seven is git's default abbreviation, and the floor is what keeps a hash being typed
/// from firing a load per keystroke: `2`, `20`, `20b` would each reach a different
/// commit.
pub fn sha_query(q: &str) -> Option<&str> {
    ((7..=40).contains(&q.len()) && q.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
        .then_some(q)
}

/// The first position at or after `from` in the walk's ordered oids whose hex starts
/// with `prefix`.
fn history_position(oids: &[git2::Oid], prefix: &str, from: usize) -> Option<usize> {
    let after = oids.get(from..)?;
    let i = after
        .iter()
        .position(|&oid| oid_hex_starts_with(oid, prefix))?;
    Some(from + i)
}

/// How far into the history a hash search looks: `HISTORY_OID_CAP`, the most oids the
/// startup walk caches, so the cached route and the walking route stop at the same
/// place and say the same thing when they do.
#[cfg(not(test))]
const fn seek_cap() -> usize {
    HISTORY_OID_CAP
}

/// The test build's cap: `HISTORY_OID_CAP`, unless a test has lowered it
/// (`with_seek_cap`) so that running out of it happens on a fixture of a few hundred
/// commits. Read on the thread the reveal is dispatched from.
#[cfg(test)]
fn seek_cap() -> usize {
    FORCE_SEEK_CAP
        .with(std::cell::Cell::get)
        .unwrap_or(HISTORY_OID_CAP)
}

#[cfg(test)]
thread_local! {
    /// Set by `with_seek_cap` while a test wants a smaller hash-search cap.
    static FORCE_SEEK_CAP: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// Run `f` with the hash-search cap lowered to `cap` on this thread.
#[cfg(test)]
pub fn with_seek_cap<T>(cap: usize, f: impl FnOnce() -> T) -> T {
    struct Restore(Option<usize>);
    impl Drop for Restore {
        fn drop(&mut self) {
            FORCE_SEEK_CAP.with(|c| c.set(self.0));
        }
    }
    let _restore = Restore(FORCE_SEEK_CAP.with(std::cell::Cell::get));
    FORCE_SEEK_CAP.with(|c| c.set(Some(cap)));
    f()
}

/// `n` with its thousands separated by commas: `200,000`.
fn digits_grouped(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, d) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(d);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fake oid whose hex starts with `prefix`'s digits (padded with `n`).
    fn oid(hex: &str) -> git2::Oid {
        let mut full = hex.to_string();
        while full.len() < 40 {
            full.push('0');
        }
        git2::Oid::from_str(&full).unwrap()
    }

    /// A walk of `len` oids, `0000…01`, `0000…02`, … — none starting with `f`.
    fn walk(len: usize) -> Vec<git2::Oid> {
        (1..=len).map(|n| oid(&format!("{n:040x}")[..40])).collect()
    }

    /// A plain-scope real list of `real` loaded commits ending at `last`, searched for
    /// `query`, no loaded row matching.
    fn rows(query: &str, real: usize, last: git2::Oid) -> Rows<'_> {
        Rows {
            query,
            matched: false,
            real,
            last_real: Some(last),
            real_list: true,
            plain_scope: true,
        }
    }

    /// A loader over a startup list of 200 real rows, the walk cached or not, and the
    /// history longer than that.
    fn loader(cached: Option<Vec<git2::Oid>>) -> HistoryLoader {
        let mut l = HistoryLoader::new();
        l.installed_startup(false, 200, 200, cached);
        l
    }

    const FAR: &str = "ffff000";

    /// Land the current dispatch's result.
    fn land(l: &mut HistoryLoader, epoch: u64, landing: Landing, query: &str) -> Arrival {
        l.arrive(epoch, landing, query).expect("the current result")
    }

    #[test]
    fn a_sha_query_is_seven_to_forty_hex_characters() {
        assert_eq!(
            sha_query("20b175"),
            None,
            "six is short of git's abbreviation"
        );
        assert_eq!(sha_query("20b1752"), Some("20b1752"));
        assert_eq!(sha_query(&"a".repeat(40)), Some("a".repeat(40).as_str()));
        assert_eq!(sha_query(&"a".repeat(41)), None, "longer than any oid");
        assert_eq!(sha_query("20b175g"), None, "not hex");
        assert_eq!(sha_query("20b1752 "), None, "a space is not hex either");
    }

    #[test]
    fn a_history_position_is_the_first_match_at_or_after_from() {
        let oids: Vec<git2::Oid> = ["aaaa", "bbbb", "aaaa1", "cccc"]
            .iter()
            .map(|h| oid(h))
            .collect();
        assert_eq!(history_position(&oids, "aaaa", 0), Some(0));
        assert_eq!(
            history_position(&oids, "aaaa", 1),
            Some(2),
            "a match before `from` is already loaded and not the one wanted"
        );
        assert_eq!(history_position(&oids, "cccc", 3), Some(3));
        assert_eq!(history_position(&oids, "dddd", 0), None);
        assert_eq!(history_position(&oids, "aaaa", 9), None, "past the end");
    }

    #[test]
    fn digits_are_grouped_in_thousands() {
        assert_eq!(digits_grouped(0), "0");
        assert_eq!(digits_grouped(210), "210");
        assert_eq!(digits_grouped(1_000), "1,000");
        assert_eq!(digits_grouped(HISTORY_OID_CAP), "200,000");
        assert_eq!(digits_grouped(1_234_567), "1,234,567");
    }

    /// Nothing to reveal: a query that is not a hash, a loaded match, a scope with no
    /// prefix to resume, a list that is not the real one. No load, no reveal.
    #[test]
    fn a_reveal_needs_a_hash_no_loaded_row_matches_over_the_real_list_of_a_plain_scope() {
        let w = walk(400);
        let last = w[199];
        for (case, r) in [
            ("not a hash", rows("fix the", 200, last)),
            (
                "loaded match",
                Rows {
                    matched: true,
                    ..rows(FAR, 200, last)
                },
            ),
            (
                "path filter",
                Rows {
                    plain_scope: false,
                    ..rows(FAR, 200, last)
                },
            ),
            (
                "provisional",
                Rows {
                    real_list: false,
                    ..rows(FAR, 200, last)
                },
            ),
        ] {
            let mut l = loader(None);
            assert!(l.query_changed(&r).is_none(), "{case}");
            assert_eq!(l.reveal(), None, "{case}");
            assert!(!l.inflight(), "{case}");
            assert_eq!(l.status(), None, "{case}");
        }
    }

    /// The two routes: a cached walk is looked in, and the page served from it runs
    /// through the match and a page past it; without one a seek resumes the walk.
    #[test]
    fn a_reveal_pages_off_the_cached_walk_or_seeks_without_one() {
        let mut w = walk(400);
        w[300] = oid("ffff0001");
        let last = w[199];

        let mut l = loader(Some(w.clone()));
        let d = l.query_changed(&rows(FAR, 200, last)).expect("a load");
        match d.kind {
            HistoryJobKind::Hydrate { oids, max_new } => {
                assert_eq!(max_new, 300 + 1 - 200 + LOAD_BATCH);
                assert_eq!(
                    oids,
                    w[200..].to_vec(),
                    "a cache that ends sooner hands over a short page"
                );
            }
            other => panic!("expected a page off the cache, got {other:?}"),
        }
        assert_eq!(l.reveal(), Some(ShaReveal::Searching));
        assert!(l.inflight());
        assert_eq!(l.status().as_deref(), Some("searching history…"));

        let mut l = loader(None);
        let d = l.query_changed(&rows(FAR, 200, last)).expect("a load");
        match d.kind {
            HistoryJobKind::Seek {
                prefix,
                skip,
                expect_last,
                cap,
            } => {
                assert_eq!(
                    (prefix.as_str(), skip, expect_last, cap),
                    (FAR, 200, last, HISTORY_OID_CAP)
                );
            }
            other => panic!("expected a seek, got {other:?}"),
        }
        assert_eq!(l.reveal(), Some(ShaReveal::Searching));
    }

    /// A hash in no commit is answered without a load where the answer is already
    /// known: a complete cache lacks it, or the whole history is loaded. A capped cache
    /// says how far it looked instead.
    #[test]
    fn a_hash_in_no_commit_is_answered_without_a_load_where_it_can_be() {
        let w = walk(400);
        let last = w[199];
        let mut l = loader(Some(w.clone()));
        assert!(l.query_changed(&rows(FAR, 200, last)).is_none());
        assert!(!l.inflight(), "no load was dispatched");
        assert_eq!(l.reveal(), Some(ShaReveal::Missed(SeekMiss::Absent)));
        assert_eq!(l.status().as_deref(), Some("not in this history"));

        let mut l = loader(None);
        l.loaded(150, 200);
        assert!(l.all_loaded());
        assert!(l.query_changed(&rows(FAR, 150, last)).is_none());
        assert_eq!(l.reveal(), Some(ShaReveal::Missed(SeekMiss::Absent)));

        with_seek_cap(300, || {
            let mut l = loader(Some(w.clone()));
            assert!(l.query_changed(&rows(FAR, 200, last)).is_none());
            assert_eq!(l.reveal(), Some(ShaReveal::Missed(SeekMiss::Capped)));
            assert_eq!(l.status().as_deref(), Some("not in the first 300 commits"));
        });
    }

    /// A seek's miss answers the reveal waiting on it, and is remembered: a query
    /// extending an absent prefix, or backspacing back to it, walks nothing. A capped
    /// miss and a rebuilt history are not remembered.
    #[test]
    fn an_absent_prefix_answers_its_extensions_and_backspacing_without_a_walk() {
        let last = walk(200)[199];
        let mut l = loader(None);
        let d = l.query_changed(&rows("deadbeefdead", 200, last)).unwrap();
        let a = land(
            &mut l,
            d.epoch,
            Landing::Missed(SeekMiss::Absent),
            "deadbeefdead",
        );
        assert!(
            l.settle(a, &rows("deadbeefdead", 200, last))
                .dispatch
                .is_none()
        );
        assert_eq!(l.reveal(), Some(ShaReveal::Missed(SeekMiss::Absent)));

        for q in ["deadbeefdeadbe", "deadbeefdead"] {
            assert!(l.query_changed(&rows(q, 200, last)).is_none(), "{q}");
            assert_eq!(l.reveal(), Some(ShaReveal::Missed(SeekMiss::Absent)), "{q}");
        }
        assert!(
            l.query_changed(&rows("deadbeefdeac", 200, last)).is_some(),
            "control: a different prefix still walks"
        );

        // A rebuild replaces the history the answer was about.
        let mut l = loader(None);
        let d = l.query_changed(&rows("deadbeefdead", 200, last)).unwrap();
        let a = land(
            &mut l,
            d.epoch,
            Landing::Missed(SeekMiss::Absent),
            "deadbeefdead",
        );
        let _ = l.settle(a, &rows("deadbeefdead", 200, last));
        let _ = l.query_changed(&rows("", 200, last));
        let d = l.dispatch(HistoryJobKind::Rebuild { count: 200 });
        let a = land(&mut l, d.epoch, Landing::Rebuilt, "");
        let _ = l.settle(a, &rows("", 200, last));
        assert!(l.query_changed(&rows("deadbeefdeadb", 200, last)).is_some());

        // A capped miss says nothing past the cap.
        let mut l = loader(None);
        let d = l.query_changed(&rows(FAR, 200, last)).unwrap();
        let a = land(&mut l, d.epoch, Landing::Missed(SeekMiss::Capped), FAR);
        let _ = l.settle(a, &rows(FAR, 200, last));
        assert_eq!(l.reveal(), Some(ShaReveal::Missed(SeekMiss::Capped)));
        assert!(l.query_changed(&rows("ffff0001", 200, last)).is_some());
        assert_eq!(l.reveal(), Some(ShaReveal::Searching));
    }

    /// Typing more of a hash, or backspacing while it is still one, keeps the walk in
    /// flight and waits behind it; a kept walk's miss answers the longer query too.
    /// Anything else abandons it: the epoch moves (its result is dropped), and the
    /// scroll extension's gate is open again at once.
    #[test]
    fn a_reveals_walk_is_kept_while_the_query_extends_it_and_abandoned_otherwise() {
        let last = walk(200)[199];
        for q in ["ffff00012", "ffff000"] {
            let mut l = loader(None);
            let d = l.query_changed(&rows("ffff0001", 200, last)).unwrap();
            assert!(l.query_changed(&rows(q, 200, last)).is_none(), "{q}");
            assert_eq!(l.epoch().current(), d.epoch, "{q}: the walk was kept");
            assert_eq!(l.reveal(), Some(ShaReveal::Queued), "{q}");
            assert!(l.inflight(), "{q}");
        }
        // A kept walk's miss for the shorter prefix answers the longer one.
        let mut l = loader(None);
        let d = l.query_changed(&rows("deadbeefdead", 200, last)).unwrap();
        assert!(l.query_changed(&rows("deadbeefdeadb", 200, last)).is_none());
        let a = land(
            &mut l,
            d.epoch,
            Landing::Missed(SeekMiss::Absent),
            "deadbeefdeadb",
        );
        assert!(
            l.settle(a, &rows("deadbeefdeadb", 200, last))
                .dispatch
                .is_none()
        );
        assert_eq!(l.reveal(), Some(ShaReveal::Missed(SeekMiss::Absent)));
        assert_eq!(l.epoch().current(), d.epoch, "no second walk");
        assert!(
            l.query_changed(&rows("deadbeefdeadbe", 200, last))
                .is_none()
        );
        assert!(!l.inflight(), "the longer prefix was remembered absent");

        // Typed over, or cleared: abandoned.
        for over in ["", "nothing matches this", "ffff00", "abcdef1"] {
            let mut l = loader(None);
            let d = l.query_changed(&rows("ffff000", 200, last)).unwrap();
            let next = l.query_changed(&rows(over, 200, last));
            assert_ne!(l.epoch().current(), d.epoch, "{over:?}: abandoned");
            assert!(
                l.arrive(d.epoch, Landing::Extended, over).is_none(),
                "{over:?}: its result is dropped"
            );
            if over == "abcdef1" {
                assert!(next.is_some(), "a different hash walks for itself");
                assert_eq!(l.reveal(), Some(ShaReveal::Searching));
            } else {
                assert!(next.is_none(), "{over:?}");
                assert_eq!(l.reveal(), None, "{over:?}");
                assert!(!l.inflight(), "{over:?}: the extension's gate is open");
                assert!(l.page(&rows(over, 200, last)).is_some(), "{over:?}");
            }
        }
    }

    /// A reveal never supersedes another history load: typed while one is in flight it
    /// waits, and a load dispatched over a reveal sends it back to waiting. Either way
    /// it looks again once that load lands — and jumps if the rows brought the match.
    #[test]
    fn a_reveal_waits_for_a_history_load_already_in_flight() {
        let last = walk(200)[199];
        for reveal_first in [false, true] {
            let mut l = loader(None);
            let rebuild = if reveal_first {
                assert!(l.query_changed(&rows(FAR, 200, last)).is_some());
                l.dispatch(HistoryJobKind::Rebuild { count: 200 })
            } else {
                let d = l.dispatch(HistoryJobKind::Rebuild { count: 200 });
                assert!(
                    l.query_changed(&rows(FAR, 200, last)).is_none(),
                    "no second load"
                );
                d
            };
            assert_eq!(
                l.reveal(),
                Some(ShaReveal::Queued),
                "reveal_first={reveal_first}"
            );
            assert_eq!(l.status().as_deref(), Some("searching history…"));
            let a = land(&mut l, rebuild.epoch, Landing::Rebuilt, FAR);
            let settle = l.settle(a, &rows(FAR, 200, last));
            assert!(!settle.jump);
            assert!(
                settle.dispatch.is_some(),
                "reveal_first={reveal_first}: it looks again"
            );
            assert_eq!(l.reveal(), Some(ShaReveal::Searching));
        }
        // The load it waited on brought the match.
        let mut l = loader(None);
        let d = l.dispatch(HistoryJobKind::Rebuild { count: 200 });
        let _ = l.query_changed(&rows(FAR, 200, last));
        let a = land(&mut l, d.epoch, Landing::Rebuilt, FAR);
        let settle = l.settle(
            a,
            &Rows {
                matched: true,
                ..rows(FAR, 200, last)
            },
        );
        assert!(settle.jump && settle.dispatch.is_none());
        assert_eq!(l.reveal(), None);
    }

    /// A lost load — failed, or a rebuild in place of the reveal's page — is retried,
    /// once: a second loss ends the reveal with no further load.
    #[test]
    fn a_lost_reveal_load_is_retried_once() {
        let last = walk(200)[199];
        for lost in [Landing::Failed, Landing::Rebuilt] {
            let mut l = loader(None);
            let d = l.query_changed(&rows(FAR, 200, last)).unwrap();
            let a = land(&mut l, d.epoch, lost, FAR);
            let retry = l
                .settle(a, &rows(FAR, 200, last))
                .dispatch
                .expect("a retry");
            assert_eq!(l.reveal(), Some(ShaReveal::Retrying), "{lost:?}");
            let a = land(&mut l, retry.epoch, lost, FAR);
            let settle = l.settle(a, &rows(FAR, 200, last));
            assert!(
                settle.dispatch.is_none(),
                "{lost:?}: a second loss dispatches nothing"
            );
            assert_eq!(l.reveal(), None, "{lost:?}: and ends the reveal");
            assert!(!l.inflight());
        }
    }

    /// A miss is an answer about the query and the history: a load that changes
    /// neither leaves it on screen, and so does a rebuild of a capped one. A rebuild
    /// searches an absent hash again, and one that loaded a capped hash jumps to it.
    #[test]
    fn a_miss_stands_until_the_history_could_have_changed_it() {
        let last = walk(200)[199];
        let missed = |miss| {
            let mut l = loader(None);
            let d = l.query_changed(&rows(FAR, 200, last)).unwrap();
            let a = land(&mut l, d.epoch, Landing::Missed(miss), FAR);
            let _ = l.settle(a, &rows(FAR, 200, last));
            assert_eq!(l.reveal(), Some(ShaReveal::Missed(miss)));
            l
        };
        for miss in [SeekMiss::Absent, SeekMiss::Capped] {
            for landing in [Landing::Extended, Landing::Failed] {
                let mut l = missed(miss);
                let d = l.dispatch(HistoryJobKind::Rebuild { count: 200 });
                let a = land(&mut l, d.epoch, landing, FAR);
                let settle = l.settle(a, &rows(FAR, 200, last));
                assert!(
                    settle.dispatch.is_none() && !settle.jump,
                    "{miss:?} {landing:?}"
                );
                assert_eq!(
                    l.reveal(),
                    Some(ShaReveal::Missed(miss)),
                    "{miss:?} {landing:?}"
                );
            }
        }
        // A rebuild: absent is asked again, capped is kept with no walk.
        let mut l = missed(SeekMiss::Absent);
        let d = l.dispatch(HistoryJobKind::Rebuild { count: 200 });
        let a = land(&mut l, d.epoch, Landing::Rebuilt, FAR);
        assert!(l.settle(a, &rows(FAR, 200, last)).dispatch.is_some());
        let mut l = missed(SeekMiss::Capped);
        let d = l.dispatch(HistoryJobKind::Rebuild { count: 200 });
        let a = land(&mut l, d.epoch, Landing::Rebuilt, FAR);
        assert!(l.settle(a, &rows(FAR, 200, last)).dispatch.is_none());
        assert_eq!(l.reveal(), Some(ShaReveal::Missed(SeekMiss::Capped)));
        assert!(!l.inflight());
        assert!(l.query_changed(&rows("", 200, last)).is_none());
        assert_eq!(l.reveal(), None, "a text change still clears it");

        // A rebuild that loaded it: the match, jumped to. An extension that did only
        // drops the miss — it adds rows below and does not move the reader.
        for (landing, jump) in [(Landing::Rebuilt, true), (Landing::Extended, false)] {
            let mut l = missed(SeekMiss::Capped);
            let d = l.dispatch(HistoryJobKind::Rebuild { count: 200 });
            let a = land(&mut l, d.epoch, landing, FAR);
            let settle = l.settle(
                a,
                &Rows {
                    matched: true,
                    ..rows(FAR, 200, last)
                },
            );
            assert_eq!(settle.jump, jump, "{landing:?}");
            assert_eq!(l.reveal(), None, "{landing:?}");
        }
    }

    /// A hash typed before the real list landed was not looked for. A rebuild that
    /// replaces the startup walk looks for it, nothing having been pending.
    #[test]
    fn a_rebuild_looks_for_a_hash_typed_before_the_list() {
        let last = walk(200)[199];
        let mut l = loader(None);
        let before = Rows {
            real_list: false,
            ..rows(FAR, 0, last)
        };
        assert!(l.query_changed(&before).is_none());
        assert_eq!(l.reveal(), None, "control: not before the real list");
        let d = l.dispatch(HistoryJobKind::Rebuild { count: 200 });
        let a = land(&mut l, d.epoch, Landing::Rebuilt, FAR);
        assert!(l.settle(a, &rows(FAR, 200, last)).dispatch.is_some());
        assert_eq!(l.reveal(), Some(ShaReveal::Searching));
        // An extension landing with nothing pending looks for nothing.
        let mut l = loader(None);
        let d = l.dispatch(HistoryJobKind::Rebuild { count: 200 });
        let a = land(&mut l, d.epoch, Landing::Extended, FAR);
        assert!(l.settle(a, &rows(FAR, 200, last)).dispatch.is_none());
    }

    /// The scroll extension: a page off the cache where it lines up, a resumed walk
    /// otherwise, and nothing while a load is in flight, once the history is complete,
    /// or over a provisional list. A superseded result is dropped and leaves the newer
    /// load in flight.
    #[test]
    fn the_next_page_waits_for_the_load_in_flight_and_ends_with_the_history() {
        let w = walk(1000);
        let last = w[199];
        let mut l = loader(Some(w.clone()));
        let d = l.page(&rows("", 200, last)).expect("a page");
        assert!(matches!(d.kind, HistoryJobKind::Hydrate { ref oids, .. } if oids[0] == w[200]));
        assert!(l.page(&rows("", 200, last)).is_none(), "one at a time");

        let newer = l.dispatch(HistoryJobKind::Rebuild { count: 200 });
        assert!(
            l.arrive(d.epoch, Landing::Extended, "").is_none(),
            "superseded"
        );
        assert!(l.inflight(), "the newer load is still in flight");
        let a = land(&mut l, newer.epoch, Landing::Rebuilt, "");
        let _ = l.settle(a, &rows("", 200, last));
        assert!(!l.inflight());

        let mut l = loader(None);
        let d = l.page(&rows("", 200, last)).expect("a page");
        assert!(matches!(
            d.kind,
            HistoryJobKind::Extend {
                skip: 200,
                max_new: LOAD_BATCH,
                ..
            }
        ));
        let a = land(&mut l, d.epoch, Landing::Extended, "");
        // A page that came back full says nothing about the end.
        l.loaded(700, 700);
        let _ = l.settle(a, &rows("", 700, last));
        let d = l
            .page(&rows("", 700, last))
            .expect("a full page is not the end");
        let a = land(&mut l, d.epoch, Landing::Extended, "");
        l.loaded(950, 1200);
        let _ = l.settle(a, &rows("", 950, last));
        assert!(l.page(&rows("", 950, last)).is_none(), "the history ended");

        let mut l = HistoryLoader::new();
        l.installed_startup(true, 120, 200, None);
        assert!(!l.all_loaded(), "a provisional list is never all there is");
        assert!(
            l.page(&Rows {
                real_list: false,
                ..rows("", 120, last)
            })
            .is_none()
        );
    }
}

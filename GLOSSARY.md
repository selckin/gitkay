# gitkay

A git history viewer: a commit list with its graph above, the selected commit's diff
below. These are the names its parts go by.

## Language

**Commit list**:
The rows of history the window shows, the **virtual rows** included, with the selection
and the search matches over them.
_Avoid_: history view, commit view, graph

**Provisional list**:
A best-effort **commit list** shown while a slow walk is still ordering the history,
replaced by the real one when that lands.
_Avoid_: stand-in list, quick list

**Diff pane**:
The lower pane, showing the selected row's diff beside its file list.
_Avoid_: diff view, patch view

**Shown diff**:
The diff the **diff pane** displays, together with the file list laid out from it.
_Avoid_: displayed diff, current diff, diff content

**Wait**:
The **diff pane** expecting a diff it does not show yet. A selection arms it; an
install, a failure, or the reader moving on ends it.
_Avoid_: loading state, pending load

**Foreground load**:
Building the diff of the row the reader has selected, which the **diff pane** waits on.
_Avoid_: diff job, background load

**Warm**:
Building a diff speculatively, for a row near the reader that nobody has selected yet,
so it is ready if they do.
_Avoid_: prefetch job, background load

**Prefetch band**:
The rows around the commit list's view that are **warmed**.
_Avoid_: prefetch window, neighbourhood

**Adopted warm**:
A **warm** of the selected row that the **diff pane** waits on instead of starting a
**foreground load** of its own.
_Avoid_: reused warm, shared build

**Colour pass**:
Syntax-colouring a diff's rows, a file at a time, off the frame loop.
_Avoid_: highlight job, tokenize pass

**Settled**:
The **diff pane**'s diff with no **colour pass** running for it. The **prefetch band**
waits for it.
_Avoid_: highlighted, fully coloured (a pass stopped by its budget leaves rows plain and
is still settled)

**Reveal**:
Loading the commit list down to a commit whose hash the reader typed into the search
box, when it lies past the rows loaded so far, so the search can select it.
_Avoid_: deep search, hash seek (that is one of its two routes)

**Reading position**:
Where in the **diff pane** the reader is: a line of the diff, and how far its file list
is scrolled.
_Avoid_: scroll row, scroll offset (a line is not a row once long lines wrap)

**Anchor**:
A **reading position** taken just before the row on screen is rebuilt under new
settings, and found again in the rebuilt diff.
_Avoid_: bookmark, saved scroll

**Remembered position**:
The **reading position** a commit's diff was left at, kept for the session and restored
when the reader selects that commit again.
_Avoid_: scroll memory (a field's name), saved position

**Stats column**:
The per-commit change counts the commit list shows beside each summary: files changed,
and lines added and removed.
_Avoid_: stats cells (that is its drawing), commit stats (a function's name)

**Stats ledger**:
The record of which commits are **answered** and which are **owed** in the
**stats column**.
_Avoid_: stats cache, stats map

**Answered**:
A commit the **stats ledger** holds an answer for that satisfies what the
**stats column** currently asks: its counts, counts deliberately withheld, or a recorded
failure.
_Avoid_: known, computed, cached

**Owed**:
A commit that is not **answered**, so its counts are still to be computed. A commit
answered with file counts alone becomes owed again when the column starts asking for
line counts.
_Avoid_: missing, pending, unknown

**Virtual row**:
A commit-list row whose diff is not one commit's own: the uncommitted changes, the
staged changes, and the combined range.
_Avoid_: fake commit, pseudo-commit, sentinel row

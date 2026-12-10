# gitkay

A git history viewer: a commit list with its graph above, the selected commit's diff
below. These are the names its parts go by.

## Language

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

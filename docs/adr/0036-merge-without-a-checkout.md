# ADR-0036: Merge a branch without a checkout

- **Status:** Accepted; extends the backend interface of [ADR-0007](0007-storage-backend-interface.md)
- **Date:** 2026-12-24

## Context

An agent can branch, write and read without a checkout, but bringing the branch
back needs a clone. That is also where parallel agents collide, and a conflict on
the command line is text to be parsed ([ADR-0035](0035-first-use-before-preview.md)).

The backend creates commits with one parent only
([proto](../../vendor/enroute/proto/enroute/api/v1alpha1/commit.proto)), so
`Capabilities::merge_commits` is false. It can answer ancestry and merge bases, and
it moves a ref with compare-and-swap.

## Decision

Add one operation, `merge_branch`, with scope `repo:write`.

**Input:** `repository_id`, `source` (a branch), `target?` (the default branch),
`expected_source?` and `expected_target?` (commit IDs), `message?`, `provenance?`,
`resolutions?`, and `dry_run?`.

**Result:** `status`, the `source_commit_id`, `target_commit_id` and
`merge_base_id` that it was computed from, and:

| `status` | Meaning | Target |
| --- | --- | --- |
| `up_to_date` | The target already has everything from the source | Unchanged |
| `fast_forward` | The source contains the target | Moves to the source commit; no new commit |
| `squashed` | Both had new commits and merged cleanly | One new commit with the source's changes |
| `conflicts` | The listed paths need a decision | Unchanged |

`commit_id` is what the target points at afterwards. With `dry_run` nothing changes,
`commit_id` is absent, and `status` says what would happen. When both sides have new
commits but the result equals the target's files, the answer is `up_to_date`: no empty
commit is made.

**Conflicts are a result, not an error.** The request was valid and the answer is
data. Each conflict has a `path`, a `kind` (`content`, `binary`, `too_large`,
`added_by_both`, `modified_and_deleted`, `type`, `directory_and_file`, `submodule`), and the blob IDs of
the base, target and source where they exist. A `content` conflict also has `hunks`:
each conflicting place with standard conflict markers and three lines around it, up to
16 KiB per file and 64 KiB per response, with `hunks_truncated` when some are left out.
At most 100 conflicts are listed, with `conflict_count` for the total.

**Resolving needs no checkout either.** The caller repeats the request with
`resolutions`, one per path:

- `take` with `side` `source` or `target`: use that side's whole file and mode, or its
  deletion. What the other side changed elsewhere in the file is dropped;
- `edit`: exact replacements, as in `write_changeset`, applied to the file with its
  conflict markers. It is refused while a marker of the merge remains;
- `put` or `delete`, as in `write_changeset`, except that a `put` without a mode keeps
  the merged one. Without a common version it keeps the target's, or else the source's.
  If only one side is a symbolic link, a mode is required.

A resolution for a path without a conflict is refused, so that a merge cannot carry
unrelated edits. Resolving some of the conflicts returns the rest, so more than 100 can
be worked through. `expected_source` and `expected_target` are required with
resolutions, because a resolution is only valid for the commits it was made for. A
repeated request with new resolutions is a new request and needs a new idempotency key.

**What counts as a clean merge.** Paths are compared across the merge base, the target
and the source:

- A path that only one side changed takes that side's version. The same change on
  both sides is one change. When one side changed only the mode and the other only the
  contents, both apply.
- A regular text file that both sides changed is merged by lines. Changes that overlap
  or touch conflict, unless they are identical. Among repeated lines, such as closing
  braces, a change could be placed at several equal positions; changes that would touch
  at any of them conflict. Files with a NUL byte in the first 8000 bytes are binary, as
  in Git.
- Comparing two files with little in common takes time that grows with the product of
  their line counts, and other writes to the repository wait. A file over 1 MiB or
  20,000 lines that both sides changed is therefore a `too_large` conflict. So are the
  files left when one merge has used up its total for such comparisons, about five
  files of that size.
- Everything else that both sides changed is a conflict, including symbolic links. So is
  a path that is a file in the result of one side and a directory in that of the other.
- `line_merged` lists the files, up to 100, that both sides changed and that were merged
  by lines. They deserve a second look.

**Where this differs from Git.** Renames are not detected: a file renamed on one side
and edited on the other is a `modified_and_deleted` conflict, and a file added to a
directory that the other side renamed stays in the old directory. `.gitattributes` is
not read, so `merge=union`, `-merge` and custom merge drivers have no effect.

**When it refuses.** No common history, several merge bases, or a base search that the
backend stopped early give `invalid_request`, with the advice to merge using Git. So do
squashes that change more than 1000 paths; a fast-forward only moves the branch and has
no such limit. New contents above the backend's commit size
give `payload_too_large`. A path that the backend cannot write, such as one that is not
UTF-8, and a path that turns from a file into a directory or back, give
`unsupported_path`, also when only one side changed it. The same holds for an added or
changed submodule. A missing branch is `not_found`, and an expired one `branch_expired`.

Line merging uses `imara-diff` (Apache-2.0) with a small merge on top. We compared
candidates with `git merge-file` on 5000 random edits of code-like files. `diffy`
accepted 12 merges that Git refuses and once produced different contents; `gix-merge`
would add 68 packages. The merge described here did neither in that sample.

Repeated lines are harder: there Git's own algorithms, Myers and histogram, disagree with
each other. In 80,000 random merges of code-like files with repeated lines and copied
blocks, the merge accepted 6 that both refuse, and never produced contents that neither
does. The price is caution: 2 to 3% of the merges that both accept are conflicts here. A
sample is not proof; a smaller comparison of both kinds runs as a test.

**Concurrency and retries.** The operation resolves each branch once and saves the
commit IDs and the commit's identity and time with its idempotency reservation. Not the
contents: a retry computes the same result again from the same commits. It writes with
compare-and-swap on the target commit. If the target moved, the answer is
`ref_conflict`, and nothing was written. A retry after a lost response can also get
`ref_conflict`, as for `write_changeset`; repeating the merge then answers
`up_to_date`. A fast-forward that finds the target at the source commit has succeeded.
The source branch is not changed. An ephemeral source still expires on its own.

**Attribution.** A squashed commit is authored by the calling identity and gets a
provenance record like any API write. The default message names both branches and the
source commit. The response has the path collision warnings of `write_changeset`.

**Backend interface.** `Backend` gains `merge_bases(a, b)`, which returns every base
or says that the search was incomplete. It joins the conformance suite.

## Consequences

- A squash does not record the source as a parent. The original commits and their
  authors are not part of the target's history, and are reclaimed with an ephemeral
  source.
- Merging the same branch again compares with the old merge base. Later edits to the
  same lines can conflict. Worse, if the target has since reverted a squashed change,
  the merge applies it again without a conflict, because the target looks unchanged
  since the base. After a squash, start a new branch from the target.
- To keep every commit, bring the source up to date with Git first, so that it
  fast-forwards.
- A clean merge can still be wrong: two changes in different files can break each
  other. Ellinden does not build or test. Run checks on the result, or use `dry_run`
  and test before landing.
- Other API writes to the repository wait while a merge is computed. Only subtrees that
  differ are read.
- Merge policy (Phase 3) will decide who may land on which branch. It has to cover this
  operation, Git pushes, and `restore_branch`
  ([ADR-0037](0037-recoverable-branches.md)).
- When the backend can write merge commits, a `merged` status can be added without
  changing the others.

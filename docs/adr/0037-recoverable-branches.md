# ADR-0037: Keep rewritten and deleted branches recoverable

- **Status:** Accepted; adds policy to the `pre_receive` check of [ADR-0008](0008-git-traffic-authorization.md), and uses the ephemeral branches of [ADR-0009](0009-ephemeral-branch-reclamation.md)
- **Date:** 2026-12-24

## Context

Agents force-push over other people's commits and delete branches they were not asked
to touch ([ADR-0035](0035-first-use-before-preview.md)). Ellinden's API cannot do
either: `write_changeset` only adds commits. A Git push can, with any token that has
`repo:write`. After compaction, the replaced commits are gone from storage too.

Ellinden knows which pushes come from agents. For every command, before anything
lands, the backend reports the old and new object and whether the new one leaves the
old one behind.

Merge policy and approvals (Phase 3) decide what *should* land. This decision covers
accidents only.

## Decision

**Only a person may rewrite the default branch or a tag.** From any other identity,
`pre_receive` refuses to move the default branch to a commit that does not contain its
current one, to move or delete an existing tag, and to rewrite or delete any other ref
outside `refs/heads/`, such as `refs/notes/commits`. The message says what to do
instead. The backend already refuses to delete the default branch for everyone.

**Rewriting or deleting a branch leaves a backup.** Before `pre_receive` accepts a
command, from anyone, that deletes a branch under `refs/heads/` or moves it to a commit
that does not contain the old one, Ellinden keeps the old commit as an ephemeral branch
named `refs/ellinden-backup/<branch ID>`, and records the original name with it.

- **No backup is made when nothing would be lost:** the old commit is contained in the
  default branch, as after deleting a merged branch, or the same branch already has a
  live backup of the same commit that lasts almost as long as a new one would: a tenth
  of the time less, and at most one hour. For an ephemeral branch, only its own backups
  count, not those of an earlier branch with the same name. The default branch does not
  count while its own current commit has a live backup, or had one that was deleted in
  the last ten minutes: a push may be about to move it.
- A backup lives seven days, or `branches.max_ttl_seconds` if that is shorter. The
  backup of an ephemeral branch does not outlive the deadline that the branch had when
  the backup was made. Extending or promoting the branch later does not extend it.
- If a needed backup cannot be made, the command is refused.
- One push can rewrite or delete at most 100 branches and make at most 20 backups. This
  bounds the work inside the hook, and stops a mistaken `git push --mirror`.
- A repository can hold at most 2000 live backups, and one identity can have made at most
  half of them, so that a runaway agent does not use up everyone's room.
- A push over the limits for one push loses all its commands that rewrite or delete a
  branch, or that need a backup. Without room in the repository, only the backups that
  do not fit are refused. The message says why.
- If the push does not land afterwards, the backup stays until it expires.

**Backups are not fetched by default.** They are outside `refs/heads/`, like rescue
refs, so `git fetch` and `git clone` do not copy them. Whoever may read the repository
can see them with `git ls-remote` and fetch one by name.

**Backups cannot be written.** Git pushes refuse names under `refs/ellinden-backup/`, and
API operations write only to names under `refs/heads/`. There is one
exception: a person with `repo:admin` may delete a backup with
`git push <remote> :refs/ellinden-backup/<branch ID>`. That is for content that must not
stay, such as a pushed secret. As with every deleted ref, the objects stay in storage until the next
compaction. The push lands after Ellinden has allowed it, so from then on later pushes and
restores do not rely on the backup. Until the ref is gone it can still be listed and
restored, and counts towards the limits.

**Finding and restoring.** `list_branches` returns `backup_of` for a backup, and takes
`backup_of` to list only the live backups of one branch. `restore_branch` (`repo:write`)
takes `repository_id` and the `branch_id` of a backup, and points the original branch at
the backed-up commit again, creating it if it is gone.

- It backs up the current commit first, by the same rules, so a restore can be undone.
- The rule for the default branch applies: only a person can restore it to a commit that
  does not contain its current one.
- An ephemeral branch that is still live can be restored too, and keeps its deadline. If
  another ephemeral branch has the original name by then, the answer is
  `invalid_request`, because the commits would expire with it. Each backup records which
  ephemeral branch had the name, so this does not depend on the clock.
- While the repository is fenced, or has no room for the backup of the current commit,
  the answer is `repository_busy`.
- The move uses compare-and-swap on the commit that was backed up. If the branch is
  already at the wanted commit, the restore has succeeded; a retry makes no second
  backup.

## Why ephemeral branches

A separate journal of ref changes would need its own table, retention, protection from
compaction, and operations. An ephemeral branch already has a durable creation receipt,
survives compaction, expires, and is reclaimed. A few nullable
columns record what it backs up. ADR-0022 plans a history of who pushed what. That is a record of events and
keeps no objects alive, so it does not replace a backup.

## Consequences

- An expired backup counts as an expired branch, so a repository whose branches are
  rewritten often is compacted more often: at most once per `max_delay`, or after
  `max_expired` expiries ([lifecycle](../branch-lifecycle.md)).
- Storage of rewritten commits is held for up to seven days longer.
- Force-pushing to remove a secret does not remove it at once. Delete the backup, and
  revoke the secret in any case.
- A push that rewrites or deletes branches waits for other writes to the repository, and
  then takes two ref listings, and for each branch an ancestry query, two metadata reads
  and, if a backup is needed, a metadata transaction and a ref creation. Pushes that only
  add commits are unchanged.
- Several identities together can still fill the 2000 backups. Until some expire or a
  person with `repo:admin` deletes some, pushes that need a new backup are refused.
- An agent that uses a person's token is treated as that person. Give agents their own
  identity (`ellinden admin connect`).
- Tags that people move or delete get no backup.
- Work that was never pushed is outside Ellinden and cannot be restored.

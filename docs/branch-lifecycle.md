# Ephemeral branches and storage reclamation

The lifecycle uses the pinned Enroute `0.4.2-ellinden.1` backend with
[durable creation receipts](adr/0015-durable-ref-creation-receipts.md) and
[durable seals](adr/0013-sealed-generation-reclamation.md). Unpatched Enroute is
not compatible. The deployment runs one Ellinden process per SQLite store.

## Branch ownership and expiry

`create_ephemeral_branch` creates an absent branch at a commit and returns its
`branch_id`. The default TTL is one hour; the configured maximum is seven days.
A permanent Git branch cannot be adopted by this operation, and the default
branch cannot be ephemeral. Ellinden records the
creation intent before the backend call; Enroute atomically retains the winning
or losing result under that branch ID. Losing the response cannot turn another
writer's permanent branch into an ephemeral branch, even at the same commit.
Pending creation returns `repository_busy` for name-based reads and writes until
the worker resolves its receipt.

`extend_branch` sets the deadline to the later of its current deadline and the
first attempt's time plus `ttl_seconds`. Replaying its idempotency key never adds
more time. `promote_branch` keeps the ref and removes its expiry. Both require a
still-active branch; neither revives one whose deadline has passed. Activity is
informational and never extends a TTL. `list_branches` lists lifecycle records,
including expired and promoted records; it is not a list of every Git ref.

From the deadline until reclamation or explicit name reuse, name-based reads and
writes return `branch_expired` (HTTP 410).
Git advertisement hides the ref and pre-receive rejects writes to it. The worker
resolves pending ownership, marks the record expiring, deletes the ref, and
records an unreclaimed expiry. It repeats deletion if a previously admitted push
recreates the old ref. An explicit new branch creation may reuse an expired name;
its new branch ID prevents the earlier expiry from deleting the new owner.

Raw object IDs can still be read while their objects remain in a generation.
Expiry is a storage lifecycle feature, not secret erasure or object-level access
control. Objects reachable through retained branches, tags, or rescue refs remain.

## Recover a rewritten or deleted branch

Before Git deletes a branch or replaces its tip with a commit that omits it,
Ellinden saves the old tip under `refs/ellinden-backup/<branch ID>`. It skips
commits still on the default branch, unless a push may be about to rewrite that
branch, and live duplicates for the same branch.
Only people can rewrite the default branch, move or delete an existing tag, or
rewrite or delete another ref outside `refs/heads/`. Those refs have no backups.

A backup lasts seven days at most. The configured TTL cap and the original
ephemeral branch's deadline can shorten it. If a backup fails, Ellinden refuses
the command. A backup can remain even if the push fails.

One push can rewrite or delete up to 100 branches and make up to 20 backups. A
repository holds up to 2000 live backups, and one identity up to half of them.
Over a limit for one push, all of its rewrites and deletions that count towards it
are refused, so split the push. When the repository is full, ask a person with
`repo:admin` to delete backups.

A normal clone or fetch skips these refs. Find a backup and recover its commit
on a new branch with Git, replacing `<branch ID>` with the ID you found.

```sh
git ls-remote origin 'refs/ellinden-backup/*'
git fetch origin refs/ellinden-backup/<branch ID>
git push origin FETCH_HEAD:refs/heads/recovered
```

To restore the original name, call `list_branches` with `repository_id` and
`backup_of` (for example, `refs/heads/work`). Pass the returned `branch_id`
and `repository_id` to [`restore_branch`](api/operations.md). It protects
the replaced tip by the same rules. An ephemeral branch that is still live can be
restored too, and keeps its deadline. If a newer ephemeral branch uses the name,
fetch the backup under another name.

Only a person with `repo:admin` can delete a backup early. Use
`git push origin :refs/ellinden-backup/<branch ID>`. There is no API delete
operation for backups. The record stays active until its deadline. The objects
can remain until compaction. Revoke any exposed secret immediately.
See [ADR-0037](adr/0037-recoverable-branches.md).

## Generation changes

Compaction starts when either the oldest unreclaimed expiry reaches 24 hours or
there are 100 unreclaimed expiries. A repo administrator can call
`request_compaction` sooner, including on a repository without expiries. An
existing running compaction is returned; retrying a request retains its assigned
compaction ID even if it finishes between attempts.

1. **Prepare:** allocate a never-reused destination generation and copy live refs
   while ordinary API and Git writes continue.
2. **Catch up:** fence new writes, record the exact expiry IDs and branch owners,
   copy again, and verify every live ref's object ID and symbolic HEAD.
3. **Switch:** atomically activate the new generation and remove the write fence.
   New Git authorizations use it immediately.
4. **Drain:** reconcile writes from Git requests authorized on the old generation.
   The default drain lasts one hour, with reconciliation every minute.
5. **Seal:** durably refuse all further writes to the old generation, reconcile
   its final state, then delete it. A missing seal acknowledgement never permits
   deletion. Enroute subsequently sweeps unreferenced layer files.

Copies target hidden temporary refs under `refs/ellinden/`; final active refs are
changed with compare-and-swap. A late backend response cannot overwrite a newer
active ref. Temporary refs are cleaned after completion and on later sweeps. Orphan discovery
uses one prefix-filtered ref listing per repository at most once per minute,
with its schedule persisted across restarts. It looks up only compaction IDs
actually found in that listing, rather than scanning all historical records.
Periodic discovery remains necessary because a previously admitted copy can
land after an earlier cleanup.
If the active ref moved independently, the late value is retained under
`refs/ellinden-rescue/<compaction-id>/<sha256-of-original-ref>/<object-id>`.
Multiple late values receive separate refs. These are ordinary visible, fetchable
refs but clients cannot write them. A conflicting deletion is recorded without
inventing a value. See [ADR-0016](adr/0016-multiple-rescue-values.md).

Each ref's reconciliation baseline advances after a successful CAS, including
deletions. This carries subsequent old-generation rollbacks and removals into
the active generation when no independent writer has changed it. A pending
intent saved before the CAS recovers that baseline after a lost response or
restart. See [ADR-0017](adr/0017-durable-reconciliation-progress.md).

`get_reclamation` reports `active_generation`, `fenced`, `unreclaimed_expiries`,
`oldest_expiry_at` when present, `overdue`, and the latest `compaction`. Its
conflict entries map original refs and old/active values to rescue refs. Follow
`compaction.next_page_token` using the same operation and repository; `limit`
defaults to 100, with a maximum of 1000. A cursor retains the chosen compaction
when a newer one starts. Supply `compaction_id` to inspect older rescue records.

Expiry records created after the catch-up fence stay pending for another
compaction. A branch captured at that fence and later expired is excluded from
late-write reconciliation, even if another branch has since reused its name.

## Recovery and timing

Startup revokes internal copy credentials. It aborts any pre-switch compaction,
seals and deletes its abandoned destination, releases the old write fence, and
never reuses that generation number. This avoids trusting copies whose outcome
was lost when the process stopped. A post-switch compaction resumes draining,
sealing, final reconciliation, or deletion. Ref-update and rescue intents are
durable before any backend mutation, including temporary copies. Pending work
completes before temporary refs are cleaned or the old generation is sealed.

Internal copy tokens expire after two minutes, bind one compaction and destination,
and are revoked after each copy, including failures. They cannot authenticate to
the public API or MCP. Both copy authorization and later signed hooks revalidate
the scope and expiry. Only hashes are stored.

Defaults can be changed in `ellinden.toml`:

```toml
maintenance_interval_ms = 1000

[branches]
max_ttl_seconds = 604800

[compaction]
max_delay_ms = 86400000
max_expired = 100
settle_ms = 60000
drain_ms = 3600000
```

`overdue` becomes true when the oldest expiry is at least `max_delay_ms + drain_ms`
old. This is an operational signal, not a wall-clock completion guarantee. Copy
size, backend availability, retries, scheduling, and Enroute's sweep retention
add time. During outages Ellinden retains the old generation rather than deleting
unreconciled data. Keep all backend nodes on the pinned patch; do not downgrade
through a binary that ignores durable seals.

## Evidence

[Lifecycle integration tests](../crates/ellinden-server/tests/lifecycle.rs) use the
real patched backend, including signed internal copies, all durable recovery
stages, conflicting commits and annotated tags, stale CAS, name reuse, failed
verification, and deletion racing a copy. They compare live hashes and HEAD,
check discarded objects are absent in the new generation, and observe old layer
files disappearing while live generation files remain. The physical-file test
uses a 100 ms sweep and 300 ms retention for an accelerated disposable deployment;
its timing is not the default deployment's reclamation bound.

```sh
ENROUTE_BIN="$PWD/target/enroute/target/debug/enroute" \
  cargo test --locked -p ellinden-server --test lifecycle -- --ignored
```

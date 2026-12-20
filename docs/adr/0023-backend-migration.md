# ADR-0023: Preserve Git object identity when moving a repository

- **Status:** Accepted; code-name identifiers are renamed by [ADR-0027](0027-product-name.md)
- **Date:** 2026-11-20 (revised and accepted 2026-12-11)

## Context

How can an operator move a logical repository to another storage backend and
prove that every live Git ref and every object reachable from it survived
with its original hash? [ADR-0002](0002-git-compatible-edge.md) requires a
tested exit from a backend. The [backend contract](0007-storage-backend-interface.md)
exposes raw objects, direct refs and the default branch. It does not expose
arbitrary symbolic refs beyond HEAD. An unsupported object format or ref
representation must stop migration before cutover.

Cambium currently holds one backend in its [service](../../crates/ellinden-server/src/service.rs).
There is no per-repository backend switch in the running server. Only the Git
transfer and verification below have been exercised; the control-plane steps
are not implemented.

## Options

| Option | Where it applies | Limitation |
| --- | --- | --- |
| Copy the source engine's database or bucket | Same-version backup/restore using the backend's own format. [Local restore procedure](../backup.md) | The destination engine would need to interpret another engine's internal format. |
| Use `Backend::copy_refs` | Moving between repository IDs that a single configured backend can address. [ADR-0007](0007-storage-backend-interface.md) | The interface does not address two independent backend instances. |
| Have the source engine push to the destination (Enroute's `PushToRemote`) | Two instances of an engine that can push to a remote Git listener; compaction already uses it toward the same deployment's Git listener ([ADR-0008](0008-git-traffic-authorization.md)). | It works only between engines that implement it, and the source backend would hold a write grant for another deployment. The chosen transfer keeps the grant and both connections in Cambium's migration job, whichever engines are involved. |
| Transfer named refs using Git and verify from a new destination clone | Two adapters that expose compatible, authorized Git endpoints and agree on object format and ref representation. [Git mirror clone](https://git-scm.com/docs/git-clone) | Requires authoritative ref enumeration, a stable source and a fresh destination. Git does not contain Cambium's metadata. |

## Decision

Move a repository with the Git transfer, in two phases borrowed from
generation compaction ([ADR-0009](0009-ephemeral-branch-reclamation.md)): a
bulk copy while the source stays writable, then a short gate that catches up
only what changed since. Keep the logical tenant and repository IDs.

The decision has two parts. The **invariants** are decided by this ADR. The
**intended procedure**, including the transfer script below, shows one way to
meet them; the ADR that implements migration confirms or amends it and must
keep every invariant. The two-instance evidence records what was tested.

Several invariants change rules of earlier ADRs while a move is pending:

- which expiries a compaction marks reclaimed, what triggers a compaction
  automatically and what is reported overdue
  ([ADR-0009](0009-ephemeral-branch-reclamation.md),
  [ADR-0013](0013-sealed-generation-reclamation.md));
- the kinds of internal grant ([ADR-0008](0008-git-traffic-authorization.md),
  ADR-0009) and what the generation sweeper may delete (ADR-0009);
- who uses `refs/cambium/` (ADR-0008, ADR-0009);
- the `branches.max_ttl` cap (ADR-0009), which a shifted deadline may exceed;
- what `repository_busy` means: also a repository behind a migration gate
  ([ADR-0012](0012-api-transport-and-errors.md)).

No move can be pending until migration is implemented, so these invariants
bind that work: the implementing ADR amends ADR-0008, ADR-0009, ADR-0012 and
ADR-0013 accordingly.

### Invariants

1. **Mapping.** Each side of a move is recorded as a backend instance and an
   incarnation. The destination incarnation uses an ID that was never used
   before, recorded in the metadata store before the backend creates it. It
   must list no refs before the first copy and use the source's object
   format. The source incarnation is bound when the gate is set, to the
   generation active at that moment; a bulk snapshot is only a set of ref
   names and object IDs. Public routing, internal transfer grants and
   recovery read the same mapping. Migration IDs never parse as compaction
   IDs; the migration's refs live under `refs/cambium/<migration id>/`,
   which [ADR-0008](0008-git-traffic-authorization.md) keeps from clients and
   which this ADR extends from compactions to migrations.
2. **Grants.** An internal transfer grant names one backend instance and one
   incarnation, and a hook call is accepted under it only from that instance.
   Before the gate, the job reads the source through the active mapping. At
   most one migration job holds a valid grant for a repository. The write
   grant is revoked durably no later than the transaction that releases the
   gate. From then until retirement, the only grant that may exist is
   read-only: it sees every ref, including the migration's, and `pre_receive`
   refuses every command under it. A grant is never a client credential, and
   no backend listener is published.
3. **Gate.** The migration gate is a durable per-repository record. While it
   is held, no client write, API write, branch creation, compaction or
   Cambium writer other than this migration changes the repository. The
   transaction that sets it also checks that no ref-creation receipt is
   pending and that every compaction has aborted or completed, so these
   exclude each other durably, not only in one process. A compaction has
   completed when its old generation is deleted and the expiries that
   invariant 4 lets it mark are marked. Compaction may run
   during the bulk copy. From the gate until the source is retired or the
   move is aborted, none runs.
4. **Expiry accounting.** The migration record stores the time its first bulk
   fetch began, persisted before that fetch starts. While the move is pending,
   nothing marks reclaimed an expiry recorded after that time, including a
   compaction of the source: the expired branch's objects may already be in
   the destination. These held expiries do not count toward the automatic
   compaction triggers or overdue reporting while the move is pending; before
   the gate, an operator can still start a compaction by hand.
5. **Gate length.** The bulk copy and its full verification happen before the
   gate. On the normal path the gate covers only the changes made since the
   last verified bulk snapshot, so its length depends on how much was written
   during the copy, not on the repository's size.
6. **No lost lifetime.** While the gate is held, Cambium expires none of the
   repository's branches and reports none of them as expiring or expired
   because its deadline passed during the gate; extend and promote return the
   retryable `repository_busy`. The transaction that releases the gate moves
   the deadline of every branch that was live when the gate was set later by
   the time the gate was held. A branch counts as expired for the move only
   if its deadline passed before the gate was set or it was already
   `expiring` or `expired` then. A later extend never shortens a deadline
   that the shift moved past `branches.max_ttl`.
7. **Catch-up safety.** Every mutation of the destination during the gate is
   persisted as an intent before it is made, so a crash resumes it. A
   destination ref that holds an unexpected value stops the move with both
   copies kept.
8. **Switch and seal.** The mapping switch is persisted in one transaction with
   the migration checkpoint while the gate is held. Only the source that is no
   longer active is sealed ([ADR-0013](0013-sealed-generation-reclamation.md)),
   and a lost seal response is retried before going on. No quiet interval
   replaces the seal.
9. **Nothing unverified is visible.** No client reads from or writes to the
   destination until the gate is released, and the gate is released only
   after verification.
10. **Verification before release.** The adapters' inventories of the
    destination and of the sealed source's eligible refs are equal: every
    ref, object ID and the default branch. Every object reachable from that
    eligible inventory has been compared through Git, by ID, type, length and
    bytes: before the gate against a bulk snapshot, or inside it for objects
    that the bulk snapshot did not reach. Eligible means not expired in the
    sense of invariant 6 and not superseded. Refs under `refs/cambium/` are
    not part of either inventory.
11. **Supported shapes only.** A source must attest that it holds only direct
    refs and the symbolic HEAD. An adapter that cannot attest this cannot be a
    migration source. Today's `GitRef` cannot express a symbolic ref, so the
    contract needs that addition before a migration is supported.
12. **Abort and recovery.** Before the mapping switch, an abort deletes the
    destination incarnation and confirms it is gone before releasing the
    gate; the source stays active. After the switch the source is sealed and
    is not reopened for writes. If the destination then proves broken, the
    gate stays held and the move restarts into a new never-used incarnation
    copied from the sealed source. A return move after new destination writes
    is a new migration.
13. **Retirement.** Before release, the final eligible inventory is pinned in
    the destination under `refs/cambium/<migration id>/pin/`, one pin per
    eligible ref holding its object ID. The sealed source is deleted only
    after all of these:
    - the checkpoint records that verification passed;
    - the destination backend has durably persisted every migration write,
      shown by a restart of every node that serves it after the last one or
      by an adapter capability that attests it;
    - a fresh clone of the destination under the read-only grant, sharing no
      objects with the migration's own mirrors, matches the sealed source
      through Git for every object reachable from the pins on one side and
      from the eligible refs on the other. The destination's live refs, which
      clients may have changed since release, take no part;
    - a matched backup that includes the destination exists.

    If that comparison fails, the source is kept, the operator is alerted
    and the move stays pending; the implementing ADR defines how it is
    repaired, ending with the full comparison. The backup
    taken before the move protects against losing state before the switch;
    after it, the sealed source is the rollback copy. No sweeper deletes
    either incarnation or the migration's refs while the move is pending.
    Deleting the source reclaims only the expiries recorded before the first
    bulk fetch began; later ones stay unreclaimed in the destination.

### Intended procedure

1. **Prepare.** Check object formats, supported ref shapes, authorization
   wiring and capabilities. Take a matched cold backup of Cambium's metadata,
   deployment keys and the source backend, including its object and node
   state, and verify it by restoring into an isolated deployment with the
   [restore procedure](../backup.md). Record the migration and the destination
   incarnation, create it with the source's default branch, and check that it
   lists no refs.
2. **Bulk copy.** Writes continue. Fetch the source's live refs into the job's
   private mirror and push them to the destination under the internal grant.
   The bulk snapshot is the set of refs and object IDs that the mirror
   actually holds and the destination was verified to hold, as in the next
   section. The copy may be repeated to shrink the remaining changes; a
   repeat pushes with `--force --prune` and its verified snapshot replaces
   the previous one.
3. **Gate and switch.** Set the gate, drain admitted API work and refuse new
   client pushes at policy admission. Reads continue from the source. Persist
   the destination mapping, the source's draining state and the checkpoint in
   one transaction; reads pause from here until release. Seal the source and
   read its final refs through the adapter.
4. **Catch up.** Bring the destination from the bulk snapshot to the eligible
   final inventory. Copy objects through a temporary ref under
   `refs/cambium/<migration id>/tmp/`, then move or delete the live ref with
   compare-and-swap from its bulk-snapshot value. Match each managed ref to
   its branch ID and deadline. For an expired or superseded owner, remove a
   staged tip only when it still holds the expected value, and make sure one
   unreclaimed expiry is recorded for it so that a later compaction reclaims
   its objects.
5. **Verify and release.** Compare the adapters' inventories. Compare through
   Git every object reachable from the final inventory and not from the bulk
   snapshot. Delete the temporary refs and pin the final inventory, then in
   one transaction revoke the write grant, release the gate and move the
   deadlines.
6. **Retire.** Restart the destination backend's nodes, run the comparison of
   invariant 13 from a fresh clone, and take a matched backup. One restart
   and one backup can cover several moves. Then wait `compaction.drain` for
   readers still streaming from the source, delete it, then the pins, and let
   compaction run again.

### Git transfer and independent verification

For a stable test snapshot, first compare the source adapter's unfiltered
`list_refs` (including the HEAD target) with the exact source advertisement.
Require an empty destination and set its default branch during creation. Verify
the source and destination adapter inventories again after the transfer. Use
the adapter for an unborn HEAD, which an empty advertisement may omit. Keep the
transfer identity authorized for the intended complete set. Hold the move if
visibility policy hides a source ref. The advertisement check in the script
below only reports symbolic refs that the protocol exposes, so it does not
replace the adapter's attestation in invariant 11.

With `SRC_GIT` and `DST_GIT` set to these two Git endpoints, run in a new
private working directory with no Git object alternates, shallow clones or
shared object cache. The commands use Bash and network clones and ignore the
user's Git configuration and environment, so the job adds credentials before the
subcommand of each command, as in `git -c http.extraHeader=... clone`, or
through `GIT_CONFIG_COUNT`, `GIT_CONFIG_KEY_0` and `GIT_CONFIG_VALUE_0` set
after the cleanup line, which keeps them out of the process list. After the
subcommand, or in a URL, they would be kept in the mirror's configuration. The
refspec creates exactly the named refs in the empty destination. In a bulk pass
of a migration, `refs/cambium/` is excluded on both sides. The retirement
comparison starts from the pins instead, as in invariant 13.

```bash
set -euo pipefail
for variable in $(compgen -e | grep '^GIT_' || true); do unset "$variable"; done
export LC_ALL=C GIT_NO_REPLACE_OBJECTS=1 GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null
git ls-remote --symref "$SRC_GIT" > source.advertised
awk -F '\t' '/^ref: / && $2 != "HEAD" {exit 1}' source.advertised
git clone --mirror "$SRC_GIT" source.git
git -C source.git for-each-ref --sort=refname \
  --format='%(refname) %(objectname)' > source.refs
if test -s source.refs; then
  git -C source.git push "$DST_GIT" 'refs/*:refs/*'
fi
git clone --mirror "$DST_GIT" destination.git
git -C destination.git for-each-ref --sort=refname \
  --format='%(refname) %(objectname)' > destination.refs
cmp source.refs destination.refs
for side in source destination; do
  status=0
  git -C "$side.git" fsck --full --strict --no-progress > "$side.fsck" 2>&1 || status=$?
  echo "exit $status" >> "$side.fsck"
  git -C "$side.git" rev-list --objects --all --no-object-names |
    sort -u > "$side.oids"
  git -C "$side.git" cat-file --batch < "$side.oids" > "$side.objects"
done
cmp source.fsck destination.fsck
cmp source.oids destination.oids
cmp source.objects destination.objects
```

Old but legitimate history can fail `fsck`, for example with a malformed time
zone, so its findings and exit status only have to be identical on both sides.
Each clone's `index-pack` already rehashes every object and checks connectivity.
The sorted ID lists cover commits, tags, trees and blobs. The batch stream
compares each object's ID, type, length and original bytes. Raw trees encode
path bytes and file modes, and raw commits encode ordered parents. Compare the
annotated tag's own ID as well as its peeled target. Check HEAD against the
adapter's default branch separately. Unreachable objects, reflogs and host-local
hooks are outside this live-ref transfer. For larger repositories budget space
for the comparison streams or compare them incrementally. [Object
enumeration](https://git-scm.com/docs/git-rev-list) · [Raw batch
output](https://git-scm.com/docs/git-cat-file)

### Two-instance evidence

On 2026-11-20, two pinned `0.3.0-cambium.2` test processes used different
file buckets, node directories and ports on a trusted local host. The fixture
had no live Cambium route. Both repositories were provisioned with
`refs/heads/trunk` as the default. The source was sealed twice before the
stable transfer. A deliberate copy of just trunk failed the unfiltered
adapter inventory comparison. Completing the transfer preserved all five
refs, including a branch and direct refs to a tag object, a tree and a blob.

Independent network mirrors contained the same twelve objects: four commits
including a two-parent merge, one tree, six blobs and one annotated tag.
The tree included regular, executable and symbolic-link modes, binary data,
a non-UTF-8 path and distinct NFC/NFD spellings. Each object rehashed to its
original Git SHA-1. The test also checked the HEAD target and peeled tag.
A separate empty repository retained zero refs, zero objects and the same
unborn default branch on both adapters. That trial ran the earlier script,
which used `fsck --strict` as a gate and read the user's Git configuration.
The revised script has run only on local bare repositories: it passes a
correct transfer, including a commit with a malformed time zone, and fails
when the destination holds an extra ref.
The [test server fixture](../../crates/ellinden-server/tests/common/mod.rs)
and [pinned Enroute sources](../../vendor/enroute/README.md) define the
disposable server configuration.

## Consequences

- Writes to a repository pause for the gate, and reads pause from the mapping
  switch until release. On the normal path the gate's length grows with the
  changes written during the bulk copy, not with the repository's size; a
  repository under heavy writes may need more than one bulk pass first. Recovery
  from a destination broken after the seal holds the gate for a whole new copy,
  which does grow with the repository.
- Every branch live when the gate was set gets its deadline moved later by the
  gate's duration, so a deadline can end up later than `branches.max_ttl`
  would allow by that amount. Compaction's fence
  ([ADR-0009](0009-ephemeral-branch-reclamation.md)) has a shorter window of
  the same kind and is unchanged by this ADR.
- No compaction runs from the gate until the source is retired, and objects
  of branches that expired after the first bulk fetch began stay in the
  destination until its next compaction. Reclamation is delayed by the length
  of the move. A compaction run during the bulk copy, for example to purge a
  secret pushed by mistake, does not purge the destination; the destination
  needs its own compaction after retirement. Held expiries, and the block on
  pushing their branch names, last until that compaction, or after an abort
  until the source's next one.
- Retirement needs a restart of the destination backend's nodes and a matched
  backup. With today's cold [backup procedure](../backup.md), both stop the
  deployment, so operators batch several moves into one retirement.
- This trial verifies raw Git data movement between two instances of the same
  adapter. A second backend implementation, cross-instance routing and
  grants, the durable gate and checkpoint, deadline shifting, crash recovery
  at each step, and retirement still need implementation and integration
  tests. That work confirms or amends the intended procedure in a new ADR.
- The backend contract needs a way to attest that no symbolic ref other than
  HEAD exists, and grants bound to one backend instance, before a migration
  is supported.
- A new adapter must pass [conformance](0007-storage-backend-interface.md)
  and the same migration procedure before it can be a supported destination.

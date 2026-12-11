# ADR-0023: Preserve Git object identity when moving a repository

- **Status:** Proposed
- **Date:** 2026-11-20 (revised 2026-12-11)

## Context

How can an operator move a logical repository to another storage backend and
prove that every live Git ref and every object reachable from it survived
with its original hash? [ADR-0002](0002-git-compatible-edge.md) requires a
tested exit from a backend. The [backend contract](0007-storage-backend-interface.md)
exposes raw objects, direct refs and the default branch. It does not expose
arbitrary symbolic refs beyond HEAD. An unsupported object format or ref
representation must stop migration before cutover.

Cambium currently holds one backend in its [service](../../crates/cambium-server/src/service.rs).
There is no per-repository backend switch in the running server. Only the Git
transfer and verification below have been exercised; the control-plane steps
are not implemented.

## Options

| Option | Where it applies | Limitation |
| --- | --- | --- |
| Copy the source engine's database or bucket | Same-version backup/restore using the backend's own format. [Local restore procedure](../backup.md) | The destination engine would need to interpret another engine's internal format. |
| Use `Backend::copy_refs` | Moving between repository IDs that a single configured backend can address. [ADR-0007](0007-storage-backend-interface.md) | The interface does not address two independent backend instances. |
| Have the source engine push to the destination (Enroute's `PushToRemote`) | Two instances of an engine that can push to a remote Git listener. | One backend would reach another backend's listener directly, which [ADR-0002](0002-git-compatible-edge.md) rules out, and it works only between engines that implement it. |
| Transfer named refs using Git and verify from a new destination clone | Two adapters that expose compatible, authorized Git endpoints and agree on object format and ref representation. [Git mirror clone](https://git-scm.com/docs/git-clone) | Requires authoritative ref enumeration, a stable source and a fresh destination. Git does not contain Cambium's metadata. |

## Decision

Move a repository with the Git transfer, in two phases borrowed from
generation compaction ([ADR-0009](0009-ephemeral-branch-reclamation.md)): a
bulk copy while the source stays writable, then a short gate that catches up
only what changed since. Keep the logical tenant and repository IDs.

The decision has two parts. The **invariants** are decided by this ADR. The
**intended procedure** shows one way to meet them; the ADR that implements
migration confirms or amends it, and must keep every invariant.

### Invariants

1. **Mapping.** Each side of a move is recorded as a backend instance and an
   incarnation. The destination incarnation uses an ID that was never used
   before, recorded in the metadata store before the backend creates it. It
   must list no refs before the first copy. Public routing, internal
   transfer grants and recovery read the same mapping.
2. **Grants.** An internal transfer grant names one backend instance and one
   incarnation. A hook call is accepted under it only from that instance. A
   grant is never a client credential, and no backend listener is published.
3. **Gate.** The migration gate is a durable per-repository record. While it
   is held, no client write, API write, branch creation, compaction or
   Cambium writer other than this migration changes the repository. The
   transaction that sets it also checks that no ref-creation receipt is
   pending and that no compaction or reconciliation is running, so these
   exclude each other durably, not only in one process.
4. **Gate length.** The bulk copy and its full verification happen before the
   gate. The gate covers only the changes made since the bulk snapshot, so
   its length depends on how much was written during the copy, not on the
   repository's size.
5. **No lost lifetime.** While the gate is held, Cambium does not expire the
   repository's branches, and extend and promote return the retryable
   `repository_busy`. When the gate is released, every branch whose deadline
   fell inside the gate gets its deadline moved later by the time the gate was
   held, even past `branches.max_ttl`. A branch never expires because of time
   spent in the gate.
6. **Switch and seal.** The mapping switch is persisted in one transaction with
   the migration checkpoint while the gate is held. Only the source that is no
   longer active is sealed ([ADR-0013](0013-sealed-generation-reclamation.md)),
   and a lost seal response is retried before going on. No quiet interval
   replaces the seal.
7. **Reads stay consistent.** From the mapping switch until the final
   verification passes, the gate holds reads and advertisements as well as
   writes, so a client never sees a destination that is incomplete or holds
   expired refs.
8. **Verification.** Before the gate is released, the destination must match
   the sealed source's eligible inventory twice: once through the adapters
   (every ref, object ID and the default branch) and once through Git (every
   object reachable from those refs, compared by ID, type, length and bytes).
   Eligible means live: refs of branches that expired or were superseded are
   excluded. Temporary refs under `refs/cambium/` are not part of either
   inventory.
9. **Supported shapes only.** A source must attest that it holds only direct
   refs and the symbolic HEAD, in an object format the destination supports.
   An adapter that cannot attest this cannot be a migration source. Today's
   `GitRef` cannot express a symbolic ref, so the contract needs that
   addition before a migration is supported.
10. **Abort and recovery.** Before the mapping switch, an abort deletes the
    destination incarnation and confirms it is gone before releasing the
    gate; the source stays active. After the switch the source is sealed and
    is not reopened for writes. If the destination then proves broken, the
    gate stays held and the move restarts into a new never-used incarnation
    copied from the sealed source. A return move after new destination writes
    is a new migration.
11. **Retirement.** The sealed source is kept until the final verification has
    passed, the checkpoint records it, and either a matched backup that
    includes the destination exists or the destination's inventory was
    checked again after a Cambium restart. The backup taken before the move
    protects against losing state before the switch; after the switch, the
    sealed source is the rollback copy. No sweeper deletes either incarnation
    while the move is pending.

### Intended procedure

1. **Prepare.** Check object formats, supported ref shapes, authorization
   wiring and capabilities. Take a matched cold backup of Cambium's metadata,
   deployment keys and the source backend, including its object and node
   state, and verify it by restoring into an isolated deployment with the
   [restore procedure](../backup.md). Record the migration and the destination
   incarnation, create it with the source's default branch, and check that it
   lists no refs.
2. **Bulk copy.** Writes continue. Take the source adapter's `list_refs` as the
   bulk snapshot, fetch exactly those refs into the job's private mirror, and
   push them to the destination under the internal grant. Compare the
   destination with the mirror as in the next section. The copy may be
   repeated to shrink the remaining changes.
3. **Gate and switch.** Set the gate, drain admitted API work and refuse new
   client pushes at policy admission. Persist the destination mapping, the
   source's draining state and the checkpoint in one transaction. Seal the
   source and read its final refs through the adapter.
4. **Catch up.** Bring the destination from the bulk snapshot to the eligible
   final inventory. Persist each copy or compare-and-swap intent before the
   mutation. Copy objects through a temporary ref under
   `refs/cambium/<migration id>/`, then move or delete the live ref with
   compare-and-swap from its bulk-snapshot value. Match each managed ref to
   its branch ID and deadline. For an expired or superseded owner, remove a
   staged tip only when it still holds the expected value, and record an
   unreclaimed expiry so that a later compaction reclaims its objects. On an
   unexpected destination value, stop and keep both copies.
5. **Verify and release.** Compare the adapters' inventories. Compare through
   Git every object reachable from the final inventory and not from the bulk
   snapshot; the bulk snapshot itself was compared in step 2, and only the
   migration has written to the destination since. Delete the temporary refs,
   release the gate and move the deadlines that fell inside it.
6. **Retire.** Once invariant 11 holds, wait for readers still streaming from
   the source, then delete it. Expiry and reclamation continue from the
   metadata store.

### Git transfer and independent verification

For a stable test snapshot, first compare the source adapter's unfiltered
`list_refs` (including the HEAD target) with the exact source advertisement.
Require an empty destination and set its default branch during creation. Verify
the source and destination adapter inventories again after the transfer. Use
the adapter for an unborn HEAD, which an empty advertisement may omit. Keep the
transfer identity authorized for the intended complete set. Hold the move if
visibility policy hides a source ref.

With `SRC_GIT` and `DST_GIT` set to these two Git endpoints, run in a new
private working directory with no Git object alternates, shallow clones or
shared object cache. The commands use Bash and network clones, ignore the
user's Git configuration and environment, and expect the job to supply
credentials itself. The refspec creates exactly the named refs in the empty
destination. In a migration, the source refs are the eligible inventory and
`refs/cambium/` is excluded on both sides.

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
  git -C "$side.git" fsck --full --no-progress
  git -C "$side.git" fsck --full --strict --no-progress > "$side.fsck" 2>&1 || true
  git -C "$side.git" rev-list --objects --all --no-object-names |
    sort -u > "$side.oids"
  git -C "$side.git" cat-file --batch < "$side.oids" > "$side.objects"
done
cmp source.fsck destination.fsck
cmp source.oids destination.oids
cmp source.objects destination.objects
```

Plain `fsck` must pass on both sides. Strict checks can reject old but
legitimate history, so their findings only have to be identical on both
sides. The sorted ID lists cover commits, tags, trees and blobs. The batch
stream compares each object's ID, type, length and original bytes. Raw trees
encode path bytes and file modes, and raw commits encode ordered parents.
Compare the annotated tag's own ID as well as its peeled target. Check HEAD
against the adapter's default branch separately. Unreachable objects, reflogs
and host-local hooks are outside this live-ref transfer. For larger
repositories budget space for the comparison streams or compare them
incrementally.
[Object enumeration](https://git-scm.com/docs/git-rev-list) ·
[Raw batch output](https://git-scm.com/docs/git-cat-file)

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
The [test server fixture](../../crates/cambium-server/tests/common/mod.rs)
and [pinned Enroute sources](../../vendor/enroute/README.md) define the
disposable server configuration.

## Consequences

- Writes and reads of a repository pause for the gate. Its length grows with
  the changes written during the bulk copy, not with the repository's size; a
  repository under heavy writes may need more than one bulk pass first.
- A branch's deadline can end up later than `branches.max_ttl` allows, by the
  time the gate was held. Compaction's fence ([ADR-0009](0009-ephemeral-branch-reclamation.md))
  has a shorter window of the same kind and is unchanged by this ADR.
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

# ADR-0026: Implement repository moves between backend instances

- **Status:** Accepted; amends ADR-0007, ADR-0008, ADR-0009, ADR-0011, ADR-0012, ADR-0013 and ADR-0015 as listed below; code-name identifiers are renamed by [ADR-0027](0027-product-name.md)
- **Date:** 2026-12-11 (accepted 2026-12-12)

## Context

[ADR-0023](0023-backend-migration.md) decided how a repository moves to another
backend instance and fixed thirteen invariants. It left this ADR to confirm or
amend its intended procedure and to amend the earlier ADRs whose rules change
while a move is pending. Phase 1b runs the move between two Enroute instances;
a second backend implementation is Phase 2 ([ADR-0025](0025-order-of-work.md)).

Today one Cambium process talks to one Enroute instance. Its configuration names
one gRPC endpoint, one internal Git URL, one public Git URL and the hook keys of
that instance ([deployment](../../crates/ellinden-server/src/deployment.rs)). A
repository maps to one active generation, `<tenant id>/<repository id>/g<number>`,
and nothing records which instance holds it. Internal copy tokens name only a
compaction and a destination generation. The hook adapter accepts a call signed
by any configured key ([hook adapter](../../crates/ellinden-backend-enroute/src/hooks.rs)),
and the policy does not know which instance made it
([policy](../../crates/ellinden-server/src/git_policy.rs)).

`cambium admin` works on the metadata store directly. On SQLite it runs beside
`cambium serve`; on Postgres it needs the server stopped, because the server
holds the single writer lock ([ADR-0020](0020-postgres-store.md)).

The facts below about Enroute are from the pinned upstream commit
`bc0dc6efce9cbbce9a5368e594a9b28f18a12d40`:

- Enroute stores a ref as a name and an object ID, and reports `HEAD` only as
  the repository's default branch ([`ref.proto`](../../vendor/enroute/proto/enroute/api/v1alpha1/ref.proto)).
  Its protocol v2 `ls-refs` answer names a symbolic target only for `HEAD`
  (`crates/compute/src/protocol/upload_pack.rs`), and so does its v0
  advertisement (`crates/compute/src/protocol/upload_pack_v0.rs`). No Git
  client can push a symbolic ref.
- Enroute ingests a push, asks `pre_receive`, and commits the ref updates later
  (`crates/compute/src/push.rs`). A push that `pre_receive` admitted can land
  after its grant is revoked. This is why compaction's internal copies write
  only to temporary refs and why an unconfirmed copy never becomes active
  ([compaction](../../crates/ellinden-server/src/compaction.rs)). Migration keeps
  the same rule.
- Enroute checks a ref name's syntax and the update's compare-and-swap, but
  not conflicts between names (`crates/compute/src/git/refname.rs`,
  `crates/ledger/src/state_machine.rs`). `refs/heads/a` and `refs/heads/a/b`
  can both exist, and so can names that differ only by case. A stock Git
  repository on a file system cannot store either pair under the real names.
- A push asks `authorize` for write access before Enroute sends the ref
  advertisement (`crates/compute/src/http.rs`), so `pre_receive` alone does
  not keep a client from seeing a repository's refs.

## Decision

Implement ADR-0023's invariants with the parts below. Where this ADR is silent,
ADR-0023's intended procedure applies as written.

### Backend instances

- The configuration lists named **backend instances**. Each has a stable name
  (1 to 63 lowercase ASCII letters, digits and `-`, starting with a letter or
  digit), a gRPC endpoint, an internal Git
  URL, a public Git URL, and its own hook public keys. A key ID belongs to
  exactly one instance; startup fails if two instances share a key ID.
- The existing top-level `backend_endpoint`, `backend_git_url`,
  `public_git_url` and `hook_public_keys` keep working. They describe one
  instance named `default`. A configuration that uses them and also defines an
  instance named `default` fails to load.
- `new_repositories` names the instance that new repositories are created on.
  It defaults to `default`.
- An instance stays in the configuration while any generation on it is not
  deleted. Startup fails if a generation that is not deleted names an instance
  that is missing.
- Startup checks every instance as it checks the single instance today,
  including the capabilities that compaction and ref creation need
  ([ADR-0013](0013-sealed-generation-reclamation.md),
  [ADR-0015](0015-durable-ref-creation-receipts.md)).
- An instance that cannot be reached at startup does not stop the server,
  because one failed instance would otherwise stop every repository, including
  the `restart` that moves a repository off it. Startup logs each unreachable
  instance prominently, and the server retries its checks in the background.
  Until an instance's checks pass, Cambium sends it no call other than the checks,
  mints no grant that names it, refuses every hook call signed by its keys,
  and refuses `migrate start` and `restart` that name it. The capability
  probes that ADR-0015 requires before serving therefore still happen per
  instance, before the instance is used.
- Startup recovery and the maintenance loop defer work that needs an
  unavailable instance and go on with every other repository. A repository
  answers `backend_unavailable` only when its active generation is on an
  unavailable instance, or when the deferred work is the recovery of its own
  creation or deletion. A pending move whose other side is unavailable only
  stalls.
- An instance that answers but lacks a required capability stops startup. One
  that is reached only later and lacks one stays unavailable and is reported
  in the log and by `status`; only a server restart that passes the checks
  makes it usable.

### Mapping

- Each generation records its instance. A migration step adds the column and
  sets it to `default` for every existing generation. A destination
  **incarnation** of ADR-0023 is a generation: its number comes from the
  repository's `next_generation`, so the backend repository ID is new to every
  instance, and it is recorded with its instance before `create_repository`.
- The repository's active generation, and the instance that generation names,
  is the single mapping. Public routing, hook policy, internal grants, API
  reads and writes, recovery and the sweepers all read it. Every backend call
  for a generation, including deletion, goes to that generation's instance.
- A compaction records its new generation on the instance of the generation it
  compacts, because `copy_refs` works within one instance
  ([ADR-0007](0007-storage-backend-interface.md)).
- Migration IDs use the prefix `mig_`; compaction IDs keep `cmp_`. Neither
  parses as the other.
- A generation built by a migration has the state `building` and names its
  migration, as one built by a compaction names its compaction.

### Supported shapes

- Capabilities gain `direct_refs_only`: the backend stores only refs that hold
  an object ID, and `HEAD`, which is the default branch. This amends
  ADR-0007's capabilities as ADR-0013 did.
- The Enroute adapter reports it, on the evidence in the Context section.
  `GitRef` stays a direct ref; a backend without the capability cannot be a
  migration source, and `migrate start` refuses it before anything is recorded.
- Before each bulk pass, the job checks that the source's Git advertisement
  names no symbolic ref other than `HEAD`, and stops the move if it does. Refs
  may change between two reads while writes continue, so a difference between
  the advertisement and `list_refs` before the gate only repeats the pass.
- After the seal, the source's advertisement and its adapter `list_refs` must
  be equal, as in ADR-0023's transfer section. A difference stops the move with
  both copies kept. A restart reads the same sealed source, so it does not
  clear such a difference; the operator must find and remove its cause, then
  run `resume`.

### Operator commands

The operator starts and controls a move with `cambium admin migrate`. Each
command records a request in the metadata store and exits; the running server
advances every move from its maintenance loop. With Postgres the server is
stopped for the command, as for every other `cambium admin` command today; the
move itself runs while the server is up.

| Command | Effect |
| --- | --- |
| `start --tenant-id --repository-id --to <instance> --backup <label>` | Records a move after the checks below. `--backup` names the matched backup that ADR-0023's Prepare step requires; the operator states that it was taken and restore-verified, and Cambium records the label. |
| `status [--migration-id]` | Prints each move's state, timings, bulk passes, held expiries, pending deletions and the last error. `--json` output follows [ADR-0004](0004-agent-first-interfaces.md). |
| `gate --migration-id` | Allows the gate. Without it a move repeats bulk passes, no more often than `migration.bulk_interval`, and waits, so the operator chooses when writes pause. `start --gate auto` allows it at once. |
| `resume --migration-id` | Retries a move stopped by a failed check, from its recorded state, after the operator removed the cause. |
| `abort --migration-id` | Requests an abort. Accepted only before the mapping switch. |
| `restart --migration-id [--to <instance>]` | After the seal and before release, starts a new destination incarnation from the sealed source (ADR-0023 invariant 12), on the named instance or else on the instance of the destination it replaces. The instance may be the source's: the new generation is copied from the sealed source, which is never reopened for writes. |
| `retire --migration-id --destination-restarted --backup <label>` | States that every node of the destination instance restarted after the release, and names a matched backup that includes the destination. Accepted only after release. |

`start` refuses a repository that is not `ready`, a destination equal to the
source instance, an unknown instance, a backend without `direct_refs_only`,
differing object formats, a pending move of the same repository, and a
repository with a pending ref-creation receipt. A request for a compaction by
hand is refused for a repository whose move is past Bulk and not yet Retired or
Aborted.

The admin process may read a newer configuration than the server's. The server
checks each request again against its own configuration and state.

**Requests and transitions exclude each other.** The server applies a request
with a state-conditional update in the same transaction as the transition it
causes. A request that no longer matches the state is rejected and reported by
`status`. The switch transaction fails if an abort request is recorded, and an
abort is applied only to a move whose recorded state is before Switched.

The server logs every state change, every bulk pass result and every stopped
move, so that an operator on Postgres can follow a move without stopping the
server for `status`. It warns in the log and in `status` when a released move
has waited longer than `migration.retire_warning` for `retire`, because no
compaction runs on the repository until then.

### Temporary refs and local mirrors

- Every ref the migration writes in a backend lives under
  `refs/cambium/<migration id>/`: `stage/`, `tmp/`, `pin/`. The name below each
  of these is a digest of the ref name and the object ID, as compaction's
  temporary refs are; the checkpoint records which ref name each one stands
  for.
- The job never stores a backend's ref names in a local Git repository,
  because the backend may hold names that a file system cannot (see Context).
  Its mirrors fetch each ref by an explicit refspec into a local ref named by
  the same digest, and the checkpoint maps digests to names. After a fetch the
  job checks that each local ref holds the object ID its digest names. Before
  the gate, a ref that moved between the listing and the fetch repeats the
  pass. After the seal, and at retirement, nothing can move a compared ref, so
  a mismatch is a fault that stops the move. Ref inventories
  are compared from the adapters' `list_refs` and from the remote
  advertisement as text, never from the local refs' names. The retirement
  clone works the same way.
- The job's mirrors live in one private directory per migration in the data
  directory, readable only by the server's user. They are disposable: the
  checkpoint, not a mirror, records what was verified, and a lost mirror is
  fetched again from the source. They are deleted when the move is Retired or
  Aborted, or when the repository is deleted.

### State machine

A move is one row with a state and a checkpoint, written before each backend
mutation it describes, as in [ADR-0017](0017-durable-reconciliation-progress.md).

1. **Requested.** Written by `start`.
2. **Prepared.** Record the destination generation, then create it on the
   destination instance with the source's default branch, then confirm through
   its adapter that it lists no refs. A destination that lists refs stops the
   move; it is never reused.
3. **Bulk.** Record `first_bulk_fetch_at` before the first fetch begins. Each
   pass:
   1. marks the checkpoint dirty;
   2. reads, at the start of the pass, the names whose creation by push is
      blocked under ADR-0009 (the rule under "Catch-up"), and fetches every
      other ref of the source's active generation into the source mirror,
      excluding `refs/cambium/`. The tip of an expired branch therefore never
      enters the destination before the gate;
   3. pushes each fetched ref to its `stage/` ref in the destination under the
      write grant, with `--force`, and deletes stale `stage/` refs;
   4. moves the destination's live refs to the fetched values through the
      adapter's `update_refs`, after recording each as an intent. The
      compare-and-swap expects the ref's durable baseline, as in ADR-0017: the
      last value this migration applied to it, or absent. A ref that is no
      longer in the fetched set is deleted the same way. A value that is
      neither the baseline nor the target, or a ref update the adapter
      refuses, stops the move before the gate;
   5. verifies as in ADR-0023's transfer section, records the verified
      snapshot, and clears the dirty mark.

   Compaction may switch the source's active generation between passes; each
   pass reads whichever generation is active when it starts. A bulk pass
   never records or changes an expiry. Baselines belong to one destination
   incarnation; a restart's new incarnation starts with every baseline absent.
4. **Gated.** After `gate` is allowed, the job runs one more pass and sets the
   gate right after it if the checkpoint is clean: that pass was verified and
   nothing wrote to the destination after it. In one transaction, check that
   the destination instance is available, that no ref-creation receipt is
   pending and that every compaction of the repository has completed in the
   sense of ADR-0023 invariant 3 (its old generation deleted and its expiries
   marked); record the source generation, which must be the active one, and
   the set of names blocked at the gate time; and set the gate. Otherwise the
   job waits and retries with a new pass; it never cancels a compaction. Then
   wait for admitted API writes to finish, as the compaction fence does.
5. **Switched.** In one transaction, check that the recorded source generation
   is still active and no abort is requested, make the destination generation
   active, record the source as `draining` under this migration, and save the
   checkpoint. From here reads pause.
6. **Sealed.** Seal the source, retrying a lost response, then read its final
   refs through the adapter.
7. **Caught up.** Apply the catch-up below.
8. **Verified.** Run the verification below, save the eligible inventory in
   the checkpoint, then pin it.
9. **Released.** In one transaction, revoke the write grant, mint the read-only
   grant, clear the gate and shift the deadlines.
10. **Retiring.** After `retire`, run the retirement steps below.
11. **Retired**, or **Aborted**.

**Restarting** is a state entered from Sealed, Caught up, Verified or
Restarting itself by a `restart` request, and left for Verified; see "Abort and
restart".

A restart of the server resumes the move from its recorded state. Every step
is safe to repeat: a recorded intent is finished as in ADR-0017, and a dirty
checkpoint repeats its bulk pass. The maintenance loop retries a step that
failed because an instance or the metadata store did not answer, with
backoff. A move that fails a check (a verification difference, an unexpected
ref value, an unsupported shape or a refused update) stops in its state with
the error recorded, keeps both copies, and is reported by `status` and in the
log. It stays stopped, also across a server restart, until the operator runs
`resume`, which repeats the step from its recorded state, or `abort` or
`restart` where those apply.

### Grants

This amends [ADR-0008](0008-git-traffic-authorization.md)'s "Cambium as a git
client", [ADR-0009](0009-ephemeral-branch-reclamation.md)'s "Internal copies"
and [ADR-0011](0011-tenancy-and-authentication.md)'s rule that an internal
token resolves to no principal, which now covers every kind below.

- An internal token has a kind: `copy` (a compaction's, as today),
  `migration_read` or `migration_write`. It names its owner (a compaction or a
  migration), one instance and one backend repository ID.
- Every hook call is attributed to the instance whose key verified its
  signature. `authorize`, `visible_refs`, `pre_receive` and `post_receive`
  refuse an internal token, and a client token, when the calling instance is
  not the one the grant or the mapping names.
- `migration_read` grants one generation. `visible_refs` returns every ref,
  `pre_receive` refuses every command, and `post_receive` is ignored. The job
  holds one for the source while it reads the source, and one for the
  destination from release until retirement.
- `migration_write` grants the destination generation while the move is
  between Bulk and Verified, or Restarting. `visible_refs` returns every ref.
  `pre_receive` allows a command only under `refs/cambium/<migration id>/stage/`
  and `refs/cambium/<migration id>/tmp/`, and only while the token is valid, so
  a push that lands late can change only temporary refs. Live refs and pins
  change only through the adapter, with compare-and-swap. At most one write
  grant is valid per repository; minting a new one revokes the previous one in
  the same transaction.
- A grant is bounded by the move's state and by revocation when its Git
  command ends. Its expiry is a safeguard, set well beyond the longest push the
  deployment expects, so that a large push does not fail at `pre_receive`. The
  release transaction revokes every write grant of the move.
- At the API and MCP server, internal tokens of every kind resolve to no
  principal.

### Gate

This amends ADR-0009's fence rules and expiry, [ADR-0012](0012-api-transport-and-errors.md)'s
`repository_busy` and ADR-0013's compaction start.

- The gate is a column of the repository, separate from the compaction fence.
  While it is set:
  - API and MCP writes, branch creation, extend and promote fail with
    `repository_busy`; deleting the repository does too.
  - `pre_receive` refuses client pushes with a retry message.
  - Branch expiry, compaction and the generation sweeper skip the repository.
    The store's functions that begin and finish a branch expiry, and the
    removal of an expired ref, check the gate themselves, so no caller can
    expire a branch of a gated repository.
  - The names that pushes may not create, and the refs hidden from clients,
    are the ones recorded at the gate time, not ones computed from the current
    time.
  - From the switch until release, `authorize` refuses every client request,
    read or write, at every instance: after the token, tenant and repository
    checks of ADR-0008 pass, it fails the hook as unavailable, as Cambium's
    policy does today for a backend error, and Enroute fails the request
    closed. The hook protocol has no unavailable denial; a caller that fails
    the earlier checks gets the same denial as before, so it learns nothing
    about the move. API and MCP reads fail with `repository_busy`.
- `repository_busy` means: the repository is fenced for compaction or gated for
  a move. Its HTTP status, retryability and details do not change.
- A compaction does not start while a move of the repository is past Bulk and
  not yet Retired or Aborted.
- Deleting a repository before the gate aborts its move first. After release it
  deletes every generation, including the sealed source, and marks the move
  Aborted.

### Expiry and compaction

This amends ADR-0009's Compaction and Delete steps and its compaction
triggers, and ADR-0013's step 5.

- An expiry recorded at or after the move's `first_bulk_fetch_at` is **held**
  while the move is pending. Both times come from the server's clock, which
  this rule assumes does not go back during a move; if it does, an expiry can
  escape the hold and its objects stay in the destination until a later
  compaction finds another reason to run. A compaction that finishes during
  the move marks reclaimed only expiries recorded before both its fence and
  `first_bulk_fetch_at`.
- The migration never changes an expiry's reclaimed mark. Reclaiming also
  lifts the block on a branch name ([ADR-0009](0009-ephemeral-branch-reclamation.md)),
  and a client may have pushed a new ref with that name since.
- Held expiries count neither toward `compaction.max_delay` and
  `compaction.max_expired` nor toward overdue reporting.
- Held expiries keep blocking pushes that would recreate their branch names, as
  every unreclaimed expiry does.
- Deleting the sealed source at retirement marks reclaimed, in the same step,
  the unreclaimed expiries recorded before `first_bulk_fetch_at`, and no
  others. Held expiries then become ordinary unreclaimed expiries of the
  destination, and its next compaction reclaims them. After an abort they are
  ordinary unreclaimed expiries of the source.
- The orphan sweeper also deletes refs under `refs/cambium/<migration id>/` of
  a move that is Retired or Aborted, in every generation of the repository. It
  deletes no ref under that prefix and no generation of a move that is pending.

### Branch deadlines

This amends ADR-0009's TTL cap.

- Every transaction that clears the gate, release or an abort while gated,
  adds the gate's duration, that transaction's time minus the gate time, to the
  deadline of every branch that was `active` with a deadline after the gate
  time.
- While the gate is held, the lifecycle scheduler expires nothing in the
  repository, and the API reports a branch whose deadline passed during the
  gate as `active`.
- `extend` sets the deadline to the later of the current deadline and the
  requested one, and caps only the requested one by `branches.max_ttl`.

### Catch-up

- A name is **ineligible** if it is in the set recorded at the gate time: the
  names that ADR-0009 blocks pushes from creating, computed at the gate time by
  the store's existing rule for pushes. In outline, a name is blocked if any
  branch record for it is `creating` or `expiring`, or `active` with a deadline
  at or before the gate time, or if a record has an expiry that is not
  reclaimed and no newer record is `promoted` or `active` with a deadline
  after the gate time. The store's rule, not this outline, is normative. No
  record is `creating` at the gate, because the gate transaction requires that
  no ref-creation receipt is pending. This matches "expired" in the sense of
  ADR-0023 invariant 6. A name whose every expiry is reclaimed is eligible,
  like any ref a client pushed, even if all its branch records are expired. A
  name that a newer live branch holds is eligible with its final value; the
  superseded owner's value is only the compare-and-swap's expected value.
- Every other name in the sealed source's final listing, outside
  `refs/cambium/`, is eligible. Its **target** is its final value. The target
  of every ineligible name, and of every name missing from the final listing,
  is absent.

For every name in the bulk snapshot or the final listing, where the
destination's value differs from the target:

- Record an intent with the ref name, the expected bulk value and the target.
  Push a present target to its `tmp/` ref under the write grant, move the live
  ref with the adapter's compare-and-swap from the expected value, then delete
  the temporary ref and clear the intent.
- A compare-and-swap that finds a value other than the expected one or the
  target stops the move with both copies kept. Only the adapter writes live
  refs in the destination before release, so this means a fault.
- A name that became ineligible after the last bulk pass can have its tip in
  the destination. For each such name, every branch record that is `expiring`,
  or `active` past its deadline, and has no expiry gets one, recorded during
  the gate and therefore held. The catch-up does not change the branch's state
  while the gate is held (ADR-0023 invariant 6). After release, the lifecycle
  scheduler finishes that branch's expiry and treats the existing expiry as
  recorded, so the step is idempotent.
- The destination's default branch must be the source's. Cambium always
  creates a repository with an explicit default branch, which Enroute then
  keeps; a different one stops the move.

### Verification and pins

- The adapters' inventories of the destination and of the sealed source's
  eligible refs must be equal: names, object IDs and the default branch.
- The job fetches the sealed source into its source mirror and the destination
  into a separate mirror. For objects reachable from the final inventory and
  not from the verified bulk snapshot, it compares sorted object IDs, `fsck`
  findings and `cat-file --batch` output on both sides. Objects reachable from
  the bulk snapshot were compared before the gate.
- It saves the eligible inventory in the checkpoint first, then pins each
  eligible ref under `pin/` in the destination through the adapter, holding its
  object ID, with expectation `absent`. A retry that finds the pin already
  holding that object ID counts as done. Pins are read back before release.
- The saved eligible inventory is the one retirement compares against. It is
  never computed again, because branch records change after release.

### Retirement and repair

After `retire`:

1. Check that the checkpoint records verification passed and that `retire`
   was recorded after release. In Retiring, `resume` repeats the steps from
   the first one that has not passed.
2. Wait until `compaction.drain` has passed since the switch.
3. Clone the destination into a new directory under the read-only grant, with
   no alternates or shared objects, and compare it through Git with the sealed
   source: every object reachable from the pins on one side and from the saved
   eligible inventory on the other, by ID, type, length and bytes.
4. Delete the sealed source, confirm it is gone, and mark the expiries as in
   "Expiry and compaction". Then delete the pins and the job's mirrors, revoke
   the read grant, mark the move Retired, and let compaction run.

If step 3 fails, the move stays in Retiring, the source is kept, and the
operator is alerted with the refs and objects that differ. ADR-0023 invariant 2
allows no write grant after release, so Cambium does not repair the
destination itself:

- Before it stops, the job repeats step 3 once from another new clone, which
  rules out a fault in its own working copy.
- If the difference persists, the operator repairs the destination instance
  with that engine's own tools, then runs `resume`, which repeats step 3 in
  full.
- Restoring only the destination instance from a backup is not a repair: it
  rolls back every repository on that instance and no longer matches the
  metadata ([backup and restore](../backup.md)). The only restore is a matched
  restore of the metadata and every instance, which rolls back the whole
  deployment.
- Nothing deletes the source while the comparison fails. The move stays
  pending, so no new move of the repository can start until it ends. Moving
  the data back to the source's engine after clients wrote to the destination
  is a new move after this one ends (ADR-0023 invariant 12).

### Public routing

Each instance has its own public Git URL. The API's repository responses carry
the active instance's URL. After release, `authorize` at an instance that the
mapping does not name answers `DENIAL_NOT_FOUND` for the moved repository, so
clients must read the new URL from the API and update their remote. An
operator who moves every repository off an instance can point that instance's
public hostname at the destination afterwards.

### Abort and restart

- An abort before the gate revokes the move's grants, marks the move Aborted,
  and records the destination generation as pending deletion, retried as
  below. No gate is set, so nothing waits for the deletion, and a destination
  instance that is down cannot keep the move open.
- An abort while the gate is set and before the switch deletes the
  destination generation, confirms through the adapter that it is gone, and
  revokes the move's grants before the transaction that clears the gate, shifts
  the deadlines and marks the move Aborted (ADR-0023 invariant 12).
- A restart is applied only once the seal is recorded; a request made earlier
  waits for it. It enters Restarting and records a new destination generation
  on the chosen instance. Its source is always the sealed generation recorded
  at the gate, never the active generation. It copies that source's eligible
  refs into the new generation with the gate still set:
  - on another instance, as a full bulk pass;
  - on the source's own instance, either as a full bulk pass or with that
    instance's `copy_refs` into temporary refs followed by adapter
    compare-and-swap, as compaction copies. This copy uses no local mirror.
    Verification still compares objects through Git (ADR-0023 invariant 10),
    so it does not help when a local Git step of verification fails; the
    operator must remove that cause, then run `resume`.

  It then verifies the new generation in full, saves its eligible inventory
  and pins it, in the order of the Verified state. One transaction makes it
  active, records the broken destination as pending deletion, and enters
  Verified. Release does not wait for that deletion: the broken
  incarnation is not in the mapping, so no client reaches it (ADR-0023
  invariant 9).
- A `restart` while Restarting abandons the generation being built, records
  it as pending deletion, and starts another, on the named instance or else on
  the instance of the abandoned one.
- A pending deletion is retried until the adapter confirms it, also after the
  move is Retired or Aborted. Before each attempt it checks that the generation
  is not active. Deleting the repository includes it. `status` lists it until
  then, and its instance stays in the configuration.

### Verification

Integration tests run two disposable Enroute instances with separate hook keys
and cover:

- a complete move with writes during the bulk copy, an expiry held across it,
  a deadline shifted by the gate, and retirement;
- refs whose names a file system cannot store together, `refs/heads/a` with
  `refs/heads/a/b` and names that differ only by case, created after the last
  bulk pass;
- a crash and restart at every state, including lost responses of the seal,
  the destination creation and each compare-and-swap, and a half-finished bulk
  pass;
- a push under the write grant that lands after the grant was revoked, which
  changes only temporary refs;
- a ref that moves from X to Y and back to X during the bulk copy, a branch
  that expires and whose name a new branch takes before the gate, a name whose
  expiry was reclaimed and that a client then pushed as an ordinary branch,
  which survives the move, and a live ephemeral branch pushed to during the
  bulk copy, which gets no expiry;
- a hook call under a grant from the wrong instance, a client token at the
  source after release, a client fetch or push advertisement between the
  switch and release, a live-ref command under the write grant, and a write
  grant after release: all refused;
- a manual compaction request and a branch expiry during the gate: both
  refused;
- an abort before the gate while the destination instance is down, an abort
  while gated with deadlines that pass during the gate, an abort racing the
  switch, and a refused abort after it;
- a destination incarnation restarted from the sealed source, on the same
  instance and on another, while the broken destination's instance is down,
  including a server restart in that state, and a second restart to another
  instance while the first is still copying;
- a failed retirement comparison that keeps the source, then a passing one;
- `start` refused for a backend without `direct_refs_only`;
- a gate waiting for a running compaction.

## Consequences

- A deployment can name more than one backend instance. Its configuration and
  metadata gain an instance per generation; existing deployments read as one
  instance named `default` without changes.
- A moved repository's public Git URL changes. Clients see `not_found` at the
  old URL and must read the new URL from the API.
- Hook policy now depends on which instance signed a call, so the instance
  keys must stay distinct and private, as the single key is today.
- Each bulk pass moves live refs one compare-and-swap at a time through the
  adapter instead of letting the push move them. This costs one call per
  changed ref and keeps late pushes off live refs.
- The operator, not Cambium, attests the matched backups and the destination
  restart. Cambium records the attestations and refuses retirement without
  them, but cannot check them.
- A released move that is never retired keeps compaction off the repository.
  Cambium warns but does not retire on its own.
- An abort while gated waits for the destination's deletion to be confirmed,
  so writes stay paused while the destination instance is down (ADR-0023
  invariant 12). The gate transaction checks that the instance is available,
  which keeps this window small. An abort before the gate marks the move
  Aborted before the deletion is confirmed, because no gate is held then.
- An existing single-instance deployment whose Enroute cannot be reached now
  starts and answers `backend_unavailable`, where it used to refuse to start.
  A wrong endpoint shows up in the startup log rather than as a failed start.
- An instance that is gone for good, for example destroyed hardware, can
  never confirm the deletion of its generations, so it cannot be removed from
  the configuration. Declaring such generations deleted by operator statement
  is left to a later decision.
- While the gate is held the repository cannot be deleted, so a move stopped
  after the switch also blocks deletion until it is released, by a restart or
  by completing.
- If the retirement comparison keeps failing and the destination engine has
  no tool that repairs it, the move stays in Retiring: the source is kept,
  compaction does not run on the repository, and held expiries are not
  reclaimed. A way out of that state other than deleting the repository is
  left to a later decision.
- If the sealed source's advertisement and its adapter inventory disagree, or
  a local Git step of verification keeps failing, the move stops after the
  switch until the operator removes the cause and runs `resume`. Reads and
  writes of that repository stay paused meanwhile.
- On Postgres each `cambium admin migrate` command needs a short server stop
  until host administration reaches the running server
  ([technical debt](../TECH_DEBT_REGISTER.md)).
- When this ADR is accepted, the Status lines of ADR-0007, ADR-0008, ADR-0009,
  ADR-0011, ADR-0012, ADR-0013 and ADR-0015 name it. All their other
  decisions, and ADR-0023's, remain in effect.

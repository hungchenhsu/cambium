# Enroute 0.4.2-ellinden.1

This directory distributes an Apache-2.0 patch to
[Enroute 0.4.2](https://github.com/enroute-sh/enroute/tree/b21941e7664c0c88ff97c6aeb989d13c132f32f9).
The upstream copyright and attribution are retained in `LICENSE` and `NOTICE`.
Ellinden's patch is also licensed under Apache-2.0. It has not been submitted to
upstream, and upstream does not maintain this variant.

`manifest.toml` pins the upstream commit, patched version, and patch SHA-256.
The [preparation script](../../scripts/prepare_enroute.py) verifies all three
source boundaries: upstream HEAD, the exact staged patch, and absence of
unstaged or untracked source changes. It never overwrites an existing directory.

The `proto/` wire definitions and `signature.rs` are exact copies from that
patched checkout (the signature source itself is unchanged from upstream).
They retain this directory's Apache-2.0 license and NOTICE, with per-file hashes
and original source paths in the manifest. The adapter compiles them directly;
the preparation script also verifies their bytes against the pinned checkout.

```sh
python3 scripts/prepare_enroute.py
cd target/enroute
cargo build --locked
cargo test --locked -p enroute-ledger --lib
cargo test --locked -p enroute-shared state::tests
cargo test --locked -p enroute-compute --lib meta::tests
cargo test --locked -p enroute --test seal
```

Enroute's own `rust-toolchain.toml` pins Rust 1.100.0. Run Cargo from that directory
to use the upstream pin; Ellinden's workspace uses its own toolchain. From the
Ellinden root, `python3 scripts/prepare_enroute.py --verify` checks an existing
prepared source tree. Ignored build output under `target/` is allowed.

## Dependency updates

The patch also moves crates in Enroute's `Cargo.lock` to releases that fix
published RustSec advisories, within the version ranges upstream already
allows. No upstream source changes for this. The newer `rustls` offers the
hybrid `X25519MLKEM768` key exchange first when Enroute connects to a store over
TLS, so its first message is larger than before. Two crates still have advisories
and are in the [technical debt register](../../docs/TECH_DEBT_REGISTER.md):
`protobuf` 2.28.0, which the `raft-engine` revision pinned by upstream requires,
and `heapless` 0.8.0, none of whose code is called.

## Contract

The patch implements [ADR-0013](../../docs/adr/0013-sealed-generation-reclamation.md),
as [ADR-0034](../../docs/adr/0034-enroute-0-4-2.md) carries it to Enroute 0.4.
`enroute.api.v1alpha1.RepositoryService/SealRepository` orders a seal in the
repository's replicated log and returns after it has been applied. The seal
is idempotent and irreversible for that incarnation. Reads and deletion remain
available. A missing repository returns gRPC `NOT_FOUND`.

The ledger refuses every later `Commit`, including ref-only updates, layer-only
publication, API changesets, fetches from a remote, a new default branch, and a
git push admitted before sealing. API writes
return `FAILED_PRECONDITION` with `repository sealed`; git receive-pack reports
the same refusal for its refs. No client-side fence is needed for this guarantee.
Deleting and recreating the key creates an empty, unsealed incarnation.

The persisted representation adds protobuf fields, one key kind and one flag in the
existing ledger counters. Added field numbers and enum values start at 1001,
clear of upstream's. Tests cover followers, merged changes for a follower that
fell behind, commands decided before a seal and ordered after it, state-store
encoding, log replay, installed snapshots, restart, late git pushes, reads, and
new incarnations.
The snapshot is unchanged by a refused write. Upload generation advancement
and deletion remain possible; layer replacement is a `Commit` and is refused, so
background maintenance skips a sealed repository.
An already uploaded but uncommitted layer is not published into the repository.
For each deleted sealed incarnation, the sweeper retains a small trash marker
even after the object prefix becomes empty. This lets a later sweep discover
and reclaim an upload that was issued before sealing but completed after an
empty sweep. The marker is cleanup metadata, not retained repository content.
Unsealed deletion keeps upstream's existing marker-removal behavior.

The patch also implements [ADR-0015](../../docs/adr/0015-durable-ref-creation-receipts.md).
`enroute.api.v1alpha1.RefService/CreateRefOnce` atomically creates an absent ref
and records an applied/refused receipt in the same replicated command. A retry
with the same opaque ID, ref name, and object ID returns that outcome even after
the ref moves or disappears. Reusing the ID with different parameters fails.
Receipts survive replay, snapshots, and restart, are never evicted, and disappear
only when that repository incarnation is deleted. They are backend API deduplication
metadata, not Git data or Ellinden lifecycle metadata. Sealing still permits receipt
replay but refuses new creations. Tests exercise both orderings of a concurrent
Git push that creates exactly the same object ID.

Every node must run this patch. Mixed patched/unpatched nodes and downgrades
that ignore the seal are unsupported. Restore with patched binaries, or migrate
retained refs to a fresh backend. The gRPC listener still has no authentication
of its own and must remain reachable only by Ellinden.

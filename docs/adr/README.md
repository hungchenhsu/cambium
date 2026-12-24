# Architecture Decision Records

Each ADR records one decision: its context, the decision itself, and its consequences. An accepted ADR is not rewritten. To change a decision, add a new ADR that supersedes it and update the status of the old one.

When a file moves, links to it in accepted ADRs may be updated so that they resolve; nothing else in them changes. ADRs before [0027](0027-product-name.md) use the code name `cambium`; read their names through ADR-0027's table.

| ADR | Title | Status |
| --- | --- | --- |
| [0001](0001-scope-and-phases.md) | Scope, phases, and deployment models | Accepted |
| [0002](0002-git-compatible-edge.md) | Git protocol at the edge, storage through pluggable backends | Accepted |
| [0003](0003-licensing.md) | Licensing | Superseded by 0024 |
| [0004](0004-agent-first-interfaces.md) | Agent-first interface principles | Accepted |
| [0005](0005-internationalization.md) | Internationalization | Accepted |
| [0006](0006-enroute-spike.md) | Enroute 0.3.0 spike results | Accepted |
| [0007](0007-storage-backend-interface.md) | Storage backend interface and conformance suite | Accepted |
| [0008](0008-git-traffic-authorization.md) | How git traffic is authorized | Accepted |
| [0009](0009-ephemeral-branch-reclamation.md) | Reclaiming storage from expired ephemeral branches | Accepted |
| [0010](0010-metadata-store.md) | Cambium's metadata store | Accepted |
| [0011](0011-tenancy-and-authentication.md) | Tenancy and authentication model | Accepted |
| [0012](0012-api-transport-and-errors.md) | API transport and error code registry | Accepted |
| [0013](0013-sealed-generation-reclamation.md) | Seal an old generation before final reconciliation | Accepted; amends 0006, 0007, and 0009 |
| [0014](0014-encrypted-idempotency-responses.md) | Encrypted idempotency responses | Accepted; amends 0010 and 0011 |
| [0015](0015-durable-ref-creation-receipts.md) | Durable receipts for ref creation | Accepted; amends 0006, 0007, and 0009 |
| [0016](0016-multiple-rescue-values.md) | Preserve every conflicting late value | Accepted; amends 0009 |
| [0017](0017-durable-reconciliation-progress.md) | Persist reconciliation progress before backend mutations | Accepted; amends 0009 and 0013 |
| [0018](0018-commit-provenance.md) | Provenance on commits written through the API | Accepted |
| [0019](0019-cli.md) | A thin command-line client | Accepted |
| [0020](0020-postgres-store.md) | The first Postgres metadata store keeps one writer | Accepted; amends 0010 |
| [0021](0021-cli-tls.md) | TLS for the CLI | Accepted; amends 0019 |
| [0022](0022-git-push-provenance.md) | Attest the pusher of a landed Git ref update | Accepted |
| [0023](0023-backend-migration.md) | Preserve Git object identity when moving a repository | Accepted |
| [0024](0024-apache-only-licensing.md) | One license, Apache-2.0 | Accepted; supersedes 0003 |
| [0025](0025-order-of-work.md) | Build merge policy before history | Accepted; amends 0001 |
| [0026](0026-backend-migration-implementation.md) | Implement repository moves between backend instances | Accepted; amends 0007, 0008, 0009, 0011, 0012, 0013, and 0015 |
| [0027](0027-product-name.md) | The product name is Ellinden | Accepted; renames identifiers fixed in earlier ADRs |
| [0028](0028-preview-before-moves.md) | Publish a preview before the move procedure | Accepted; amends 0025 |
| [0029](0029-defer-trademark-searches.md) | Defer the US and EU trademark searches until after the preview | Accepted; amends 0025 and 0027 |
| [0030](0030-preview-release-packaging.md) | How the preview is packaged and published | Accepted |
| [0031](0031-third-party-licenses-in-releases.md) | Third-party licenses in release artifacts | Accepted; amends 0030 |
| [0032](0032-image-packages-are-public-from-the-first-push.md) | Image packages are public from the first push | Accepted; amends 0030 and 0031 |
| [0033](0033-minimal-container-images.md) | Container images without a distribution | Accepted; amends 0030, 0031 and 0032 |
| [0034](0034-enroute-0-4-2.md) | Move to Enroute 0.4.2 | Accepted; amends 0006, 0007, 0009, 0013, and 0015 |
| [0035](0035-first-use-before-preview.md) | Make the first use easy before the preview | Accepted; amends 0011 and 0028 |
| [0036](0036-merge-without-a-checkout.md) | Merge a branch without a checkout | Accepted; extends 0007 |
| [0037](0037-recoverable-branches.md) | Keep rewritten and deleted branches recoverable | Accepted; adds policy to 0008 and uses 0009 |

New ADRs use the next number and the sections Status, Date, Context, Decision, and Consequences.

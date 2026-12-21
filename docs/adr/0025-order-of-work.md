# ADR-0025: Build merge policy before history

- **Status:** Accepted; amends the phase order and Phase 1b scope in [ADR-0001](0001-scope-and-phases.md); the order of work is amended by [ADR-0028](0028-preview-before-moves.md); the trademark checks that block a release are amended by [ADR-0029](0029-defer-trademark-searches.md)
- **Date:** 2026-12-11

## Context

[ADR-0001](0001-scope-and-phases.md) ordered the work as agent layer, then history and scale, then review and merge policy, and put published benchmarks in Phase 1b. [ADR-0024](0024-apache-only-licensing.md) has since dropped the paid hosted service, so the plan is reviewed here.

The project now has three aims, in this order of priority:

1. A community open-source project that people can install and run.
2. A demonstration of review and merge policy that treats humans and agents differently. None of the projects in [docs/comparison.md](../comparison.md) is documented there as offering this, so it is where Cambium can add the most.
3. A place for agents to work whose results are handed to an existing forge, as in the [Gitea handoff](../gitea-handoff.md). This stays a supporting use.

Measured against those aims:

- Nobody can install Cambium without building it from source. Release binaries and container images matter more than any other open Phase 1b item.
- A forge that receives the handoff already serves log, blame, and search. The derived-data index of Phase 2 duplicates that for now, while the merge policy of Phase 3 has no substitute.
- Moving a repository to another backend ([ADR-0023](0023-backend-migration.md)) is not only for a second backend. [ADR-0002](0002-git-compatible-edge.md) keeps a tested move path because Enroute 0.x releases have changed their storage format without a migration path. Once people install a release and store repositories in it, that path is their only way to a newer Enroute.
- Published benchmarks against other projects are not needed to install or evaluate Cambium. The local harness in [docs/benchmarks.md](../benchmarks.md) already answers engineering questions.

## Decision

- Phase names and numbers do not change, because accepted ADRs refer to them. Only the order of work changes: **Phase 1b, then Phase 3 (review and merge policy), then Phase 2 (history and scale).**
- Phase 1b keeps three open items: self-host packaging (release binaries and container images), the S3-compatible object storage guide for Enroute, and the tested procedure for moving repositories to another backend instance.
- The final product name, with its trademark, crates.io, and domain checks, blocks the first published release.
- Phase 1b ends when a single-tenant deployment can be installed from published release binaries or container images, operated and backed up by following the docs alone, and moved to another backend instance by the tested procedure, with tenant isolation and conformance tests passing in CI.
- The move procedure stays in Phase 1b, as ADR-0002 requires. With one backend available, Phase 1b tests it between two Enroute instances. Phase 2 repeats it between two different backends.
- Published benchmarks become optional and are no longer part of any exit criterion.
- Nothing in Phase 3 may depend on the derived-data index. If a policy feature needs history that the existing backend contract and API calls cannot provide, that need is recorded in a new ADR before it is built.

## Consequences

- The name blocks the release because a published crate name cannot be reclaimed, and an image name is hard to change once people pull it. Choosing the name now blocks the end of Phase 1b, not only a public launch.
- Until Phase 2, Cambium offers no server-side log, path history, blame, or search. Users who need them clone the repository or hand the work to a forge.
- The move procedure is the largest remaining Phase 1b item. It needs ADR-0023 to be accepted and an implementation ADR before code is written, so Phase 1b ends later than it would without it. That cost is accepted so that no published release leaves its users without a path off an Enroute storage format.
- `ROADMAP.md` lists the phases in the order of work, so Phase 3 appears before Phase 2.

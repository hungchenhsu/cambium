# ADR-0028: Publish a preview before the move procedure

- **Status:** Accepted; amends the order of work in [ADR-0025](0025-order-of-work.md); the work before the preview is extended by [ADR-0035](0035-first-use-before-preview.md)
- **Date:** 2026-12-20

## Context

[ADR-0025](0025-order-of-work.md) ordered the work as Phase 1b, then Phase 3,
then Phase 2, and kept the procedure for moving repositories to another
backend instance inside Phase 1b, so that no published release would leave its
users without a path off an Enroute storage format.

Phase 1b has two open items: that move procedure and self-host packaging. The
move procedure is the larger. [ADR-0026](0026-backend-migration-implementation.md)
specifies it. Its prerequisites, such as routing each repository to its
backend instance, are merged; the move itself is not built.

Nobody outside the project has run Ellinden. Every remaining phase, and the
move procedure itself, would be built without knowing which of them early
users need first. [docs/comparison.md](../comparison.md) is dated 2026-10-18
and is due for review.

## Decision

- After the rename ([ADR-0027](0027-product-name.md)), the next work is a
  public preview: self-host packaging, an updated comparison, and a published
  preview release of binaries and container images. No crate is published for
  the preview.
- The preview is marked pre-alpha. Its release notes state that a deployment
  made from it has no supported path to a later Enroute storage format, and may
  have to be recreated.
- Work on the move procedure pauses until the preview has had early feedback.
  [ADR-0026](0026-backend-migration-implementation.md) stays accepted and
  unchanged.
- After the feedback, a new ADR orders the remaining work: the move procedure,
  Phase 3 or Phase 2.
- Phase 1b's items and exit criteria do not change. Phase 1b stays open until
  the move procedure is done.

## Consequences

- ADR-0025's rule that no published release leaves its users without a path
  off an Enroute storage format holds for every release except the pre-alpha
  previews published under this ADR before the move procedure lands.
- Phase 1b ends later than it would have, if the feedback puts other work
  first.
- Publishing the preview is a release, a caution domain in the
  [judgment overlay](../../.claude/judgment-overlay.md): published names and
  versions cannot be reclaimed.

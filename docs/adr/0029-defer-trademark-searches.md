# ADR-0029: Defer the US and EU trademark searches until after the preview

- **Status:** Accepted; amends the trademark checks in [ADR-0027](0027-product-name.md) and the release block in [ADR-0025](0025-order-of-work.md)
- **Date:** 2026-12-21

## Context

[ADR-0024](0024-apache-only-licensing.md) requires the final product name to be
checked before public launch; it does not require a registration.
[ADR-0025](0025-order-of-work.md) makes the name, with its trademark checks,
block the first published release.
[ADR-0027](0027-product-name.md) recorded the checks made for Ellinden: domains,
package registries, GitHub, app stores, companies and software products, and
the Taiwan trademark search and company registry. It left the US and EU
trademark searches until before the preview of
[ADR-0028](0028-preview-before-moves.md) is published.

The preview exists to learn, from early users, which work they need first
(ADR-0028). Whether the name is worth registering anywhere also depends on
that feedback. The US and EU searches would also show whether an earlier mark
conflicts with the name; going without that knowledge until after the preview
is the risk accepted here.

## Decision

- The US and EU trademark registers are not searched before the preview is
  published.
- In this ADR, a preview is a release published under ADR-0028 before the
  move procedure lands, marked pre-alpha in its version and its release notes.
  For the previews, the checks recorded in ADR-0027 are the checks that
  ADR-0024 and ADR-0025 require. They are published under the name Ellinden.
- No name is taken on crates.io, npm, PyPI or another language package
  registry, and no release other than those previews is published, until
  both registers have been searched and an ADR records the result, whether
  the name is kept, and whether it is to be registered. That ADR is the one
  ADR-0028 requires after the preview's feedback, or a separate one.
- The preview's release notes state that the US and EU registers have not been
  searched, that the name may change, and that old names may not be kept as
  aliases.

## Consequences

- If a conflicting US or EU mark is found after the preview, the product may
  have to be renamed after names have been published: binary and archive
  names, container image paths and the identifiers in ADR-0027's table, the
  GitHub repository among them. No crate is published for the preview
  (ADR-0028), so no crates.io name would be lost.
- Until the name is registered, someone else can apply for it in a register
  after the preview makes it public. That risk is accepted with the deferral.
- A preview deployment may already have to be recreated (ADR-0028); a rename
  would be another reason.
- Phase 0's naming item in `ROADMAP.md` points here instead of promising the
  searches before the preview, and the technical debt register tracks the
  searches and the release-note statement until the searches are done.

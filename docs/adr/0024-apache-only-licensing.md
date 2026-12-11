# ADR-0024: One license, Apache-2.0

- **Status:** Accepted; supersedes [ADR-0003](0003-licensing.md)
- **Date:** 2026-12-11

## Context

[ADR-0003](0003-licensing.md) split the workspace in two: Apache-2.0 for clients and embeddable libraries, and AGPL-3.0-only for the server. The copyleft half existed to protect a paid hosted service that the project planned to build.

That plan is dropped. Cambium is a community open-source project with no paid offering. Without a hosted service to protect, the AGPL only costs adoption: many organizations do not run AGPL server software, and the two-license boundary needs its own CI rule and two dependency allow-lists.

ADR-0003 recorded that the server could not be relicensed without the consent of every contributor. On the date of this decision every commit in the repository was authored by the project owner (checked with `git shortlog -sne --all`), so no other contributor's consent is needed: the owner holds the copyright in all of Cambium's own code and documentation and can relicense it.

MIT was the other candidate. Apache-2.0 was chosen because half the workspace and all documentation already use it, it carries an explicit patent grant, and it matches Enroute, the first storage backend.

## Decision

- Every crate and every other file that the project authored is licensed under **Apache-2.0**. `LICENSE-AGPL` is removed.
- Third-party files are not relicensed and keep their own terms: `vendor/enroute/` stays under its upstream Apache-2.0 license and `NOTICE`, and `CODE_OF_CONDUCT.md` is adapted from the Contributor Covenant (CC BY 4.0).
- The relicensing applies from the commit that merges this ADR. Earlier revisions remain available under the terms they were published with.
- Every crate still declares `license = "Apache-2.0"` in its own `Cargo.toml`, and CI rejects any other value.
- Third-party dependencies follow one allow-list, enforced in CI for the whole workspace: Apache-2.0, MIT, BSD-2-Clause, BSD-3-Clause, ISC, Zlib, and Unicode-3.0. Copyleft dependencies, including LGPL and GPL-3.0, are no longer allowed in any crate.
- These parts of ADR-0003 continue unchanged:
  - Do not copy code from copyleft projects such as Sapling and Mononoke into any Cambium crate. Studying published designs is fine, and the designs must be credited.
  - Permissively licensed third-party code copied into the repository keeps its license header, and its attribution notices go into a `NOTICE` file.
  - Storage backends run as separate programs.
  - Contributions are accepted under the [Developer Certificate of Origin 1.1](https://developercertificate.org/), not a CLA. A contribution is licensed under Apache-2.0.

## Consequences

- Anyone may run, modify, embed, and host Cambium, including as a closed service, without publishing changes. This is accepted.
- The rule that an Apache-2.0 crate never depends on an AGPL-3.0-only crate has nothing left to check and is removed from `scripts/check_licenses.py`, together with `deny-apache.toml`.
- License labels in earlier ADRs describe the state when they were written. Where [ADR-0007](0007-storage-backend-interface.md), [ADR-0010](0010-metadata-store.md), and [ADR-0019](0019-cli.md) call a crate AGPL-3.0-only, read Apache-2.0. The client dependency policy and the `deny-apache.toml` output cited in [ADR-0021](0021-cli-tls.md) are now the single workspace allow-list in `deny.toml`.
- The statements in ADR-0003 about a paid offering, AGPL section 13, and a separate control plane for a hosted service no longer apply, including where [ADR-0011](0011-tenancy-and-authentication.md) cites them. Anyone who hosts Cambium is free to structure such code as they wish.
- With no CLA, a later move to a license that is not compatible with Apache-2.0 would again need the consent of every contributor.
- The trademark point in ADR-0003 stands: `cambium` is a code name, and the final product name is checked before public launch.

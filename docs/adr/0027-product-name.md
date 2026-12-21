# ADR-0027: The product name is Ellinden

- **Status:** Accepted; replaces the code-name identifiers fixed in earlier ADRs, as listed below; the US and EU trademark searches are deferred by [ADR-0029](0029-defer-trademark-searches.md)
- **Date:** 2026-12-20

## Context

`cambium` has been a code name since [ADR-0003](0003-licensing.md).
[ADR-0024](0024-apache-only-licensing.md) requires the final product name to be
checked before public launch, and [ADR-0025](0025-order-of-work.md) makes the
name block the first published release, because a published crate name cannot
be reclaimed and an image name is hard to change once people pull it.

No release has been published. The only deployments are local ones built from
source, so the names can change now without a compatibility path.

## Decision

The product is named **Ellinden**. In prose it is written Ellinden, in
identifiers `ellinden`, and in environment variables `ELLINDEN_`.

The name reads as "el linden", the linden tree. The cambium is the growing
layer of a tree; the linden is the tree itself, under which European villages
gathered to settle disputes and make decisions, as merge policy decides which
work is kept.

### Checks

Checked by the maintainer on 2026-12-20:

- Domains: no conflicting registration. `ellinden.dev` is held by the project.
- Packages: no `ellinden` package on crates.io, npm or PyPI.
- No GitHub account, app store listing, company or software product with the
  name was found.
- The Taiwan trademark search and company registry showed no Ellinden.

[ADR-0024](0024-apache-only-licensing.md) asks for a check before public
launch, not a registration. The US and EU trademark registers were not
searched; they are searched before the preview of
[ADR-0028](0028-preview-before-moves.md) is published.

### Renamed identifiers

| Code name | Ellinden |
| --- | --- |
| Crates `cambium-*` in `crates/cambium-*/` | `ellinden-*` in `crates/ellinden-*/` |
| Server binary `cambium` | `ellinden` |
| CLI binary `cambium-cli` | `ellinden-cli` |
| Environment variables `CAMBIUM_*` | `ELLINDEN_*` |
| Configuration files `cambium.toml` and `/etc/cambium.toml`, data directories `/var/lib/cambium` and `.cambium/`, the hook key directory `/run/cambium-hook` | `ellinden.toml`, `/etc/ellinden.toml`, `/var/lib/ellinden`, `.ellinden/`, `/run/ellinden-hook` |
| Credential file `.cambium-bootstrap.json` | `.ellinden-bootstrap.json` |
| Internal refs `refs/cambium/` and rescue refs `refs/cambium-rescue/` | `refs/ellinden/` and `refs/ellinden-rescue/` |
| Token prefix `cmb_` ([ADR-0011](0011-tenancy-and-authentication.md)) and the internal-token prefix `cmi_` | `eln_` and `eli_` |
| OpenAPI extensions `x-cambium-*`, the MCP server name, the Basic realm and log prefixes | `x-ellinden-*`, `ellinden` |
| Author email domain `cambium.invalid` for API commits | `ellinden.invalid` |
| Patched Enroute version `0.3.0-cambium.2` | `0.3.0-ellinden.2` |
| Container images, compose project and services, scripts and examples | `ellinden` in place of `cambium` |
| GitHub repository `cambium` | `ellinden` |

Every other identifier that contains the code name changes the same way, with
three exceptions:

- The associated-data label `cambium-idempotency-v1` of encrypted idempotency
  responses ([ADR-0014](0014-encrypted-idempotency-responses.md)) stays. It
  separates one use of the key from others and is never shown to anyone.
- The Postgres advisory lock key that admits one writer
  ([ADR-0020](0020-postgres-store.md)) stays. It encodes `cambium`, and a new
  key would let a server built before the rename and one built after it write
  to the same database at once.
- The benchmark seed labels in `scripts/benchmark_backends.py` stay, so that
  results remain comparable with earlier runs.

### Compatibility

There is none. Old names are not accepted as aliases. A data directory, a
compose volume or a token created before the rename is not supported after it
and must be recreated.

### Earlier ADRs

Accepted ADRs keep the code name, because they record what was decided at the
time. Read the names in them through the table above. Two edits are made to
them: the Status line of each ADR that fixes a renamed identifier points here,
and links to files that moved are updated so that they still resolve. The ADR
index records that exception for links.

## Consequences

- The rename touches every crate, so it lands as a few pull requests: the
  workspace with everything that builds or runs it, the documentation, and the
  patched Enroute version. The GitHub repository is renamed last; GitHub
  redirects the old URLs.
- Crate names on crates.io are taken when the first crates are published, not
  in advance.
- Phase 0's naming item in `ROADMAP.md` is checked off once the rename has
  landed.

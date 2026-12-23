# ADR-0031: Third-party licenses in release artifacts

- **Status:** Accepted; amends [ADR-0030](0030-preview-release-packaging.md); when the image packages become public is amended by [ADR-0032](0032-image-packages-are-public-from-the-first-push.md); the Debian packages in the images are removed by [ADR-0033](0033-minimal-container-images.md)
- **Date:** 2026-12-23

## Context

[ADR-0024](0024-apache-only-licensing.md) sets one license allow-list for
every dependency of the workspace. The preview
([ADR-0030](0030-preview-release-packaging.md)) also distributes software that
is not in the workspace:

- **The `enroute` binary.** It is a separate program with its own `Cargo.lock`,
  so ADR-0024's list has never been checked against it. On the platforms that
  ship it, all but two of its crates can be used under a license on that list.
  `varint-rs` is `0BSD` only and `xxhash-rust` is `BSL-1.0` only; both come
  through the storage library `lsm-tree`. `BSL-1.0` here is the Boost Software
  License, not the Business Source License. Both licenses are permissive.
- **Debian packages.** The container images are built on Debian 12. Its base
  system and `python3` include programs and libraries under the GPL and LGPL.
  Whoever distributes those binaries must also make their corresponding source
  available.
- **Microsoft's C runtime.** The Windows client links it statically, so that it
  runs without the Visual C++ Redistributable. It comes with the Visual Studio
  build tools and is not open source.

## Decision

- The `enroute` binary that Ellinden ships may depend on crates whose license
  is on the ADR-0024 allow-list, or is `0BSD` or `BSL-1.0`. The two additions
  apply to Enroute's dependency graph only. The workspace allow-list does not
  change, and neither list admits a copyleft license.
- CI checks Enroute's graph against this list, separately from the workspace:
  for the platforms that ship `enroute`, with the features it is built with,
  build dependencies included and dev-dependencies excluded.
- The container images may contain unmodified Debian packages under their own
  licenses, GPL and LGPL included. They are separate works. The only Debian
  libraries that an Ellinden or Enroute binary links to are those ADR-0030
  allows: glibc (LGPL), linked dynamically so that a user can replace it, and
  `libgcc_s`, whose GCC Runtime Library Exception permits this use. The
  start-up code that the linker copies from glibc and libgcc into a binary has
  exceptions that let the binary be distributed under any license.
- The Windows client may contain Microsoft's C runtime, under the terms of the
  build tools it comes with. The archive says that it does. No other part of a
  release may be under a license that is not open source.
- Each release carries, as release assets, the corresponding source of the
  Debian packages in its images whose licenses require source, at the exact
  versions in the image of each platform. Each image says where that source is,
  in a label and in a file, and so do the release notes. Before the workflow
  pushes an image, it checks that the source fits GitHub's limits for release
  assets. If it does not fit, no image is published until a new ADR decides how
  the source is provided.
- Every artifact carries the license texts and notices that the licenses of
  its third-party software require. For a binary, that covers the crates it is
  built from and the Rust standard library. In the images, Debian's own
  `copyright` files cover the Debian packages.
- When a version is abandoned, the owner deletes all of its images, tagged or
  not, because the draft release that holds their source is deleted too. This
  replaces ADR-0030's rule that an image pushed only by digest may stay.
- The owner publishes the draft release as soon as the publish run has succeeded
  and the draft has been checked. For the first release, the owner makes the
  packages public immediately before that.

## Consequences

- An Enroute update that brings in another license fails CI until an ADR
  accepts the license or the crate is replaced.
- Neither `Cargo.lock` lists the Rust standard library. Its notices come from
  the toolchain that built the binary, not from the crate graph.
- `varint-rs` publishes no license file. Its notice comes from the license text
  at the top of its `README.md`.
- The build that produces an image also records its package versions. If
  Debian's main archive no longer has a version, its source comes from Debian's
  snapshot archive.
- The workflow may attach the source of every Debian package in the images
  instead of sorting packages by license; that is more than is required.
- Once the packages are public, an image can be pulled as soon as it is pushed,
  before it is tagged, while its source becomes public only with the release.
- Releases get larger by the size of the Debian source packages.

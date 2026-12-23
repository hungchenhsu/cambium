# ADR-0033: Container images without a distribution

- **Status:** Accepted; amends [ADR-0030](0030-preview-release-packaging.md), [ADR-0031](0031-third-party-licenses-in-releases.md) and [ADR-0032](0032-image-packages-are-public-from-the-first-push.md)
- **Date:** 2026-12-23

## Context

The images were built on Debian 12 with Python. Of the roughly 70 MB that a user
downloads for both, about 54 MB was Debian and Python, there to run two start-up
scripts, the health checks and the backup script's commands. Debian's packages
include GPL and LGPL programs, so every release also had to carry their
source, about 350 MB, and CI had to scan them for vulnerabilities. Ellinden is a
thin layer, and its first release should look like one.

Neither server needs a distribution. Ellinden's server makes no TLS connection
and starts no other program. Enroute reads the system's root certificates when it
opens a TLS connection, such as to an object store.

## Decision

- Both images start from an empty base. They contain the statically linked
  programs, their configuration, the license texts and, for Enroute, a file of
  root certificates. They contain no shell, no package manager and no
  distribution package.
- The programs in the images are linked against musl 1.2.5, which is under the MIT
  license and comes with the Rust toolchain. Its copyright file, copied from that
  release as `deploy/licenses/musl-COPYRIGHT`, is in the images. The unwinder that
  the toolchain adds is LLVM's, whose license has an exception for code that a
  compiler puts into a program. The Linux archives stay as ADR-0030 describes them: built on Debian 12
  and linked to glibc, which they do not contain.
- A small program in both images, `ellinden-container`, replaces the scripts. It
  initializes the volumes, starts Enroute with the hook key, answers the health
  checks, and streams volumes for the backup script. It is not a stable
  interface: it serves the Compose file, scripts and documents of its revision.
- The root certificates are Mozilla's, taken from the `webpki-root-certs` crate
  at the version in Enroute's `Cargo.lock`. They are data under
  `CDLA-Permissive-2.0`, which allows any use and asks only that its text go with
  them. This is allowed beside ADR-0031's rule that every other part of a
  release is open source. It adds no license to either list of crate licenses,
  because neither program links the crate on Linux.
- ADR-0031's rules about Debian packages, their source and the label and file
  that name it no longer apply, because the images contain none. An image that
  contains a distribution's packages again needs a new ADR.
- The owner still publishes the draft release soon after approving the job, and
  an abandoned version's images are still deleted, so that no image stays
  public without its release.

## Consequences

- No scan of installed packages is needed. The advisory checks of both
  `Cargo.lock` files cover the crates, C code that they bundle included as far as
  RustSec reports it. Nothing checks musl itself: a fix arrives with a new Rust
  toolchain, and `deploy/licenses/musl-COPYRIGHT` is then compared again.
- The root certificates are as old as Enroute's lockfile. Its advisory check does
  not see their crate, which Enroute links only on other platforms. Someone who needs
  another set, such as a private authority, mounts it over
  `/etc/ssl/certs/ca-certificates.crt`.
- `docker compose exec` cannot open a shell in these images. To look around or
  copy files, start another image that has the tools with the same volumes.
- The images and the archives contain different builds of the same source, so CI
  tests both.

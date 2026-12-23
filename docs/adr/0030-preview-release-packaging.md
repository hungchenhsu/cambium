# ADR-0030: How the preview is packaged and published

- **Status:** Accepted; the images of abandoned versions are amended by [ADR-0031](0031-third-party-licenses-in-releases.md), which also covers third-party licenses; when the image packages become public is amended by [ADR-0032](0032-image-packages-are-public-from-the-first-push.md); the base of the container images is amended by [ADR-0033](0033-minimal-container-images.md)
- **Date:** 2026-12-21

## Context

[ADR-0028](0028-preview-before-moves.md) publishes a pre-alpha preview of
binaries and container images, and no crate.
[ADR-0029](0029-defer-trademark-searches.md) defines which releases count as
that preview. The [packaging proposal](../self-host-packaging.md) builds
candidate native archives in CI and leaves three questions to the owner: the
supported platforms, how checksums and signatures are produced, and how a
release is authorized. Container image paths are hard to change once people
pull them ([ADR-0025](0025-order-of-work.md)).

The server checks that its data directory and private files are readable only
by their owner with Unix permission bits. On Windows those checks are skipped,
so a native Windows server could leave its keys readable by other local users.
Enroute has not been run on Windows.

## Decision

### Platforms

| Target | Contents |
| --- | --- |
| `x86_64-unknown-linux-gnu` | `ellinden`, `ellinden-cli`, `enroute` |
| `aarch64-unknown-linux-gnu` | `ellinden`, `ellinden-cli`, `enroute` |
| `aarch64-apple-darwin` | `ellinden`, `ellinden-cli`, `enroute` |
| `x86_64-pc-windows-msvc` | `ellinden-cli` only, in a zip archive |
| Container images | `linux/amd64` and `linux/arm64` |

Linux archives are built on Debian 12, the base of the container images, so
that they run with glibc 2.36 or later: the publish workflow fails if any
Linux binary, Enroute's included, needs a shared library other than glibc's
and `libgcc_s`, or a glibc symbol newer than 2.36. The macOS archive is built
for the oldest macOS that Rust supports for its target, which is not
tested. A self-host from an archive still needs Git 2.50 or later. On Windows
the server runs from the container images. Before the first preview, the
release's Compose file is started by hand on Docker Desktop for Windows and
the native CLI creates and reads a repository against it; if that test has not
been run, the release notes say the Windows path is untested. A native Windows
server waits until the private-file checks are enforced with Windows access
control lists and Enroute has been tested on Windows.

### Names and versions

- Images are published as `ghcr.io/hungchenhsu/ellinden` and
  `ghcr.io/hungchenhsu/ellinden-enroute`, from the repository that builds them.
  The Enroute image is the patched Enroute that Ellinden pins, not an upstream
  release, and its description says so.
- If the repository later moves to another owner, later releases publish under
  the new owner and their release notes give the new paths. The old paths are
  not redirected; the account name is kept so that nobody else can publish
  under them. Attestations of earlier releases name the old repository;
  whether GitHub still serves them after a move is checked before one.
- A preview is versioned `0.1.0-pre-alpha.N`. The workspace version in the
  published commit, the Git tag `v0.1.0-pre-alpha.N` and the tags of both
  images, such as `ghcr.io/hungchenhsu/ellinden:0.1.0-pre-alpha.1`, all carry
  it. Both images carry the Ellinden version because the publish workflow tests
  them together with Compose before it pushes them. The Enroute image also
  records the patched Enroute version, such as `0.3.0-ellinden.2`, in its labels
  and in the release notes. No image is tagged `latest`.
- Archives are named `ellinden-<version>-<target>`, with the targets above,
  and end in `.tar.gz`, or `.zip` on Windows.
- SemVer orders `pre-alpha` after `alpha` and `beta`, so no `0.1.0-alpha.*` or
  `0.1.0-beta.*` is ever published; the first release whose version does not
  say `pre-alpha` is `0.1.0` or later.
- A published version is never rebuilt or overwritten, and a fix is published
  as the next `N`. Documentation refers to images by digest as well as by tag.

### Authorization and integrity

- A separate publish workflow builds and publishes a release. It is started by
  hand on `main` with the version as input, so the workflow definition and the
  source both come from a commit on `main`. It refuses to run unless the input
  equals the workspace version and has the form `0.1.0-pre-alpha.N`; other
  versions wait for the ADR that ADR-0029 requires. `N` has no leading zero.
  Only one publish run is in progress at a time.
- Everything, each image's multi-platform index included, is built and tested
  before approval, in jobs that hold read-only tokens. The publish job alone
  holds write permissions, and it waits for the owner's approval in a
  protected GitHub environment that accepts only `main`. After approval it
  checks again that no Git tag, release (drafts included) or image tag exists
  for the version and that the version is not listed as abandoned, pushes the
  images by digest, creates a draft release for the commit it built with every
  asset attached, and applies the image tags last.
- The owner publishes the draft release by hand, which creates the Git tag,
  only after the publish run has succeeded and the draft's assets match the
  run's attested `SHA256SUMS`.
- A version whose publication stops partway is abandoned and the next `N` is
  published. Its draft release is deleted, images pushed only by digest may be
  left untagged, and the owner deletes any image that was tagged. The
  abandoned version is recorded in a list in the repository, which the
  workflow refuses, and in the next release's notes.
- These settings live outside the repository and are checked before the first
  release: the environment's required reviewer, with self-review allowed so
  that the owner can approve a run they started, and its `main`-only rule;
  rulesets under which only the owner creates `v*` tags and, while the
  rulesets stand, no one moves or deletes them; immutable releases, so that a
  published release's assets and tag cannot change; and the protection of
  `main`. They are checked by reading them back, by a workflow run that fails
  to create a `v*` tag, and on a scratch repository with the same rulesets.
- The only reviewer is the owner, who also starts the workflow. The gate keeps
  the publish workflow from publishing from any ref but `main` or without the
  owner's approval. It does not stop a stolen owner account, and it does not
  stop another workflow: any workflow run in this repository can be given a
  token that pushes these images or changes a draft release, so anyone with
  write access could push or move an image tag, or change a draft release,
  without approval. The owner is the only account with write access, and a
  new ADR decides how publishing is protected before anyone else is given it.
  Release notes and documentation therefore tell users to pull by digest and
  to verify an image's attestation, by its multi-platform index digest,
  against the publish workflow and `refs/heads/main`.
- Release builds use no cache. Each release carries a `SHA256SUMS` file that
  lists every other release asset, and GitHub artifact attestations record the
  build provenance of every archive, of `SHA256SUMS`, and of each image by the
  digest of its multi-platform index. The project holds no long-lived signing
  key or registry token: the workflow's own short-lived token pushes the
  images.
- The first push creates each image package as private. Before the first
  release is published, the owner makes both packages public by hand, which
  cannot be undone.
- The release notes carry the statements that ADR-0028 and ADR-0029 require,
  and the release includes a Compose file that runs the published images by
  digest.
- Nothing is published until every item under "Before distribution" in the
  [packaging proposal](../self-host-packaging.md) is done, except reproducible
  binaries: previews may ship without them, and the technical debt register
  tracks them.

## Consequences

- CI builds candidate archives on Linux arm64 and Windows as well, so a
  platform does not break unnoticed between releases.
- The packaging script must change before the first preview: it requires a
  newer Python than Debian 12 ships, and it cannot yet build a CLI-only zip
  archive.
- Windows users can try the preview with the native CLI and the container
  images, but cannot run the server natively; the technical debt register
  tracks that gap. The CLI's use of the Windows certificate store is also
  untested, as the register already records for every platform.
- A move of the repository changes the image paths of later releases.
- From `N` = 2, when the packages are public, image tags are visible before the
  owner publishes the release.
- The workspace version on `main` becomes `0.1.0-pre-alpha.1` before the first
  preview, so development builds report the last published version until the
  next release changes it.
- Until builds are reproducible, a third party can check which workflow run
  built an artifact, through its attestation, but cannot rebuild the same
  digest.
- A collaborator with write access would weaken the image gate, so adding one
  needs a new ADR first.

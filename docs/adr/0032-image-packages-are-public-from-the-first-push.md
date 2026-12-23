# ADR-0032: Image packages are public from the first push

- **Status:** Accepted; amends [ADR-0030](0030-preview-release-packaging.md) and [ADR-0031](0031-third-party-licenses-in-releases.md); the images need no Debian source since [ADR-0033](0033-minimal-container-images.md)
- **Date:** 2026-12-23

## Context

ADR-0030 says that the first push creates each image package as private, and
that the owner makes both packages public by hand before the first release is
published. ADR-0031 repeats that step. The rehearsal of the publish workflow on
a public scratch repository showed otherwise: both packages could be read
without signing in, although nobody had changed a setting. A test with one more
new package gave the time: anonymous reads were denied before the push and
succeeded directly after it. GitHub's
[documentation](https://docs.github.com/en/packages/managing-github-packages-using-github-actions-workflows/publishing-and-installing-a-package-with-github-actions)
says that a package which a workflow creates with `GITHUB_TOKEN` inherits the
visibility of its repository. Another
[page](https://docs.github.com/en/packages/learn-github-packages/configuring-a-packages-access-control-and-visibility)
says that visibility is not inherited, and that a public package cannot be made
private again.

ADR-0031 already accepts that, from the second release, an image can be pulled
shortly before the release that holds its source is published.

## Decision

- The images are treated as public from the moment the workflow pushes them, for
  the first release too. The owner's approval of the publish job is therefore
  the last decision before publication, and cannot be undone.
- The owner no longer makes the packages public by hand. Before publishing the
  draft release, the owner checks that both images can be read without signing
  in, and makes a package public only if it is not.
- The owner is ready to check and publish the draft before approving the job, so
  that the source of the Debian packages follows the images within minutes.

## Consequences

- Between the push and the publication of the draft release, the images are
  public and the source of their Debian packages is not. If the version is
  abandoned in that time, its images are deleted, as ADR-0031 requires.
- Deleting an abandoned version's images does not reach copies that were already
  pulled.
- Creating the packages as private beforehand would keep ADR-0030's order for the
  first release. It would need a long-lived registry token, which ADR-0030 rules
  out, and would save only the minutes between the push and the release.

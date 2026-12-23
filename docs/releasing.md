# Releasing a preview

How the owner publishes a `0.1.0-pre-alpha.N` preview. The decisions are in
[ADR-0030](adr/0030-preview-release-packaging.md) and
[ADR-0031](adr/0031-third-party-licenses-in-releases.md).

Two workflows do the work:

- [release-build.yml](../.github/workflows/release-build.yml) builds the
  archives and images, packs the Debian source, and runs the Compose
  end-to-end check on both image platforms from the release's own Compose file.
  It has a read-only token. It also runs on pull requests that change it.
- [publish.yml](../.github/workflows/publish.yml) runs only on `main`. It calls
  the first workflow, waits for approval in the `preview-release` environment,
  and then pushes the images, attests everything, creates a draft release and
  tags the images.

## Before a release

1. Every item under "Before distribution" in
   [self-host-packaging.md](self-host-packaging.md#before-distribution) is done.
2. A pull request sets the workspace version in `Cargo.toml` and `Cargo.lock`
   and updates `release/preview-notes.md`.
3. The latest run of every workflow on `main` is green, the security advisories
   included.
4. For the first release only: the publish job has run from start to end on a
   scratch repository with the same settings, with its own repository and image
   names. A pull request cannot test that job, and a failure after the push costs
   a version.

## Publish a preview

1. Start the "Publish preview" workflow on `main` with the version as input.
2. When the build is green, read the release notes in the run's summary, then
   approve the deployment to `preview-release`. This is the last step that can
   be refused without abandoning the version.
3. Check that the draft release's assets match the `SHA256SUMS` that the run
   attested. The run has already compared them:

   ```sh
   gh release download "v$VERSION" --repo hungchenhsu/ellinden --dir release-check
   cd release-check
   sha256sum --check SHA256SUMS
   gh attestation verify SHA256SUMS --repo hungchenhsu/ellinden \
     --signer-workflow hungchenhsu/ellinden/.github/workflows/publish.yml \
     --source-ref refs/heads/main
   ```

4. For the first release only: make the packages `ellinden` and
   `ellinden-enroute` public in their settings on GitHub. This cannot be undone.
5. Publish the draft release straight away. This creates the Git tag. The images
   are public before the source of their Debian packages is, so do not wait.
6. Without being signed in, pull both images by digest and start the release's
   Compose file.

## Abandon a version

Abandon the version if the publish job stops once its push step has started, or
if step 3 above finds a difference. The run's summary says whether the push
had started. Never run the job again:

1. Delete the draft release, if there is one.
2. Delete every version of both packages that the run pushed, tagged or not, and
   its attestations on the repository's attestations page. Their entries in the
   public transparency log cannot be deleted.
3. Add the version, the date and the reason to `release/abandoned-versions.txt`
   in a pull request, and set the workspace version to the next `N`. Do not skip
   this: a job that stopped between the push and the draft leaves nothing that
   the next run would notice.

If it stopped before the push step, start a new run for the same version.

A problem found after the draft release was published is fixed in the next `N`.
The published version stays as it is.

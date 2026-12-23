**This is a pre-alpha preview.** It is here so that you can try Ellinden and tell us what you need first. Do not keep data in it that you cannot recreate.

- **No upgrade path.** A deployment made from this preview has no supported path to a later Enroute storage format, and may have to be recreated. Keep another clone of every repository you care about.
- **The name may change.** The US and EU trademark registers have not been searched for the name Ellinden. If it changes, old names may not be kept as aliases.
- **For trusted networks.** The Compose file is for one trusted machine. Serving other people needs TLS and controls that this preview does not set up.

Built from commit {{REVISION}}. The [technical debt register](https://github.com/hungchenhsu/ellinden/blob/{{REVISION}}/docs/TECH_DEBT_REGISTER.md) lists the known gaps.

## What to download

| To run | Use |
| --- | --- |
| The server, with Docker | `ellinden-{{VERSION}}-compose.yaml`, as the [quickstart](https://github.com/hungchenhsu/ellinden/blob/{{REVISION}}/docs/quickstart.md) describes |
| The server without Docker, on Linux (glibc 2.36 or later) or macOS on Apple silicon | the `.tar.gz` for your platform and Git 2.50 or later |
| The command-line client on Windows | the `.zip` |

- The server does not run natively on Windows; use the Compose file there. **The Windows path is untested:** this release's Compose file has not been started on Docker Desktop for Windows, and the client has not been used against it.
- The macOS archive has not been tested on the oldest macOS version that it targets. The macOS and Windows programs are not signed, so the system may warn you before it runs them.
- No crate is published for this preview.
- To run the server without Docker for longer than a trial, use a supervisor, such as systemd with `Restart=on-failure`: Enroute exits when its consensus engine fails, and recovers by starting again.
- `git push` cannot delete a repository's default branch.

## Container images

Pull by digest. Both images also have the tag `{{VERSION}}`, but a tag can be moved.

```text
{{ELLINDEN_IMAGE}}
{{ENROUTE_IMAGE}}
```

The second image is Enroute {{ENROUTE_VERSION}}, the patched Enroute that Ellinden pins. It is not an upstream Enroute release. There is no `latest` tag.

## Check what you downloaded

```sh
sha256sum --check --ignore-missing SHA256SUMS   # macOS: shasum -a 256
gh attestation verify SHA256SUMS --repo hungchenhsu/ellinden \
  --signer-workflow hungchenhsu/ellinden/.github/workflows/publish.yml \
  --source-ref refs/heads/main
gh attestation verify oci://{{ELLINDEN_IMAGE}} --repo hungchenhsu/ellinden \
  --signer-workflow hungchenhsu/ellinden/.github/workflows/publish.yml \
  --source-ref refs/heads/main
gh attestation verify oci://{{ENROUTE_IMAGE}} --repo hungchenhsu/ellinden \
  --signer-workflow hungchenhsu/ellinden/.github/workflows/publish.yml \
  --source-ref refs/heads/main
```

An attestation shows which workflow run built a file. The builds are not reproducible, so you cannot rebuild the same digest yourself.

## Licenses

Ellinden is licensed under Apache-2.0. Each archive has the notices of its third-party software in `ABOUT.txt` and `licenses/`, and each image has them in `/usr/share/licenses`. The images contain only the programs and their data files, without a Linux distribution or a shell.

## Versions

A published version is never replaced; a fix comes as the next number. Versions that were abandoned before publication: {{ABANDONED}}.

## Feedback

Open an issue for a bug or a request, and a discussion for anything else. Report a security problem [privately](https://github.com/hungchenhsu/ellinden/security/advisories/new), not in an issue.

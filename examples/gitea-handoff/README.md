# Hand agent work to Gitea for review

Run from the Cambium repository root on a trusted local machine with a local
Docker Engine 28+, Compose v2, Git 2.50+ and Python 3.11+. The walkthrough is
designed to end with a Gitea PR that holds two commits and their Cambium
provenance. The repositories contain synthetic text. The Gitea repository is
public on this loopback-only instance so a reviewer can open the diff without
the operator's credentials.

## Not yet verified end to end

As of 2026-12-10, this demo has not been run end to end, and no CI workflow
covers it. Only the offline unit tests in
[`scripts/tests/test_gitea_handoff.py`](../../scripts/tests/test_gitea_handoff.py)
run, with the Docker, Gitea and Cambium endpoints mocked. A first real run
needs to confirm these assumptions:

- The rootless image starts as user `1000:1000` with `read_only`, the two
  volumes and a `/tmp` tmpfs: its entrypoint writes `app.ini`, generates the
  secrets and finds a writable `GITEA_TEMP`.
- The healthcheck works: the image ships `wget`, and `/api/healthz` answers.
- The Gitea 1.23 CLI accepts the flags and prints the formats the initializer
  parses: `--config` placement, `generate-access-token --raw --scopes`, the
  `admin user list` columns and `--must-change-password=false`.
- Opening the PR immediately after the push does not race Gitea's asynchronous
  branch table update. The script does not retry.
- `write_changeset` with `expected: absent` can create `main` in the new
  repository, because `create_repository` does not create it.
- Automatic compaction alone completes reclamation within the script's
  90-second wait.
- The `demo-reviewer` account can submit a review on the public repository.
- The image tag `gitea/gitea:1.23.8-rootless` exists. It is not yet pinned
  to a digest; the repository's `Dockerfile` pins images with `@sha256:`, and
  the first real run should add the digest.

## 1. Start the local services

```sh
docker compose -f compose.yaml -f examples/gitea-handoff/compose.gitea.yaml up --build -d --wait
python3 -m venv .venv-demo
.venv-demo/bin/python -m pip install -r examples/requirements.txt
```

The first run needs the base source build and the rootless Gitea image.
The [overlay](compose.gitea.yaml) adds Gitea with SQLite on its own Docker
bridge. Only its HTTP port, `127.0.0.1:3000`, is published. Registration and
SSH are disabled. Cambium keeps the [quickstart](../../docs/quickstart.md)
addresses and accelerated expiry/compaction settings.

## 2. Initialize credentials

Reuse a valid mode-0600 `.cambium-bootstrap.json` if one exists. Otherwise
bootstrap the tenant once. The subshell refuses to overwrite an existing file.

```sh
(umask 077; set -C; docker compose exec -T cambium cambium --data-dir /var/lib/cambium/state \
  --json admin bootstrap --tenant-slug demo --human-name Operator > .cambium-bootstrap.json)
```

The human token needs more than five minutes of remaining lifetime to delegate
the agent token. For an existing tenant with an expired token, use
`admin issue-human-token` as described in [local development](../../docs/local-development.md)
and save its JSON in the private credential file.

```sh
.venv-demo/bin/python examples/gitea-handoff/handoff.py init-gitea
```

The initializer accepts a Unix-socket or IPv4 loopback Docker endpoint and
runs the Gitea admin CLI inside the local container. It creates
the dedicated local admin account `handoff-operator` with a random password
(discarded), generates a token with user and repository write scopes, and saves
the username and token in the Git-ignored, mode-0600 `.gitea-handoff.json`.
A repeat checks the saved token with `GET /api/v1/user`. Reserve this account
for the demo. If the Gitea volume has been replaced or the token revoked, move
the old credential file to private storage and run initialization again.
Issuing a new token leaves any previously issued token valid until revoked.

## 3. Run the agent and open the PR

```sh
.venv-demo/bin/python examples/gitea-handoff/handoff.py run
```

1. The Cambium operator calls `create_repository`, `create_identity` and
   `mint_token` for a new agent with `repo:write` on that repository for 300
   seconds. Every run picks a new repository name.
2. The agent seeds `main` with `write_changeset`, calls
   `create_ephemeral_branch` for `agent-work`, writes two commits and keeps
   the work ref with `promote_branch`. All four file writes in this demo,
   including the scratch experiment below, use MCP without a checkout.
3. From the work tip it forks `scratch` with a ten-second TTL, writes a file
   and verifies it with `read_file` by commit ID. It waits for `get_branch`
   to report `expired` and `get_reclamation` to report completed compaction
   with zero pending expiries. The same file read by ID must now return
   `not_found`. This checks object visibility in the active generation.
   Physical layer files are swept later by Enroute. The demo does not time
   the disk sweep. See [branch lifecycle](../../docs/branch-lifecycle.md).
4. For each proposed commit, `get_commit_provenance` supplies the PR summary.
   The handoff checks the returned commit and agent identity. Missing
   provenance stops the handoff before the push. See the
   [MCP contract](../../docs/api/operations.md) and [ADR-0018](../../docs/adr/0018-commit-provenance.md).
5. The local operator looks up `GET /api/v1/repos/{owner}/{repo}` and creates
   the empty repository with `POST /api/v1/user/repos` on a 404. Stock Git
   fetches only `main` and `agent-work` into a temporary bare repository,
   verifies the base and commit sequence, and pushes these refs in order.
   Git receives the appropriate token through an askpass helper for each
   endpoint. No remote or credential is saved in Git configuration.
6. `POST /api/v1/repos/{owner}/{repo}/pulls` opens `agent-work` against `main`.
   The script checks the returned base and head SHAs. Inspect these endpoints
   in the running Gitea instance at `http://127.0.0.1:3000/api/swagger`.

Open the printed `pr_url` and inspect **Files Changed** and **Commits**. Compare
the two SHAs with the JSON `commits` array and the PR description. The discarded
SHA appears in `reclamation.discarded_commit`. The PR stays open for review;
submitting a review requires a separate signed-in Gitea user with access.

For a first human review on an empty instance, optionally create a local
reviewer once. This saves the CLI-generated login details in a private file
under the quickstart's ignored directory. Read it in a local editor, sign in
as `demo-reviewer`, change the generated password when prompted, then open the
PR and submit a review comment. No admin credential is shared with the reviewer.

```sh
(umask 077; set -C; mkdir -p .cambium-demo && \
  docker compose -f compose.yaml -f examples/gitea-handoff/compose.gitea.yaml exec -T gitea \
  gitea --config /etc/gitea/app.ini admin user create --username demo-reviewer \
  --email reviewer@example.invalid --random-password --must-change-password=true \
  > .cambium-demo/gitea-reviewer-login.txt)
```

A rerun is designed to create a new pair of repositories and a new PR,
including after a partial run. Earlier repos, agents and PRs remain available for inspection.
Successful runs print JSON to stdout. For an error, check the named operation
or HTTP status, the two credential files' permissions and expiry, and the
health of the services with the same Compose files and `ps`.

## 4. Stop the demo

```sh
docker compose -f compose.yaml -f examples/gitea-handoff/compose.gitea.yaml down
```

This stops both services and their dependencies and keeps the volumes. Repeat
step 1 to restart. Existing quickstart volumes belong to the same Compose
project. See [deployment choices and limits](../../docs/gitea-handoff.md) before
adapting the handoff to an existing forge.

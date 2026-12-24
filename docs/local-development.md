# Run the development service locally

This setup runs the service on one trusted development host.
For the one-command container setup, use the [quickstart](quickstart.md).
It requires the [development prerequisites](development.md), including Git 2.50
or later. All listeners bind to loopback. Ephemeral branches and generation
reclamation run in the service worker; see [branch lifecycle](branch-lifecycle.md).
This is a development setup, not a production deployment.

## Build and initialize

From the repository root:

```sh
python3 scripts/prepare_enroute.py
(cd target/enroute && cargo build --locked --bin enroute)
cargo build --locked -p ellinden-server --bin ellinden
target/debug/ellinden init
```

Initialization creates `.ellinden/` with mode 0700, its files with mode 0600, and
an empty SQLite store. It refuses an existing directory. It generates a separate
response-encryption key and an Ed25519 hook signing key; neither is committed.
Keep the response key with the deployment's secret backups, separate from database
exports. The service fails if the key is missing, malformed, symlinked, or publicly
readable. It never replaces a missing key during startup.

### Postgres metadata

To keep metadata in Postgres instead ([ADR-0020](adr/0020-postgres-store.md)),
create an empty database and pass its URL in an environment variable. A
command-line argument would show the password to other local users:

```sh
ELLINDEN_POSTGRES_URL='postgres://ellinden:PASSWORD@127.0.0.1:5432/ellinden' \
  target/debug/ellinden init --metadata-store postgres
```

Initialization writes the URL to `.ellinden/postgres-url` (mode 0600), sets
`[metadata] store = "postgres"` in `ellinden.toml`, and creates the schema. It
refuses a database that already holds Ellinden metadata, because new keys could
not read what an earlier deployment encrypted. If initialization fails, it
removes the directory it created; if it failed after creating the schema, also
drop and recreate the database before retrying. Later commands refuse a
database without Ellinden metadata, so a wrong URL never starts an empty
deployment. The store requires PostgreSQL 10 or later. Ellinden refuses to
connect while `PGHOSTADDR` is set, because it would replace the URL's host.

One process at a time may write to the database. While `ellinden serve` runs,
the host `admin` commands are refused with "Another Ellinden server owns this
database"; stop the service to run them. The API's `revoke_token` and
`disable_identity` operations remain available while it serves.

Limits of this first Postgres deployment:

- The connection does not use TLS. Connect over loopback, a Unix socket, or a
  private network; a URL that requires TLS fails.
- Connect to Postgres directly. A transaction or statement pooler, such as
  PgBouncer in those modes, can hand the writer lock's session to a second
  server.
- Do not keep a second server retrying in standby. If the first server's write
  connection drops, the second can take the lock and recover operations the
  first one is still running.

## Start both processes

In one terminal, run the pinned patched Enroute build. The configuration expands
environment variables; the private signing key is not an argument or repository
file:

```sh
ELLINDEN_DATA_DIR="$PWD/.ellinden" \
ENROUTE_HOOK_SIGNING_KEY="$(cat .ellinden/hook-signing.pem)" \
  target/enroute/target/debug/enroute \
  --config "file://$PWD/examples/enroute-local.toml" serve
```

Enroute exits with status 70 when its consensus engine fails, and recovers by starting again.
For anything longer than a trial, run it under a supervisor that restarts it, such
as systemd with `Restart=on-failure`.

In another terminal:

```sh
target/debug/ellinden serve
```

The service loads `.ellinden/ellinden.toml`. It takes an exclusive process lock
before recovering interrupted repository operations or idempotency reservations.
Only one service process may open the same deployment. With SQLite, host
administration can run while it serves requests; token revocation is checked
on every new request. With Postgres, stop the service first (see above).

| Listener | Local address | Intended caller |
| --- | --- | --- |
| JSON API and MCP | `127.0.0.1:8080` | Authenticated clients |
| Signed hooks | `127.0.0.1:8081` | Enroute only |
| Backend gRPC | `127.0.0.1:8082` | Ellinden only |
| Git HTTP | `127.0.0.1:8083` | Authenticated Git clients |
| Enroute internal | `127.0.0.1:8084` | Enroute only |

Loopback restricts remote access, but does not isolate other processes on the
same host. Do not publish gRPC, internal, or hook ports. Remote deployments must
isolate them on private networking and terminate TLS for public API and Git.
Keep all four hooks enabled and `git.create_on_push = false`.

### Backend instances

The top-level `backend_endpoint`, `backend_git_url`, `public_git_url` and
`hook_public_keys` describe one Enroute instance named `default`. More
instances go under `[backends.<name>]`
([ADR-0026](adr/0026-backend-migration-implementation.md)):

```toml
new_repositories = "east"   # where new repositories are created; default: "default"

[backends.east]
endpoint = "http://east-enroute:8082"
git_url = "http://east-enroute:8083/"
public_git_url = "https://east.git.example/"
hook_public_keys = ["east-hook-public.pem"]
```

- A name has 1 to 63 lowercase ASCII letters, digits and `-`, and starts with a
  letter or digit.
- Each instance signs its hooks with its own key and sends them to the same
  `hook_endpoint`. A key ID belongs to one instance, so startup fails if two
  instances list the same key. A hook acts only on repositories on its own
  instance.
- Without the top-level fields, only the named instances exist, and
  `new_repositories` must name one of them. With named instances, set all four
  top-level fields or none. Defining `[backends.default]` as well as the
  top-level fields fails to load.
- Startup fails while an existing repository has a generation on an
  instance that the configuration omits, or when an instance answers but fails
  its checks, for example by lacking a capability Ellinden needs.
- An instance that cannot be reached, or does not answer its checks within 30
  seconds, does not stop the server. Startup logs a `WARNING` naming it, the
  server retries its checks every 5 seconds, and the warning repeats every 5
  minutes while any instance is unavailable. Until the checks pass, its
  repositories answer `backend_unavailable`, new repositories are not created
  on it, its hooks are refused, and interrupted work on it waits while every
  other repository goes on. An instance that is reached later but lacks a
  capability stays unavailable until a restart passes the checks. An
  `endpoint` that points at nothing shows up in this log rather than as a
  failed start; one that answers but is not a suitable Enroute still stops
  startup.
- Repository responses carry the `git_url` of the repository's instance.

Moving a repository between instances is not implemented yet; until it is, an
instance holds the repositories created on it.

## Create a tenant and call the API

To connect an agent, `target/debug/ellinden admin connect` is enough: it creates what
is missing and prints the client commands, as in the
[quickstart](quickstart.md#connect-your-agent). To administer a tenant through the
API, bootstrap it instead. The host-only admin command creates the tenant, its first human identity, and
an expiring `tenant:admin` token. Save its single output privately:

```sh
umask 077
target/debug/ellinden --json admin bootstrap \
  --tenant-slug demo --human-name Operator > .ellinden/bootstrap.json
export ELLINDEN_TOKEN="$(python3 -c 'import json; print(json.load(open(".ellinden/bootstrap.json"))["token"])')"
curl --fail-with-body http://127.0.0.1:8080/v1/operations/create_repository \
  -H "Authorization: Bearer $ELLINDEN_TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{"name":"example","idempotency_key":"example-create-1"}'
```

Use the returned `repository_id` with `write_changeset`, then clone
`http://127.0.0.1:8083/demo/example.git` with stock Git. Git accepts the token as
the HTTP Basic password (any username), or in an `Authorization: Bearer` header.
Do not embed credentials in the clone URL. See [operations](api/operations.md)
for request shapes and MCP configuration.

The tokens of `admin bootstrap` and `admin issue-human-token` default to one hour,
and `--ttl-seconds` can request a lifetime within the configured human limit. The
token of `admin connect` defaults to the agent limit. An existing human can obtain a
replacement through `admin issue-human-token --tenant-id ... --identity-id ...`.
`admin revoke-token --tenant-id ... --token-id ...` revokes a token and its
descendants. `admin disable-identity --tenant-id ... --identity-id ...` disables
an identity. These commands act directly on the local store and have no network
equivalent for tenant creation or human credential recovery.

## Verify the transport and MCP client

```sh
ENROUTE_BIN="$PWD/target/enroute/target/debug/enroute" \
  cargo test --locked -p ellinden-server --test transports -- --ignored
```

The test starts separate disposable servers and checks API/MCP errors and replay,
signed hooks, Basic/Bearer Git credentials, clone/fetch/push interoperability,
cross-tenant and read-only denial, reserved refs, and revocation after authorize.
It does not modify the deployment above.

To include an independent official Python MCP client:

```sh
python3 -m venv /tmp/ellinden-mcp-client
/tmp/ellinden-mcp-client/bin/python -m pip install 'mcp==2.3.0'
MCP_CLIENT_PYTHON=/tmp/ellinden-mcp-client/bin/python \
ENROUTE_BIN="$PWD/target/enroute/target/debug/enroute" \
  cargo test --locked -p ellinden-server --test transports -- --ignored --nocapture
```

The SDK check negotiates MCP, lists tool schemas, creates a repository, writes and
replays a changeset, reads it, verifies a structured error, and deletes the test
repository. Its test credentials are passed only in the subprocess environment.

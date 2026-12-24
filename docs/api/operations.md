# Operations over HTTP and MCP

The current service exposes the same strict JSON requests through
`POST /v1/operations/{name}` and MCP tools at `/mcp`. Send
`Authorization: Bearer <token>` with every request. The authenticated token selects
the tenant; no request accepts a tenant ID. Unknown request fields fail. See the
[error registry](errors.md), [OpenAPI description](openapi.json), [transport ADR](../adr/0012-api-transport-and-errors.md),
and [local setup](../local-development.md).

Every mutation accepts an optional `idempotency_key` string of 1–255 printable
ASCII characters. HTTP also accepts `Idempotency-Key`; if both are present they
must match. Reuse the same key and input after a connection failure. The scope is
the tenant and identity, and the 24-hour response cache is shared across HTTP and
MCP. Authentication and current authorization precede every replay.

## Request fields

MCP `tools/list` returns only the operations that the token's scope allows
([ADR-0035](../adr/0035-first-use-before-preview.md)).
Fields shown with `?` are optional. Types and defaults are also published in the
MCP `tools/list` input schemas. IDs are strings; repository IDs have the `rep_`
prefix. Except for `list_commits`, list limits default to 100 and cannot exceed 1000.

| Operation | Input | Scope |
| --- | --- | --- |
| `create_repository` | `name`, `default_branch?` (main) | repo:admin |
| `get_repository` | `repository_id` | repo:read |
| `list_repositories` | `limit?`, `page_token?` | repo:read |
| `delete_repository` | `repository_id` | repo:admin |
| `write_changeset` | `repository_id`, `message`, `changes`, `branch?` (main), `expected?`, `author?`, `committer?`, `provenance?` | repo:write |
| `read_file` | `repository_id`, `path` or `path_b64`, `revision?` (HEAD), `always_base64?` (false) | repo:read |
| `get_commit_provenance` | `repository_id`, `commit_id` | repo:read |
| `list_commits` | `repository_id`, `revision?` (HEAD), `path?` or `path_b64?`, `limit?` (30, range 1–100), `page_token?` | repo:read |
| `list_tree` | `repository_id`, `revision?` (HEAD), `recursive?` (true), `limit?`, `page_token?` | repo:read |
| `diff` | `repository_id`, `from`, `to`, `limit?`, `page_token?` | repo:read |
| `create_ephemeral_branch` | `repository_id`, `name`, `start_commit`, `ttl_seconds?` (3600) | repo:write |
| `get_branch` | `repository_id`, `branch_id` | repo:read |
| `list_branches` | `repository_id`, `backup_of?`, `limit?`, `page_token?` | repo:read |
| `extend_branch` | `repository_id`, `branch_id`, `ttl_seconds` | repo:write |
| `promote_branch` | `repository_id`, `branch_id` | repo:write |
| `restore_branch` | `repository_id`, `branch_id` | repo:write |
| `request_compaction` | `repository_id` | repo:admin |
| `get_reclamation` | `repository_id`, `compaction_id?`, `limit?`, `page_token?` | repo:read |
| `create_identity` | `kind` (human or agent), `name`, `owner_id?` (required for agent) | tenant:admin |
| `get_identity` | `identity_id` | tenant:admin |
| `mint_token` | `identity_id`, `scope`, `repositories?`, `ttl_seconds?` (3600) | Own identity with narrower privileges; tenant:admin may also mint for agents |
| `revoke_token` | `token_id` | tenant:admin |
| `disable_identity` | `identity_id` | tenant:admin |

An absent token repository restriction means all repositories; an empty array
means none. Token expiry cannot exceed the parent's expiry or the configured
maximum for the identity's kind. An agent cannot mint a human credential.
Choose `ttl_seconds` below the parent's remaining lifetime; for example, delegate
1800 seconds from a freshly bootstrapped one-hour token. An omitted lifetime is
3600 seconds and is rejected when the parent has less than that remaining.

`create_ephemeral_branch` refuses the repository's default branch with
`invalid_request`: Git does not delete the branch that `HEAD` names, so it could
not expire.

Backup records include `backup_of`, the original full ref name. Pass a short
or full branch name as `backup_of` to `list_branches` to see only its live
backups. Without this filter the list includes lifecycle history, even after a
backup ref was deleted. Backups cannot be extended or promoted.

`restore_branch` takes the backup's ID. It returns the original branch `name`
and restored `commit_id`. It creates a missing branch and protects a replaced
tip under the [backup rules](../branch-lifecycle.md#recover-a-rewritten-or-deleted-branch).
Only a person may rewrite the default branch. A missing or expired backup returns
`not_found`. An ephemeral branch created under the name after the backup
returns `invalid_request`. A fence, or no room for another backup, returns
`repository_busy`. If another writer moves the branch, expect `ref_conflict`
unless it already points at the requested commit. A retry can also return it when
the restore succeeded and someone then added commits.

## Write and read

`write_changeset` accepts puts, edits and deletes. A put contains `action: "put"`, a
`path`/`path_b64` pair, a `contents`/`contents_b64` pair, and optional `mode`
(`regular`, `executable`, or `symlink`). A delete contains `action: "delete"` and
a path pair. Send one member of each pair; `_b64` uses padded standard base64.
Paths are never normalized, and reads never follow a symlink.

For small changes, use `action: "edit"` with a path pair and a non-empty
`edits` array. Each edit takes an `old`/`old_b64` pair, a `new`/`new_b64` pair and
an optional boolean `replace_all` (default false). Edits run in order on the
previous result. Matching uses exact bytes, including whitespace and line endings.
In encodings such as Shift-JIS an ASCII byte can be half of another character, so
match more than one character there. `old` must be non-empty and differ from `new`.
It must match exactly once, counting overlaps. With `replace_all: true` it
must match at least once. Replacements then proceed from the left without
overlap.

```json
{"repository_id":"rep_01...","message":"Change the greeting","changes":[{"action":"edit","path":"hello.txt","edits":[{"old":"hello","new":"welcome"}]}],"idempotency_key":"greeting-1"}
```

`expected` is `{"kind":"absent"}` or
`{"kind":"at","object_id":"<40 lowercase hexadecimal characters>"}`. When
omitted, the first attempt captures the branch tip before writing and retains
that expectation across retries. A lost backend response can therefore yield
`ref_conflict` on retry even when the original commit landed; it cannot append
the same write a second time. A completed response replays the original IDs.

An edit reads the expected parent or the captured tip. It requires an existing
branch and a regular or executable file, and an executable file stays executable.
Directories, submodules and symlinks cannot be edited. Use each decoded path only once.
Each edited result and the combined file contents must fit both the 16 MiB
API limit and the backend commit limit. Excess size returns `payload_too_large`.
One request can edit 1000 files and search 256 MiB, counting a file once per edit: 16 edits of a 16 MiB
file, or thousands of an ordinary one.
An invalid edit returns `invalid_request` with the field and reason.

An explicit author or committer contains `name`, `email`, and RFC 3339 `time`.
Successful writes return commit/tree IDs and `path_collision_check_complete`.
False means warning scanning was incomplete; it does not invalidate the commit.

When available, `files` lists the first 100 changes in request order.
Each entry has `path` or `path_b64`, and except for deletes the new byte count
`size` and, if the file existed, `previous_size`. Compare them to notice a file
that was cut short. More changes set `files_truncated: true`. If the sizes cannot
be read within two seconds after the commit lands, the write still succeeds
without `files`. Older cached responses may also omit it.

## Provenance

`provenance` is an optional object with `model` and `session_id`, each 1 to 255
printable ASCII characters. Ellinden records them with the writing identity, which
comes from the token and cannot be set by the client ([ADR-0018](../adr/0018-commit-provenance.md)).
Successful writes return `provenance_recorded`: true when this request's
record was stored. False means nothing was stored for this request, and the
commit stands: either recording failed after the commit landed, or an identical
commit already had a record, which is kept.

`get_commit_provenance` returns `commit_id`, `recorded_at`, `recorded_by`
(`identity_id` and `kind`), and `claims` with whichever of `model` and
`session_id` the writer sent. Claims are unverified. It returns `not_found` for
commits pushed with git, commits whose record failed, and commits written
before provenance existed. The first record for a commit ID is kept.

Reads accept a full object ID, `HEAD`, a full ref, or a short branch name.
`read_file` returns exact contents in `contents` or `contents_b64`. Tree and diff
responses use `entries`, `truncated`, and optional `next_page_token`; cursors are
bound to the repository, query, and resolved revision. Follow a cursor with the
same query. No request returns a partial tree as though it were complete.

## Commit history

`list_commits` returns `commits` newest first, following only the first parent
as in `git log --first-parent`. The response's `revision` is the starting commit
ID, even when the input names an annotated tag. A tree or blob gives
`invalid_request` on `revision`. An unborn `HEAD` gives `not_found`.

Send at most one of `path` and `path_b64`. A file or directory matches when its
object ID or mode differs from its first parent's entry. This includes creation
and deletion. A root commit matches if it contains the path. Renames are not
followed.

Each commit has `commit_id`, all `parent_commit_ids` in order, `tree_id`,
`author`, `committer`, and `message`. Both signatures give `name`, `email`, and
RFC 3339 `time` with the original offset. A missing offset defaults to UTC.
An unreadable or unrepresentable date falls back to `1970-01-01T00:00:00Z`.
Names, emails, and messages replace invalid UTF-8 with U+FFFD. Messages are
cut at a character boundary within 4096 UTF-8 bytes. Only cut messages have
`message_truncated: true`. A commit with provenance also has `recorded_by`
(`identity_id` and `kind`). Commits pushed with Git have no such record.

A path page checks up to 128 commits plus one parent for comparison. Each
object read can cost one backend RPC, so deep paths reduce this limit to
keep commit and tree reads within 600 per page, excluding tag resolution.
Unfiltered pages stop at `limit`. A page can be short or empty and still have
`truncated: true`. Pass `next_page_token` as `page_token` with the same query
until the token is absent. The next page starts at the exact next commit even
if the branch advances.

## Ephemeral branches

Create a branch from a full commit ID. TTL values are positive and capped by
`branches.max_ttl_seconds` (seven days by default). Extension never shortens the
current deadline; promotion makes the ref permanent. Expired branches cannot be
extended or promoted. Until reclamation or explicit name reuse, reads and writes
by their names return `branch_expired`. Raw object IDs remain readable until
their data is reclaimed.

Reclamation is asynchronous. `request_compaction` returns a compaction record;
`get_reclamation` returns repository status and its latest compaction, including
paginated conflict/rescue mappings. See [branch lifecycle](../branch-lifecycle.md)
for ownership, recovery, configuration, and timing.

## MCP transport

Configure an MCP client with a Streamable HTTP URL such as
`http://127.0.0.1:8080/mcp` and the Bearer authorization header. Credentials are
provisioned by the operator; this pre-alpha service does not implement OAuth
discovery. It supports protocol versions `2025-11-25`, `2025-06-18`, and
`2025-03-26`, and advertises tools only. It has no sessions or server-initiated
events; authenticated GET/DELETE requests return 405, and accepted notifications
return 202 with no body. Each POST is authenticated independently.

Tool success and failure both contain the operation JSON as `structuredContent`
and a JSON text content block. Failures set `isError: true`. MCP framing errors
use JSON-RPC errors; the JSON-RPC envelope uses `id: null` when the request ID is
unknown. Ellinden operation payloads omit absent values.

Requests carrying an `Origin` must match an exact `allowed_origins` value in
the deployment configuration. The default permits no browser origins. This
check applies even with a valid credential. Public listeners require TLS
termination outside the trusted local development setup.

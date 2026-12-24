# Using Ellinden with an existing forge

A team that already runs a forge can keep its review process. Give each agent an
Ellinden identity and a short-lived token for its workspace repository. The agent
writes commits through MCP and tries alternatives on branches with a TTL. When
a change is ready, the handoff copies the proposed commits to the forge with
stock Git and opens a pull request. A human can inspect the diff and the
Ellinden writer recorded for each commit in the PR description.

The [local Gitea walkthrough](../examples/gitea-handoff/README.md) starts
both servers and ends with a browser URL. It seeds a new pair of
repositories so the base and topic share history. On an existing project, the review branch
would need to start from the intended forge base commit. The example does not
import an existing project or synchronize later changes.

## Choosing where agents work

| Arrangement | When it fits | What the team operates |
| --- | --- | --- |
| Ellinden workspace, forge review | Agents regularly abandon experiments, or several agents need individually scoped credentials and an API record of who wrote each change. | Ellinden handles agent writes, branch expiry and reclamation. The forge hosts retained Git history, the review UI and any CI the team has configured. The handoff needs credentials for both systems. |
| Forge alone | A few agents making occasional, long-lived review branches may need only the existing commit API, credentials and ordinary branch cleanup. | One repository service and the same review and CI workflow people already use. The team manages scratch branch retention and any additional attribution it needs. |
| Ellinden alone | Agents need a Git workspace with an API, and the workflow can finish at a commit or a fetch. | Ellinden supplies Git, HTTP/MCP and the branch lifecycle. It has no web review UI, pull request review workflow or built-in CI. |

Gitea, Forgejo and GitLab already support multi-file commit APIs. Gitea and
GitLab also document MCP servers, and GitLab has service accounts. The
[comparison](comparison.md) describes which capabilities their documentation
covers, including branch cleanup. The runnable adapter here targets Gitea.
Forgejo and GitLab would need their API, authentication and review semantics
verified separately.

## What crosses the boundary

The demo seeds `main` and makes two proposed commits on `agent-work`. Ellinden's
`promote_branch` removes the work branch's expiry **inside Ellinden**. A separate
experiment expires. A temporary bare Git repository fetches only the base and
work refs and pushes them to Gitea. The same commit IDs appear on both sides.
The agent's Ellinden token authorizes the fetch. A separate local operator
credential authorizes the push and opens the PR.

Provenance lives in Ellinden's metadata store. The script reads
`get_commit_provenance` for each commit in the diff and copies its writer ID,
kind, recording time and writer-claimed session into the PR description. A
reviewer can look up those IDs again in Ellinden. The description is editable,
and a session claim is unverified. A Git push into Ellinden has no such API
record. [Operation contract](api/operations.md#provenance) ·
[ADR-0018](adr/0018-commit-provenance.md)

## Current limits

Ellinden is pre-alpha. This handoff is an example script; there is no product
operation that publishes a PR, listens for its merge or sends the result back.
The demo was run end to end by hand on 2026-12-11, before the move to Enroute 0.4.2. No CI workflow covers it;
CI runs only its offline unit tests. The walkthrough records
[what those runs confirmed](../examples/gitea-handoff/README.md#verification).
Credential provisioning is manual. The demo uses plain HTTP on
loopback on a trusted machine, and its script hard-codes HTTP loopback
addresses. The script talks to Ellinden over MCP and Git rather than through
the CLI, so the CLI's HTTPS support ([ADR-0021](adr/0021-cli-tls.md)) does not
apply to it.
See the [quickstart](quickstart.md) for the deployment boundary.

## Open design questions

These ideas are undecided and carry no roadmap commitment.

- Could a built-in handoff take a forge destination and an expected base SHA,
  and safely resume after a successful push or a lost PR response?
- Would a webhook be enough to report review and merge outcomes, and how
  would the receiver authenticate it and deduplicate deliveries?
- Is bidirectional sync needed at all? Diverging histories, force pushes,
  deleted refs and review comments attached to old commits need an explicit
  owner and a conflict policy.

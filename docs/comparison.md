# Comparison

As of 2026-12-21, based on each project's public documentation. Corrections are welcome: open an issue with a link to the source.

This page explains the gap Ellinden targets. It is not a ranking. Several of these projects are good choices for what they were built to do, and Enroute is Ellinden's first storage backend.

## Open-source servers

| Project | License | Stock git clone and push | Write without a checkout | Storage | Gaps for agent fleets, per its docs |
| --- | --- | --- | --- | --- | --- |
| [Enroute](https://github.com/enroute-sh/enroute) | Apache-2.0 | Yes, smart HTTP | Yes, the `CreateCommit` gRPC call | Object storage plus a replicated log per repository | The gRPC API does not authenticate callers (git access goes through hooks); unreachable branch objects are not garbage-collected; no compatibility between 0.x releases ([limitations](https://enroute.sh/docs/reference/limitations)) |
| [walgit](https://github.com/tobi/walgit) | MIT | Yes, smart HTTP | No: its JSON API manages repositories and settings, but content writes go through `git push` ([API.md](https://github.com/tobi/walgit/blob/main/web/API.md)) | Object storage bucket | No commit or content-write API |
| Gitea, Forgejo | Open source (licenses vary) | Yes | Yes, a multi-file commit endpoint ([Gitea](https://docs.gitea.com/api/1.23/operations/repo-change-files/)) | A git repository per project on server disks | Gitea has an official MCP server ([gitea-mcp](https://gitea.com/gitea/gitea-mcp)); no documented ephemeral branches with automatic cleanup |
| GitLab | Open source core | Yes | Yes, a multi-file commit endpoint ([docs](https://docs.gitlab.com/api/commits/)) | A git repository per project on server disks (Gitaly) | Has service accounts for non-human identities ([docs](https://docs.gitlab.com/user/profile/service_accounts/)) and an MCP server ([docs](https://docs.gitlab.com/user/model_context_protocol/mcp_server/)); no documented ephemeral branches with automatic cleanup |
| [Mononoke](https://github.com/facebook/sapling/blob/main/eden/mononoke/README.md) | GPL-2.0 (Sapling repository) | A git server over HTTP, besides Sapling clients ([architecture](https://github.com/facebook/sapling/blob/main/eden/mononoke/docs/1.3-architecture-overview.md)) | Not checked | MySQL, SQLite, file, or S3 backends | Has a derived-data service. Its README says it is still in development and omits some functions, such as Thrift-based APIs |
| [gitai](https://github.com/feder-cr/git-ai) | MIT (started as a fork of GitLab's Gitaly) | Through Gitaly's SSH and smart HTTP RPCs, behind a front end the repository does not include | Yes, the server's write RPCs: commit, merge and land ([limitations](https://github.com/feder-cr/git-ai/blob/main/doc/graft/LIMITATIONS.md)) | In its authoritative storage mode, SQLite or PostgreSQL plus object storage (file, S3, GCS or Azure) | An open-source take on Anthropic's published Scion design: server-side history, compare-and-swap landing, review, and per-agent tokens with branch policies. Its status notes that only file buckets and nodes on one machine are tested ([status](https://github.com/feder-cr/git-ai#status)); no documented multi-tenancy or ephemeral branches with automatic cleanup |
| [agent-git-service](https://github.com/ngaut/agent-git-service) | Apache-2.0 | Yes, smart HTTP | Yes, GitHub-style contents and Git Database APIs ([compatibility matrix](https://github.com/ngaut/agent-git-service/blob/main/docs/github-api-compatibility-matrix.md)) | Bare Git repositories plus TiDB or MySQL-compatible metadata | A self-hosted GitHub-compatible API with durable agent accounts, scoped tokens and human binding; no documented ephemeral branches with automatic cleanup |
| [BitterGit](https://github.com/sheetgenius/bittergit) | Apache-2.0 | Yes, smart HTTP | Not checked: its API covers repositories, checkpoints, restore and imports ([API](https://github.com/sheetgenius/bittergit/blob/main/docs/api.md)) | Bare Git repositories plus SQLite metadata | Its README calls it alpha software, not a hardened multi-tenant forge |
| [Oak](https://oak.space/docs/git) | Apache-2.0 (CLI and core library; its README lists the server as AGPL-3.0-only) | Not documented: `oak clone` imports a Git repository's history, and a GitHub sync and `oak export` write back to Git | Through Oak's own client | Oak's own format | Git is an import, sync and export path, not the protocol its clients use |

## Other agent-focused open-source projects

- agentgit.co ([source](https://github.com/Zabaca/zbc/tree/main/packages/agentgit), MIT) is an early git host for agents, built on the walgit app in the same repository, a separate project from the walgit above.

## Closed or not yet available

- **Hosted, closed:** Cloudflare Artifacts, generally available since 2026-12-10 ([changelog](https://developers.cloudflare.com/artifacts/platform/changelog/)), and Pierre's code.storage offer git-compatible storage with an API. code.storage offers ephemeral branches, which stay until they are deleted or promoted ([docs](https://code.storage/docs/repos/ephemeral-branches)), and can also run as a managed service in a customer's own cloud ([site](https://code.storage/)). Origin, the git forge of Grok Build (formerly Cursor), is a hosted forge for agents in early beta ([page](https://cursor.com/origin)). None is open source.
- **Announced:** Entire runs a hosted forge and has said it will open-source its git backend ([announcement](https://entire.io/news/entire-launches-distributed-git-network-for-the-agent-era)); no backend source was published in its [GitHub organization](https://github.com/entireio) as of this date. East River Source Control (ERSC) is trialing its product with early partners and takes applications for early access ([update](https://ersc.io/blog/ersc-availability)).
- **Internal:** Anthropic's Scion is not offered outside Anthropic ([post](https://www.anthropic.com/engineering/redesigning-source-control)). OpenAI's Pando runs OpenAI's monorepo; OpenAI says it is exploring ways to share the technology behind it ([post](https://openai.com/index/scaling-git-at-openai/)).

## What Ellinden adds

Each project above covers some of these pieces. Ellinden's aim is to combine them into one lifecycle for agent fleets, over storage engines that can be swapped.

| Capability | Where it lives |
| --- | --- |
| Authentication, tenant isolation, scoped short-lived tokens | Ellinden, Phase 1a |
| Human and agent identity fields | Ellinden, Phase 1a (enforced in Phase 3) |
| Provenance | Ellinden, Phase 1b |
| Partial file edits, merges with conflicts as data, and commit lists, without a checkout | Ellinden, Phase 1b |
| Protected default branch, and backups of rewritten or deleted branches | Ellinden, Phase 1b |
| Ephemeral branches with a TTL, cleanup, and storage reclamation | Ellinden, Phase 1a |
| Agent API and MCP server, idempotent writes, structured errors | Ellinden, Phase 1a |
| Indexed log, path history, blame, and search | Ellinden's derived-data index, Phase 2 |
| Review and merge policy | Ellinden, Phase 3 |
| Git protocol, object storage, durability | The storage backend (Enroute first) |

# ADR-0035: Make the first use easy before the preview

- **Status:** Accepted; amends the order of work in [ADR-0028](0028-preview-before-moves.md) and host administration in [ADR-0011](0011-tenancy-and-authentication.md)
- **Date:** 2026-12-24

## Context

ADR-0028 publishes a preview to learn what early users need. A preview that is
hard to start would only teach us that it is hard to start. On 2026-12-24 we read
what people report about agents working with git, and how similar tools are first
used. The reports that bear on Ellinden:

| Reported problem | Example |
| --- | --- |
| Connecting an MCP client is trial and error, and every client spells it differently | [github-mcp-server #549](https://github.com/github/github-mcp-server/issues/549), [#1396](https://github.com/github/github-mcp-server/issues/1396) |
| Tool lists and responses fill the model's context | [github-mcp-server #142](https://github.com/github/github-mcp-server/issues/142) |
| A tool that must resend a whole file can commit a truncated one | [github-mcp-server #3231](https://github.com/github/github-mcp-server/issues/3231) |
| Work of parallel agents collides when it is merged | [discussion](https://news.ycombinator.com/item?id=47246905), [example](https://flaviocopes.com/parallel-agent-conflicts/) |
| Agents force-push or delete on shared branches | [claude-code #70378](https://github.com/anthropics/claude-code/issues/70378), [report](https://dev.karakun.com/2026/08/28/coding-agent-pushed-deletion-to-main.html) |
| Answering "who changed this" needs a clone | [Anthropic](https://www.anthropic.com/engineering/redesigning-source-control) |

Tools that people use daily start with one command. Ellinden needed a virtual
environment, a bootstrap file, a Python script that created an identity and a
token, and client configuration written by hand. The token then lasted an hour.

The API also had no way to bring a finished branch back: an agent could branch
without a checkout, but only merge with one.

## Decision

**Order of work.** Before the preview, each problem above gets an answer, in this
order, with its own ADR where it changes a contract:

1. Connect an agent with one command, and list only the tools it may call (this ADR).
2. Edit part of a file without resending it.
3. Merge a branch without a checkout, and report conflicts as data.
4. Keep agents from rewriting or deleting the default branch by accident, and make
   a moved branch recoverable.
5. Read the commit log without a clone, as far as that needs no index. Blame and
   search stay in Phase 2.
6. Import an existing repository with documented, tested steps.

ADR-0028 is otherwise unchanged: the move procedure still waits for feedback.

**One command.** `ellinden admin connect` creates the tenant, its first person and
the agent if they are missing, issues the agent's token, and prints the commands
that add Ellinden to a client. Running it again issues another token for the same
identity; earlier tokens stay valid until they expire or are revoked.

- It is host administration, like `admin bootstrap`. No network API does this.
- **The host may issue a token to an agent directly.** ADR-0011 let the host issue
  tokens only to people. Such a token has no parent; the person who owns the agent
  is recorded as its creator, acting as the system. The agent's lifetime limit
  applies. The scope is at most `repo:admin`, so that this token cannot create
  identities or mint tokens for others.
- **Disabling the owner ends the access of a connected agent**, although its token has
  no parent: a token without a parent is refused when its identity's owner is
  disabled. Tokens that were minted through the API still follow the token chain of
  ADR-0011, so one that another administrator minted stays valid.
- An agent that was disabled is not created again under the same name.
- Printed client commands name the variable `ELLINDEN_TOKEN` and never contain the
  token. The git credential setup applies only to Ellinden's own address, and stops
  other credential helpers from storing the token.
- The local Compose deployment raises the agent lifetime limit from one day to
  seven, so that a trial does not stop overnight. The product default stays.

**Tools by scope.** `tools/list` returns the tools that the token may call. This
saves context and is not a security boundary: every call is authorized on its own,
as before. The OpenAPI description still lists every operation.

## Not solved

Ellinden cannot install dependencies, assign ports or copy `.env` files for a
checkout, judge whether a clean merge is correct, or review a change. It accepts
only bearer tokens, so clients that require OAuth, such as hosted web connectors,
cannot connect.

## Consequences

- The preview comes later than ADR-0028 planned.
- `admin connect` prints a secret to the terminal, as `admin bootstrap` does.
- With Postgres, host administration needs the server stopped
  ([technical debt](../TECH_DEBT_REGISTER.md)), and so does `admin connect`.
- A client that cached the tool list keeps the old one until it reconnects with a
  token of another scope.

# Technical debt register

Known gaps that were left out on purpose. Each entry says where it came from
and what would close it. Remove an entry in the pull request that resolves it.

| Item | Source | Why it is open | To close it |
| --- | --- | --- | --- |
| CLI platform trust stores and enterprise trust policies | [ADR-0021](adr/0021-cli-tls.md) | The loopback TLS test supplies an explicit CA file | Test platform store loading on Windows, macOS and Linux and verify the required enterprise trust policies |
| Commits pushed with git carry no provenance | [ADR-0018](adr/0018-commit-provenance.md), [ADR-0022](adr/0022-git-push-provenance.md) | Hooks do not carry model or session claims; ADR-0022 decided to record the attested pusher per landed ref update, but nothing implements it yet | Implement ADR-0022's push history and exercise the cases its Consequences list |
| Host admin commands need the server stopped on Postgres | [ADR-0020](adr/0020-postgres-store.md), [local setup](local-development.md#postgres-metadata) | With one writer per database, `cambium admin` cannot take the lock while `cambium serve` holds it; bootstrap and human token issuance therefore need a short outage | Route host administration through the running server over a host-only channel, or decide in an ADR that several writers are safe for these methods |
| Intermittent failure in `host_commands_preserve_keys_and_revoke_without_network_credentials` | [deployment tests](../crates/cambium-server/tests/deployment.rs) | Failed once each on two unrelated branches on 2026-12-10 and passed on rerun; the failure output was not kept, and the test's process lock checks are the suspected cause | Capture the failing output, find the race, and fix the test or the lock |
| The Postgres connection has no TLS | [local setup](local-development.md#postgres-metadata) | The workspace builds `sqlx` without a TLS feature, so only loopback, Unix socket or private network connections are safe | Enable a TLS feature that passes the ADR-0003 license policy, and test `sslmode=verify-full` |
| A server that loses the Postgres writer lock keeps running | [ADR-0020](adr/0020-postgres-store.md) | Its writes fail after the acquire timeout, but the process does not exit, so a restarted second instance can take over while the first still holds in-memory work | Exit when the write connection cannot take the lock again, before automatic takeover is designed |

# Technical debt register

Known gaps that were left out on purpose. Each entry says where it came from
and what would close it. Remove an entry in the pull request that resolves it.

| Item | Source | Why it is open | To close it |
| --- | --- | --- | --- |
| CLI platform trust stores and enterprise trust policies | [ADR-0021](adr/0021-cli-tls.md) | The loopback TLS test supplies an explicit CA file | Test platform store loading on Windows, macOS and Linux and verify the required enterprise trust policies |
| Commits pushed with git carry no provenance | [ADR-0018](adr/0018-commit-provenance.md), [ADR-0022](adr/0022-git-push-provenance.md) | Hooks do not carry model or session claims; ADR-0022 decided to record the attested pusher per landed ref update, but nothing implements it yet | Implement ADR-0022's push history and exercise the cases its Consequences list |

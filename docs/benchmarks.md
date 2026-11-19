# Local backend benchmarks

Run this harness to measure the time one client waits for branch creation, a
Git write and a clone. It starts a Cambium deployment with SQLite and signed
Enroute hooks, an independent Enroute server with a file bucket, and a stock
Git daemon. All listeners use ephemeral loopback ports. Each invocation creates
its own temporary directories, credentials and repositories. No containers or
existing deployments are involved.

## Reproduce a run

Use the [development prerequisites](development.md) and the pinned sources in
[vendor/enroute/manifest.toml](../vendor/enroute/manifest.toml). From a clean
checkout at the commit you want to measure, run:

```sh
python3 scripts/prepare_enroute.py
(cd target/enroute && cargo build --locked --bin enroute)
cargo build --locked -p cambium-server --bin cambium
python3 scripts/benchmark_backends.py --runs 9 > target/backend-benchmarks.json
```

Both builds above use the debug profile. For another profile, build both with
that profile and pass the matching executable paths with `--cambium` and
`--enroute`. Save the JSON alongside the build commands. It contains every
sample in milliseconds, medians, UTC time, Git version, OS, architecture,
logical CPU count, checkout revision and dirty flag, the source pin and patch
digest, and the SHA-256 digest of each executable. Record storage, CPU model,
build profile and other activity when comparing machines. The program emits
results only after all trials and data checks succeed.

## Workload and timing boundaries

Each server gets one unreported warmup, then the requested number of measured
trials. The starting server rotates every round. The processes persist but
each trial gets an empty repository, the same seeded main commit and a fresh
clone destination. The seed has one deterministic 64 KiB file. The second
commit adds one deterministic 1 KiB file. Both commits are prepared once,
using fixed identity and time. There is a single client without concurrency.

| Metric | Cambium over Enroute | Standalone Enroute and stock Git |
| --- | --- | --- |
| Branch creation | One HTTP `create_ephemeral_branch` with a ten-minute TTL, including authentication, metadata reservation and durable ref creation. | One stock Git push of a new branch at the seed. These controls provide a plain ref without expiry. |
| Write latency | One stock Git push advancing main from the seed to the prepared child. Includes Git startup, packing, transfer and signed policy hooks. | The same Git push, same commit and objects. Enroute serves smart HTTP. The stock daemon serves the native Git protocol. |
| Clone | One stock `git clone --no-checkout` to an empty destination over the authenticated Git endpoint. | The same clone over the control's network transport. |

Durations use a monotonic clock. Repository provisioning, seed pushes, fixture
creation, verification and teardown are outside the timers. The harness checks
the new branch on the remote before writing, and also reads Cambium's branch
state and expiry. It checks both refs and both files from the new clone. This
measures warm local servers and the host's normal filesystem cache. A new
destination prevents client object reuse. Cache eviction, WAN latency, agent
API `write_changeset` latency, automatic expiry and storage reclamation are
outside this workload.

## Comparison coverage

**walgit — not measured.** At upstream commit `80e9a20`, the documented
persistent setup needs an S3-compatible or GCS bucket. The documented source
build also needs tools unavailable on the measurement host, including
`protoc` and `pnpm`. No build or runtime timing is claimed for it. See the
[pinned upstream instructions](https://github.com/tobi/walgit/blob/80e9a20b29e29aefd16a4dae6f8e274cce85cca5/README.md#running-it).

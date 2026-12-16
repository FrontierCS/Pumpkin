# Testing

This guide is for anyone adding or changing a test. Run a crate's tests with `cargo xtask test --package <crate> [filter]`. Like CI, it runs each test in its own process. Each package has at most one integration test binary, because each binary links the package again. It is a file or directory directly under `tests/`, such as `crates/schema/tests/ir.rs` or `crates/pumpkin/tests/it/`. The one unit test, `language_reference` in `crates/lang/src/reference.rs`, generates the language guide's snapshot tables.

Test behavior a caller relies on through its public interface. A stand-in for another program pins only what its author expected. A local server can stand in for a documented network API, such as a model provider's.

## Replaying a simulated workflow

From the repository root, run a range of consecutive seeds or replay one seed in a fresh process.

```sh
cargo run --release --locked --package simulator -- --seed 0 --count 10
cargo run --release --locked --package simulator -- --seed 7 --count 1
```

Each seed evaluates and places a task. The Hello and FrontierCS profiles use sizes and deadlines from recorded runs. Two build plans compete for a virtual builder's cache and locks. One resulting workflow runs through the production execution loop and WebAssembly workers. A Starlark final call scores the scripted agents' outputs.

Some seeds also run both workflows on one simulated containerd host. Each driver starts execution as soon as its own images are ready and has its own reservation, clock origin and record. Replay seed 5 for two successful runs or seed 15 for a crash after verdict publication. `overlapping_pairs` counts these additional pairs.

Replay seed 660 for an agent saving drafts while another driver builds its solver image. Seed 140 loses the second build driver during that work. Its replacement reuses the cached inputs and rebuilds the unpublished image. `built_during_execution` counts pairs with a build between acknowledged saves. `builder_retries` counts replacement build drivers across all seeds.

Every eighth seed also runs a workflow across providers. Seeds 0 and 16 put one agent on EC2 and one on Modal. Both agents submit twice. The Modal judge waits for both providers to confirm release, then takes two successive EC2 runner leases. Modal releases first in seed 0 and EC2 in seed 16.

Replay seeds 32 and 48 for rejected identities, 64 for a lost deletion reply, 80 for recovery after both launches and 112 for a malformed EC2 instance ID. In seed 96, two EC2 regions assign the same ID. One region detects a failed boot while the other region's inspection is still pending. `mixed_providers` counts these scenarios and the Runpod and Daytona scenarios below.

Cases exercise work targets, runner leases, companions and model streams. The seed controls event order, virtual time, short reads and writes, and faults such as lost replies or a crash during publication.

The simulator runs the provider protocols against an in-memory containerd daemon or scripted EC2 and Modal command replies. For Runpod and Daytona, the simulator supplies both the command jobs and their replies. Sandbox peers, model responses and storage are simulated. The CLI and controller are outside the simulation. Use live tests for Linux I/O, image builds, container execution, credentials, TLS and service behavior.

Each JSON line summarizes up to 1,000 seeds. A failed check prints the seed to replay. To compare `trace_sha256`, rerun the entire range given by that line's `seed` and `count` at the same revision. The digest covers the workflow IR, builds, I/O, decisions, provider observations and durable results.

`stopped` includes expected failures. `injected` counts driver faults that actually fired. `accepted` and `refused` count replies that reached agents, including in stopped runs. `selected_by_workload` counts agent outputs selected in judged runs.

In judged runs, `outputs.replaced` counts saves that changed previously saved bytes. `outputs.raced` counts pairs of calls to the same sandbox where both requests reached sandboxd before either client read its reply. Its two entries count which client finished sending first. Replay seed 77 for a save racing a finish, or 84 for a second save cut short on the wire.

### Generated Starlark tasks

Each seed also checks a generated task. Its entry and bodies load the same calculation through aliases and up to three intervening files. The source combines two to eight operations. The simulator computes each intermediate value independently in Rust and compares the full list with the checked agent input and job keywords. It checks the typed caller defaults and the files read once by the loader. The `language` summary counts those checks separately from the other workflow's results.

Every fourth seed also builds and runs this task on simulated containerd. Replay seed 0 for a job that echoes its payload through `target.capture` and a judge that puts and reads the saved bytes. Seeds 12 and 28 return results at and just above the depth limit of 120. Seed 16 omits a required job argument. In seed 20 a job tries to return its payload handle. In both cases the agent submits nothing and the judge sees an absent output. In seed 24 the judge tries to name its caller. The simulator checks each reply or failure and the files the calls left behind before counting `language.executions`.

The other seeds make one change to the checked task and require a specific refusal. Replay 17 and 18 for nesting and active-call limits, 19 for an unknown recipe stage, 21 for a body given as a dict, 22 for a nonfinite keyword and 33 for the expression budget. Seed 30 exceeds the offered CPU. Seed 31 places each role but exceeds the available cores during work. The source, arguments, observations and diagnostics contribute to `trace_sha256`.

### Runpod and Daytona simulations

Seeds 8 and 24 place one agent and the runner on Runpod, the other agent and the judge on Daytona. They reverse the release order. The simulator checks the inventory while the slower service still holds its allocation. [Runpod termination](https://docs.runpod.io/api-reference-v2/pods/terminate-a-pod) returns 204 on deletion. [Daytona deletion](https://www.daytona.com/docs/api/daytona/sandboxes) returns 202 on acceptance. The job waits for the sandbox's status to reach `deleted`. Seed 56 returns a pending status. On retry the simulated helper checks status by ID and waits for completion without sending another DELETE.

Seeds 72 and 200 both stop before judging. Seed 72 loses the termination request before it takes effect. The retry deletes the Runpod sandbox and confirms release. Seed 200 loses the reply after deletion. The retry reports a missing ID, one possible response the simulator injects. Without positive evidence of release, Pumpkin keeps the sandbox's claim in the ownership journal.

Seed 40 loses both create replies and hides both launches from the first searches. Seed 88 loses the driver before either reply. Recovery runs after the hard end, while another workflow holds allocations with the same launch names. The peers retain both sets of allocations until deletion. Delays and missing results are fault injections. Daytona documents that search results can be stale.

Seeds 104 and 120 reject a changed [TCP mapping](https://docs.runpod.io/pods/configuration/expose-ports) and a [private preview](https://www.daytona.com/docs/preview), respectively. The simulation assumes an authenticated transport for each. It checks registration grants and the requested image and limits. The two CPU classes are examples. Placement applies [Daytona's half-core limits and minimum memory guarantee](https://www.daytona.com/docs/linux-sandboxes). Real adapters still need to establish guest identity, resource enforcement, egress isolation and an absolute end independent of the driver. [Runpod's scheduled stop](https://docs.runpod.io/pods/pod-lifecycle) can run late. [Daytona's lifetime](https://www.daytona.com/docs/lifecycle) counts from sandbox start.

### Moving a provider to command jobs

Follow Modal in `providers/modal/src/sandboxes.rs` and `helper.rs`. Move the launch into `command::Service::start`. Yield the create command with the original deadline, then yield `Step::Claim(id)` as soon as Modal assigns an ID. Use `Step::Setup` for commands that startup cancellation can skip after the claim. Use `Step::Run` for shutdown safeguards that must finish even after cancellation. Implement `command::Operations::locate` using the run and launch name so cleanup can recover a lost reply. Leave intent writes and withdrawal to Pumpkin.

Simulation is optional. To exercise the same job with a scripted helper, supply a peer like `crates/simulator/src/cloud/modal.rs`. Replay seed 371 to see a crash after two of three launches. For a local socket provider, implement `operation::Plan` as in `providers/containerd/src/plan.rs`.

## Checking simulator portability

`cargo xtask portability` checks the portable libraries with their default features off and checks the simulator separately. It also checks the native simulator's normal and build dependencies for live backends. Install the Rust standard libraries for the default targets before the first check.

```sh
rustup target add x86_64-pc-windows-gnu i686-pc-windows-gnu aarch64-apple-darwin
cargo xtask portability
```

Use `--core` for just the library checks. Pass `--target <triple>` once per target to replace the default list.

On x86-64 Linux, `--replay` checks that the 32-bit debug simulator judges seed 343. This exercises calls from optimized Wasmi into unoptimized host callbacks in `worker`. It also compares the JSON output of the 64-bit and 32-bit Linux release builds byte for byte for seeds 0 through 1023.

These checks need a linker with 32-bit C startup files and libraries, and a host that can run 32-bit binaries. If the default linker cannot target i686, set `CARGO_TARGET_I686_UNKNOWN_LINUX_GNU_LINKER` to a suitable compiler driver.

```sh
rustup target add x86_64-unknown-linux-gnu i686-unknown-linux-gnu
cargo xtask portability --replay
```

## Snapshots

Make a snapshot show the behavior the test pins, so a diff shows the change it caught. Mask incidental values such as timestamps and temporary paths. `cargo xtask update snapshots --package <crate> [filter]` rewrites each snapshot that differs. Inspect the diff afterward. A snapshot takes one of three forms:

- An inline expectation, `expect![[...]]`, sits in the test's source. For example, `cargo xtask update snapshots --package schema whole_mib_memory` updates the memory-limit errors.
- CLI help snapshots are SVG files in `crates/pumpkin/tests/it/help/`, which `cargo xtask update snapshots --package pumpkin help::` rewrites. When one differs, the test fails with that file and the command that updates it.
- A `snapshot` block holds a test's expected output directly in a guide. To find the test, search for the block's name, as in `git grep -n '"hello-summary"'`. When the output differs, the failing test prints the command that updates the block. For example, `cargo xtask update snapshots --package lang language_reference` updates the tables in the language guide.

The Hello summary in the README, its verdict in the record guide, and the inline expectation of `run::writes_only_in_its_workspace` come from a test that needs containerd and BuildKit. CI uses neither, so it cannot tell when a change to `examples/hello/` leaves them stale. After such a change, refresh them on a local containerd and BuildKit setup:

```sh
cargo xtask update snapshots --containerd --package pumpkin run::writes_only_in_its_workspace
```

[expect-test's inline expectations](https://github.com/rust-analyzer/expect-test/blob/9e616f9e8e94cd80b0f09155b7d9b4c57e133dbc/src/lib.rs#L21-L37) · [xflags' marked regions](https://github.com/matklad/xflags/blob/bc37dc0b02dd3853aff7cafff1c4f0dd4293af45/crates/xflags-macros/src/update.rs#L3-L66)

## Examples in documentation

In [examples/hello/count.star](../../examples/hello/count.star), `# section:count` and `# endsection:count` mark the lines shown in the [language guide](../language.md). To include that section in another guide, copy the following Markdown:

````markdown
<!-- include: examples/hello/count.star#count -->

```python

```

<!-- endinclude -->
````

Keep the blank lines around the fenced block. Paths start at the repository root. The anchor after `#` names the section, so omit it to copy the whole file.

The excerpt tool sees only files in Git's index, so stage a new guide or source file with `git add` first. Run `cargo xtask update excerpts` to fill the block. CI checks the result.

For a Rust API, use a rustdoc example with an assertion. CI runs `cargo test --doc --workspace --locked`. Pumpkin also tests the guides' hand-written Starlark tables, the way Cargo checks the examples in its SemVer chapter. In `crates/lang/tests/it/guides.rs`, `guide_expressions` evaluates the language guide's Expressions table. Each row gives its example and its value in code spans. `guide_body_methods` runs each call of the workflow guide's Example call table. [Rustdoc book](https://doc.rust-lang.org/rustdoc/write-documentation/documentation-tests.html) · [Cargo's SemVer checks](https://github.com/rust-lang/cargo/blob/26bba48309d080ef3a3a00053f4e1dc879ef1de9/crates/semver-check/src/main.rs#L1-L9)

## CI and release checks

CI is `cargo xtask ci`, which the author runs on the finished change. GitHub runs nothing for a PR. The repository's only workflow, `.github/workflows/release.yml`, runs on tags. `xtask/src/ci.rs` orders the checks. The repository lint is the test `tidy_repository::repository_tidy`, in `xtask/tests/it/tidy_repository.rs` and its modules. Add a rule there, and test it in `xtask/tests/it/main.rs`. API bans are in `clippy.toml`, and test timeouts in `.config/nextest.toml`. The lint's messages state each rule and its fix, so no guide lists them.

CI retries a failed test twice. A test that then passes is reported as flaky, with the output of the try that failed, and does not fail the run. The last run's report stays in `target/nextest/default/junit.xml`.

Keep tests in `cargo xtask ci` independent of containerd, BuildKit, and external services. Loopback connections and temporary files are fine.

The [maintainer](../glossary.md#maintainer) who makes a release chooses which release candidates get a live run. For those candidates, run the checks that `cargo xtask release --help` gives before teams upgrade.

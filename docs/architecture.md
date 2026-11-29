# Architecture

This guide maps Pumpkin's code for contributors: what each part is for and the boundaries between parts. Read the bird's-eye view, then your part of the code map.

A section's sentences that give a reason state its boundaries. Keep them true, or change them here with the code ([style guide](dev/style.md#code-boundaries)).

## Bird's-eye view

Pumpkin runs AI agents on a [task](glossary.md#task), each in its own sandbox, and a final call scores what they submit. Agents' code is untrusted. So each part of a run gets only what the workflow grants, spending is bounded, and no sandbox can alter the record.

A run takes five steps.

1. Pumpkin evaluates the task's Starlark to its images and a workflow IR, which declares roles, grants, model routes, the work deadline, and the final call.
2. One driver process runs the workflow, on the operator's machine or a controller. That machine's Docker engine builds the images, and providers create a sandbox per role instance.
3. In each container, `sandboxd` meets the driver's gateway, by dialing it or by being dialed, and holds a session that carries files, commands, ops, and model requests.
4. The decision core turns each event into actions, which the runtime carries out and records. The model route forwards the model requests it admits.
5. Once all agents' work has ended, the final call runs on its own target and returns the result. The runtime deletes the sandboxes and writes the outcome.

![The driver reaches sandboxes through its gateway and model providers through the model route.](figures/run-machines.svg)

## Entry points

Start at `crates/pumpkin/src/main.rs`. Locally, `pumpkin run` starts the driver. For a controller run, the client sends the task over SSH, and `pumpkin controller serve` starts the run as a systemd job. Hard-linked as `pumpkin-admin`, the same executable installs and checks controllers. Sandbox code makes ops through `sandboxctl`, another name for `sandboxd`.

## Code map

### `crates/stdx`

`stdx` extends the standard library and depends on no other Pumpkin crate, so any crate can use it. A child process gets only the environment its caller states, and `process::run` ends it at its caller's bound. Clippy disallows the alternatives, so no child inherits a secret or outlives its wait by accident.

### `crates/schema`

`ir::Workflow` is the IR as evaluated. `workflow::Workflow` is the IR parsed and cross-checked, and `Placed` adds each role's provider and class. Its only production dependencies are `serde` and `serde_json`, because the small static binaries `sandboxd` and `ec2-boot` link it.

### `crates/decision`

`Core`, in `lib.rs`, takes each `Event` with the run's elapsed time and returns `Action`s. It performs no I/O and reads no clock or randomness, so the same timed events always yield the same actions.

Only the core authorizes ops, so every grant is checked in one place, whose checks `ops.rs` lists. The final call starts once every agent, call, and lease has ended and every work target's sandbox is deleted. So nothing from work runs while it examines the submissions.

### `crates/lang`, `crates/library`, `crates/recipe`

`evaluate` returns a `Plan` of the workflow and its images, or `Problems`. It reads source only through its `Loader` and stops within its `Bounds`, so evaluation is hermetic. At run time, `pumpkin` evaluates each body for the runtime, which calls it through the `runtime::Bodies` trait. A body reaches its sandbox only through the handle it is given. Only `pumpkin` and the tests of `library` depend on `lang`, so the runtime, core, and providers never see the language. `recipe` checks Dockerfiles for unpinned fetches. `library` builds the top-level `library/` directory into `pumpkin`, which serves it under `@pumpkin//`, so a task loads the harnesses its build was tested with.

### `crates/gateway`, `crates/tls`, `crates/sandboxd`

A gateway `Session` delivers each op, model request, and exit as an `Arrival`. `sandboxd` serves the other end, and `tls` carries sessions across the Internet. A session ends on any protocol violation and costs the host only bounded memory and waits, so a sandbox cannot harm the host through it. The two ends share only `schema`, `stdx`, and `tls`, so the protocol is all they agree on. The gateway knows no provider, so every provider's sandboxes get the same sessions.

### `crates/route`

`serve` matches endpoint and model against the role's model route, and the matching `Upstream` forwards the request. The route stays closed, so a request reaches only the models its workflow allows. It refuses provider-side state, hosted tools, and URL fetches, and forwards only its API's headers and those its entry lists. The runtime supplies entries and budget decisions, so the route knows no run.

### `crates/provider`, `crates/engine`, `crates/aws`

A `Provider` reserves capacity, publishes images, and creates sandboxes. Its `Sweep` touches only sandboxes with the given `RunTag`, so runs sharing a provider never reach each other's. A provider call depends only on its arguments and what the platform holds, never on an earlier call, so a new process can reap a run from its record.

No provider depends on another's crate or on `gateway` outside tests, so shared code is a crate of its own. `engine` builds every provider's images. `aws::Cli` runs only declared calls, and each `Call` names what IAM must allow, so `pumpkin-admin policy` prints complete policies.

### `providers/docker`, `providers/ec2`, `providers/modal`

Docker pins each container to whole cores reserved among Pumpkin runs on the engine. EC2 gives each sandbox its own instance in the deployment's [envelope](glossary.md#envelope), and `ec2-boot` locks its network down first. Modal runs sandboxes under gVisor through `pumpkin-modal.py`.

### `crates/runtime`

`Run::prepare` starts the record, and `Run::execute` in `lib.rs` drives the core on one thread. The core orders a run's end up to `Action::Finish`. The runtime then stops what remains, sweeps the providers, and writes `outcome.json`. Every sandbox starts through `Sandboxes::start`, and cleanup deletes whatever the providers still list of the run. So a run ends with none of its sandboxes left, or fails. The runtime depends on no provider's crate, even in tests, so it is written once against `Provider`. Every run deadline is a time on the `Host` clock, so a simulated host decides every outcome that time decides.

### `crates/pumpkin`, `crates/install`, `crates/members`, `crates/retention`

In `pumpkin`, `run.rs` and `driver.rs` start a local run and its driver, and `config.rs` reads the machine's configuration. `star.rs` evaluates a task with `lang`, and `bodies.rs` implements `runtime::Bodies`. `link.rs` is the protocol between a client and its controller. `controller` is the client's end, `serve` the controller's, and `job` runs jobs. `view` and `ls` read records only through the runtime's readers, so they agree on a run. `install` lays out an install's files, `members` parses the members list, and `retention` decides what a controller prunes. None does I/O, so their tests pin each rule on values. Each member's SSH key runs a forced command naming them. This prevents accidents, not a hostile member, because every member's jobs run as one Unix user.

### `crates/guide`, `crates/test-support`, `xtask`, `dist`, `deploy`, `examples`

`guide` keeps the guides' marked regions (source excerpts and test snapshots) in step with their sources, for `xtask` and the tests of `lang` and `pumpkin`. It sits outside `test-support`, so `xtask` uses it without building test code. Only tests depend on `test-support`, which holds shared test code such as the `Provider` conformance suite. `xtask` holds contributor commands, `dist` the task repository's launcher, and `examples` runnable tasks.

The [AWS](../deploy/aws/README.md) and [Docker](../deploy/docker/README.md) deployments make a controller on EC2 or in a privileged container. A Docker controller's jobs use only its inner engine, so paths, CPU reservations, and pruning mean what they mean on EC2.

## Cross-cutting concerns

### Security model

Whatever a sandbox runs is untrusted. A sandbox reaches the host only through its sessions, so the session is the boundary. Docker sandboxes have only loopback, and EC2 sandboxes reach only the gateway's address and port. Modal containers reach each other and DNS, which can carry data out ([Modal](providers.md#the-modal-provider)). Ops go to the core and model requests to the closed route. Agents never reach the final call's target.

`sandboxd` is no boundary within its container, because it runs as the role's user.

A sandbox is known by how it meets the gateway. It dials a private socket, presents an `Attestation` its provider checks, or listens where its creation said.

No key or cloud credential is reachable from a sandbox. The driver's `Upstream` adds the model provider's key, and EC2 containers cannot reach the instance's metadata. EC2 and Modal pull private images with roles of their own. The record keeps no request header's value, only dropped header names and the provider's request ID.

No secret crosses a child's arguments, which other processes can read. The driver reads model provider keys from files, and `aws` and the Modal helper get only paths to their configuration. The client sends a controller job's keys and Modal configuration over SSH standard input. Pumpkin puts only two kinds of secret in a child's environment: ECR's short-lived token for `docker push`, and the session secrets `sandboxd` takes before any command.

### Deadlines and spending bounds

`lasts` sets the hard end, when the core abandons an unfinished run. If the driver dies, Docker sandboxes end with their sessions, and EC2 and Modal end sandboxes by the hard end. A route entry refuses requests once reported usage reaches its budget, but in-flight requests can overshoot.

### The run record

`log.jsonl` grows by whole lines of events, core actions, and sandbox activity. `ir.json`, `sources/`, and `provider.json` are written before it and never again, so a live reader follows only appended lines. Only the driver that holds `driver.pid`'s lock writes the record. Afterward only `Record::reap` writes it, marking a lost run failed, and only `Record::remove` removes it. `ls`, `wait`, and `view` read only the record, so a run looks the same whichever provider ran it.

### Determinism and pinning

Clippy bans hash maps with seeded order, so the same input gives the same records and decisions. Image tags are digests of build inputs or published images. The recipe check cannot see what a `RUN` command fetches or a base image's `ONBUILD` triggers. Downloaded tools and releases are verified by checksum.

### Interfaces

Task authors rely on the IR, sandbox paths and limits, and `sandboxctl` JSON. `Record::open` refuses another `record_version`. A controller job accepts settings whose `envelope` has its own major version and at least the oldest minor it supports. A task repository runs the release its `.pumpkinversion` pins.

### Errors

Errors follow the [error conventions](dev/style.md#errors-and-assertions). Input checks locate problems in source, and `pumpkin::next` suggests the commands to run next.

### Testing

`cargo xtask ci` reaches no Docker engine or cloud, so it tests the core, gateway, route, and runtime with local processes, loopback sockets, and a simulated host and provider. It uses the network only to fetch pinned crates and tools on first use, and `cargo xtask install-tools` fetches the tools ahead. `cargo xtask live` tests real environments ([testing guide](dev/testing.md)).

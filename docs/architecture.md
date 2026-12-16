# Architecture

This guide maps Pumpkin's code for contributors: what each part is for and the boundaries between parts. Read the bird's-eye view, then your part of the code map.

Sentences that give a reason state their section's boundaries. Keep them true, or change them here with the code ([style guide](dev/style.md#code-boundaries)).

## Bird's-eye view

Pumpkin runs agents on a [task](glossary.md#task), each in its own sandbox. A final call receives their [outputs](glossary.md#output) and returns the run's result. Agents' code is untrusted, so each part of a run gets only what the workflow grants, and no sandbox can alter the record.

One driver owns each run on the operator's machine or a controller.

1. The driver evaluates the task, checks its bodies, places each role and verifies capacity for roles that run together.
2. It builds the required images, reserves capacity and opens the record. It publishes images and assets before starting the run clock.
3. Before dispatching a launch, the driver records how to find the sandbox. The gateway authenticates each connection before it carries work.
4. The decision core turns timed events into actions. The driver records each decision before performing its actions.
5. The driver confirms work cleanup before starting the final call. It publishes the verdict before releasing the final sandbox.

![The driver reaches sandboxes through its gateway and model providers through the model route.](figures/run-machines.svg)

## Entry points

Start at `crates/pumpkin/src/main.rs`. Locally, `pumpkin run` starts the driver. For a controller run, the client sends the task over SSH, and `pumpkin controller serve` starts the run as a systemd job. The same executable, hard-linked as `pumpkin-admin`, installs and checks controllers. Sandbox code makes ops through `sandboxctl`, another name for `sandboxd`.

## Code map

### `crates/stdx`

`stdx` provides clocks, deadlines, process control and readiness polling. Callers choose a child's environment and time limit. A caller can drive `process::Running` from its own event loop.

### `crates/schema`

`ir::Workflow` is the IR as evaluated. `workflow::Workflow` is the IR parsed and cross-checked for execution. `workflow::body` defines the target operations that a job or final body calls. `schema`'s only production dependencies are `serde` and `serde_json`, because the small static binaries `sandboxd` and `ec2-boot` link it.

### `crates/placement`

A `Placed` workflow assigns each role to a provider and class. Providers supply their classes and rules, so placement does no I/O.

### `crates/decision`

The driver owns a native Rust `Core` that borrows the placed workflow. Between polls the driver passes it at most one `Event` with its observation time. The core returns actions without doing I/O, reading a clock or executing a task body. The driver records each decision before delivering its actions or resuming a job with a lease receipt.

The driver checks model routes without advancing the core's clock past older events that may still be queued. Only a job holding the lease can take an event's receipt, once, before the next event. Job results stay in the driver, which checks the job and its owner before supplying a result for a status reply or the final verdict.

A decision runs to completion before the driver polls again. It shares the driver's memory and has no instruction budget. A panic in the core stops the driver.

Only the core authorizes ops. It applies output grants in the same turn that checks the payload and arguments, so saving and locking an output together is atomic. `ops.rs` lists the checks. The core requests the final call after teardown of the agents, work calls, leases and work targets. It issues `Action::Finish` as soon as the final call and its leases end.

### `crates/lang`, `crates/recipe`

`evaluate` returns a `Plan` of the workflow and its images, or `Problems`. It reads source only through its `Loader` and stops within its `Bounds`, so evaluation is hermetic. `recipe` checks Dockerfiles for unpinned fetches. Task repositories supply their own harnesses. Pumpkin reserves `@pumpkin//` for the standard library.

### `crates/worker`

Pumpkin builds the Starlark interpreter for WebAssembly and embeds it in the driver. Each job and final call gets a fresh instance. The instance can ask for a captured source file or a typed target operation. The driver keeps the sandbox handle and checks the deadline and cancellation between slices, so an interrupted body needs no shutdown code. The worker receives payload slot numbers. The host keeps the actual bytes.

Wasmi meters each body across all its target requests. A slice can grow to accommodate one indivisible instruction. The host checks the workflow before the run, copies inputs and decodes replies outside the meter.

### `crates/gateway`, `crates/carrier`, `crates/tls`, `crates/sandboxd`

Each container runs `sandboxd`. The driver authenticates its connection through a local socket, a private listener or a TLS tunnel. For a companion, it sends the route to the relay, then authenticates the companion over a second TLS connection inside the first. Only then does it send the companion's grant.

The driver keeps a `gateway::channel::Channel` per connection. It feeds the channel incoming bytes and writes the frames it produces. The channel tracks outstanding commands and transfers. A runner and its companions have separate channels and one lease.

Inside the sandbox, `sandboxd::driver::Session` schedules the gateway, local HTTP and control sockets, and child exits. Linux supplies readiness through `stdx`. The simulator supplies it from scripted sockets and the driver's virtual clock. Both run the same turns and keep partially written frames until the socket accepts the last byte.

The CLI and scripted agents use `sandboxd::control::wait` for `sandboxctl call --wait`. Only an explicit busy refusal permits another call. Once a job is admitted, the caller waits by job ID using the original deadline.

The daemon tries io_uring at startup and falls back to epoll if setup fails. Containerd and EC2 pass `--epoll` to skip ring setup because their seccomp profile excludes it. This choice is independent of the driver's.

### `crates/route`

`route::stream::Transfer` checks the role's grants and builds the request to the model provider. The driver supplies time and network events, controls backpressure and records usage. An idle limit bounds a gap in a response. The run deadline still bounds the entire exchange.

### `crates/provider`, `crates/containerd`, `crates/engine`, `crates/oci`, `crates/aws`, `crates/http-client`

Providers describe the calls their platforms need. The driver owns the sockets, subprocesses, deadlines and record. For cloud launches, the portable driver records the launch name before the first command. It withdraws that intent only if the command never started or the helper confirms it never sent the create request. A lost reply leaves the name for cleanup to resolve. Linux and simulation follow the same rules. The same cloud commands serve a running driver and a later reap.

`containerd` implements the gRPC protocol and builds OCI specs. `engine` drives BuildKit and registries. `oci` checks the manifest and config digests and the image platform. `http-client` handles HTTP exchanges for setup. The AWS calls declare their IAM requirements so `pumpkin-admin policy` can list them.

### `providers/containerd`, `providers/ec2`, `providers/modal`

Containerd reserves whole cores and protects snapshots with leases. EC2 launches one instance per sandbox in the deployment's [envelope](glossary.md#envelope). `ec2-boot` restricts its network and runs the container through containerd. Modal uses `pumpkin-modal.py` to call the Modal SDK.

### `crates/ownership`

The driver, simulator and cleanup tools use one journal format. Live readers follow its verified prefix. Recovery and pruning check the entire journal before treating a sandbox as released.

### `crates/runtime`

`task::load` captures the Starlark sources that bodies will use. `Task::place` fixes role assignments. `build::Driver` schedules dependencies under a job limit. Builds with the same input digest share a lock. After taking it, a waiting build checks the cache again so it can reuse the published image. Only the image digests change when builds finish.

`Run::prepare` reserves resources and opens the record. In `execution`, one `Owner` advances worker slices, sessions, transfers, model requests and provider operations. Workers yield requests and hold no sandbox handles. The owner can discard a worker and still close its sessions and release its resources.

The portable loop asks its host for time and completions. `provision::Provisioner` makes the provisioning decisions, from a launch through admission, deletion and the cleanup sweep. Linux and the simulator supply only its I/O: they save records, meet sandboxes, and run or stop provider commands. Linux polls sockets, child processes and file completions together. Linux worker threads start provider commands and handle filesystem requests. The owner can cancel a queued launch. Once a worker accepts it, cleanup must account for a possible allocation even if the reply is lost.

One writer per run serializes ownership updates and verdict publication. A launch waits for its durable intent. After allocation, shutdown safeguards can run while the writer saves the ID. Setup waits for both.

A separate log writer stores each accepted payload before appending the decision that names it. The owner waits for the batch to finish before acting on the decision. A reader checks one payload at a time against its recorded length and digest. Slow reads leave both writers free.

A separate worker collects output trees and stages runner transfers. The owner batches tree frames from one socket read. Each source waits for its batch to reach storage before the owner reads more. A runner's destination opens only after the whole source passes its limits and structure checks, so a rejected source cannot replace an existing tree.

For local sandboxes, a worker binds the socket before the provider starts the sandbox. After accepting a connection, the owner closes the listener and waits for the worker to unlink its path before using the stream. Cancellation can release the sandbox while that unlink is pending.

For workflows with model routes, a worker records model exchanges. The owner timestamps response data as it arrives. Before reading more from the same stream, it waits for both the sandbox and the recorder to take the current frame. Other sessions and deadlines continue. The owner releases the end of the response after the log writer acknowledges the exchange.

Cleanup combines each provider's inventory with recorded launches and IDs. An unresolved launch, a failed list or a failed deletion blocks judging. The driver and `Record::reap` share the release decisions. Recovery can finish cleanup without executing a body again.

### `crates/simulator`

The simulator uses the same task loader, placement, build scheduler and execution loop. One scheduler drives the WebAssembly workers, scripted providers and clients on virtual hosts. A provider can finish a request after the driver dies. A client can copy the record before or after an operator reaps the run. Checks compare the replies, durable records and provider resources across those transitions.

### `crates/pumpkin`, `crates/controller-link`, `crates/install`, `crates/members`, `crates/retention`

In `pumpkin`, `run.rs` and `driver.rs` start a local run. `config.rs` reads the machine's configuration. `star.rs` supplies the task files and builder to the runtime. `reaping.rs` checks provider identity against the record before cleanup. `controller-link` handles follow streams, record copies and retries for the CLI and the simulator. `link.rs` defines the controller requests, `controller` is the client, `serve` handles requests, and `job` runs jobs.

`install` lays out an install's files, `members` parses the members list, and `retention` decides what a controller prunes. None does I/O, so their tests pin each rule on values. Each member's SSH key runs a forced command naming them. This prevents accidents, not a hostile member, because every member's jobs run as one Unix user.

### `crates/guide`, `crates/test-support`, `xtask`, `dist`, `deploy`, `examples`

`guide` keeps the guides' marked regions (source excerpts and test snapshots) in step with their sources. `xtask` and the tests of `lang` and `pumpkin` use it. `test-support` holds the `Provider` conformance suite and shared test fixtures. `xtask` holds contributor commands, `dist` the task repository's launcher, and `examples` runnable tasks.

The [AWS](../deploy/aws/README.md) and [containerd](../deploy/containerd/README.md) deployments make a controller on EC2 or in a privileged container. An AWS controller builds directly to ECR with BuildKit; a containerd controller builds and runs on its inner BuildKit and containerd daemons.

## Cross-cutting concerns

### Security model

Whatever a sandbox runs is untrusted. A sandbox reaches the host only through its sessions, so the session is the boundary. Containerd sandboxes have only loopback, and EC2 sandboxes reach only the gateway's address and port. Modal containers reach each other. [Modal companions](providers.md#the-modal-provider) can also send data out through DNS. Ops go to the core and model requests to the closed route. Agents never reach the final call's target.

`sandboxd` is not a boundary inside its container, because it runs as the role's user.

A sandbox is known by how it meets the gateway. It dials a private socket, presents an `Attestation` its provider checks, or listens where its creation said and admits the gateway by its grant.

No sandbox can reach a model provider key, because the driver's `Upstream` adds it. EC2 containers cannot reach the instance's metadata. EC2 pulls private images with its sandbox instances' IAM role, and Modal pulls them with a named Modal secret. The record keeps no request header's value, only dropped header names and the provider's request ID.

Pumpkin puts no secret in a child's arguments, which other processes can read. The driver reads model provider keys from files, and `aws` and the Modal helper get only paths to their configuration. The client sends a controller job's keys and Modal configuration over SSH standard input. Pumpkin puts only one kind of secret in a child's environment: the session secrets `sandboxd` takes before any command.

### Deadlines and spending bounds

`decision::lasts` sets the hard end for unfinished work and judging. Cleanup can continue afterward. Provider timeouts and shutdown mechanisms limit what a lost driver can leave running. A route entry refuses requests once reported usage reaches its budget, but in-flight requests can overshoot.

### The run record

A live reader follows complete lines in `log.jsonl`. The driver holds the lock on `driver.pid`. It publishes a verdict in `outcome.json` with cleanup pending. Once published, the agent results and verdict are immutable. A reap marks a lost run failed or clears pending cleanup after successful release. Pruning leaves records with outstanding cleanup in place.

### Determinism and pinning

Clippy bans hash maps with seeded order, so iteration order never changes a record or a decision. Image tags are digests of build inputs or published images. The recipe check cannot see what a `RUN` command fetches or a base image's `ONBUILD` triggers. Downloaded tools and releases are verified by checksum.

### Interfaces

Task authors rely on the workflow language, sandbox paths and limits, and `sandboxctl`'s JSON. `Record::open` refuses another `record_version`. A controller job accepts settings whose `envelope` has the job's major version and at least the oldest minor it supports. A task repository runs the release its `.pumpkinversion` pins.

### Errors

Errors follow the [error conventions](dev/style.md#errors-and-assertions). Input checks locate problems in source, and `pumpkin::next` suggests the commands to run next.

### Testing

`cargo xtask ci` reaches no containerd daemon, BuildKit daemon, or cloud, so it tests the core, gateway, route, and runtime with local processes, loopback sockets, and a simulated host and provider. It uses the network only to fetch pinned crates and tools on first use. `cargo xtask install-tools` fetches the tools in advance. `cargo xtask live` runs the checks that need containerd and BuildKit.

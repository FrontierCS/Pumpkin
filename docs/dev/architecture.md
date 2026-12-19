# Architecture

This guide maps Pumpkin's code for contributors: what each part is for and the boundaries between parts. Read the bird's-eye view, then your part of the code map.

Sentences that give a reason state their section's boundaries. Keep them true, or change them here with the code ([style guide](style.md#code-boundaries)).

## Bird's-eye view

Pumpkin runs agents on a [task](../glossary.md#task), each in its own sandbox. A final call receives their [outputs](../glossary.md#output) and returns the run's result. Agents' code is untrusted, so each part of a run gets only what the workflow grants, and no sandbox can alter the record.

A run takes five steps.

1. Pumpkin evaluates the task's Starlark to its images and a workflow IR, which declares roles, grants, model routes, the work deadline, and the final call.
2. One driver process runs the workflow, on the operator's machine or a controller. BuildKit (`[buildkit]`) builds images into local containerd (`containerd`) or an OCI registry (`ec2`, `modal`), and providers create a sandbox per role instance.
3. In each container, `sandboxd` meets the driver's gateway by dialing it or by being dialed. It holds a session that carries files, commands, ops, and model requests.
4. The decision core, the part of the driver that does no I/O and reads no clock, turns each event into actions, which the runtime carries out and records. The model route forwards the model requests it admits.
5. Once all agents' work has ended, the final call runs on its own target and returns the result. The runtime deletes the sandboxes and writes the outcome.

![The driver reaches sandboxes through its gateway and model providers through the model route.](figures/run-machines.svg)

## Entry points

Start at `src/app/pumpkin/src/main.rs`. Locally, `pumpkin run` starts the driver. For a controller run, the client sends the task over SSH, and `pumpkin controller serve` starts the run as a systemd job. The same executable, hard-linked as `pumpkin-admin`, installs and checks controllers. Sandbox code makes ops through `sandboxctl`, another name for `sandboxd`.

## Code map

### `src/libs/stdx`

`stdx` extends the standard library and depends on no other Pumpkin crate, so any crate can use it. `tls`, `http-client` and `aws` depend only on `stdx` and on each other, for the same reason, and the repository lint checks all four. A child process gets only the environment its caller states, and `process::run` ends it at its caller's bound. Clippy bans the alternatives, so no child inherits a secret or outlives its wait by accident.

### `src/app/schema`

`ir::Workflow` is the IR as evaluated. `workflow::Workflow` is the IR parsed and cross-checked for execution. `workflow::body` defines the target operations that a job or final body calls. `schema`'s only production dependencies are `serde` and `serde_json`, because the small static binaries `sandboxd` and `ec2-boot` link it.

### `src/app/placement`

A `Placed` workflow assigns each role to a provider and class. Providers supply their classes and rules, so placement does no I/O.

### `src/app/decision`

`Core`, in `lib.rs`, takes each `Event` with the run's elapsed time and returns `Action`s. It does no I/O and reads no clock or randomness, so the same timed events always give the same actions.

Only the core authorizes ops. It applies output grants in the same turn that checks the payload and arguments, so saving and locking an output together is atomic. `ops.rs` lists the checks. The final call starts once every agent, call, and lease has ended and every work target's sandbox is deleted, so nothing from work runs during the final call.

### `src/app/lang`, `src/libs/recipe`

`evaluate` returns a `Plan` of the workflow and its images, or `Problems`. It reads source only through its `Loader` and stops within its `Bounds`, so evaluation is hermetic. At run time, `task` evaluates each body for the runtime, which calls it through the `runtime::Bodies` trait. A body reaches its sandbox only through the handle it is given. Only `pumpkin` and `task` depend on `lang`, so the runtime, core, and providers never see the language. Its loader resolves `//` labels from the task root and `@pumpkin//` labels from a separate catalog. `recipe` checks Dockerfiles for unpinned fetches.

### `src/app/gateway`, `src/app/carrier`, `src/libs/tls`, `src/app/sandboxd`

A gateway `Session` delivers each op, model request, and exit as an `Arrival`. `sandboxd` serves the other end, and `tls` carries sessions across the Internet. A session ends on any protocol violation. The two ends share only `schema`, `stdx`, and `carrier` (which wraps `tls`), so they agree on the protocol and on how each carrier meets, and nothing else.

A carrier binds a connection to one sandbox before its session opens. Each module of `carrier` holds both ends of one carrier, so a change to how sandboxes meet the gateway stays in one place. The gateway takes the connection a carrier gives and knows no carrier or provider, so every provider's sandboxes get the same sessions.

### `src/app/route`

`serve` matches endpoint and model against the role's model route, and the matching `Upstream` forwards the request. The route stays closed, so a request reaches only the models its workflow allows. It refuses provider-side state, hosted tools, and URL fetches. It forwards only its API's headers and those its entry lists. The runtime supplies entries and budget decisions, so the route knows no run.

### `src/app/provider`, `src/app/containerd`, `src/app/engine`, `src/libs/aws`

A `Provider` reserves capacity, publishes images, and creates sandboxes. Its `Sweep`, which lists and deletes a run's sandboxes for the run's cleanup and for a reap, touches only sandboxes with the given `RunTag`, so runs sharing a provider never reach each other's sandboxes. A provider call depends only on its arguments and what the platform holds, never on an earlier call, so a new process can reap a run from its record.

No provider depends on another's crate or on `gateway` outside tests, so shared code has its own crate. `containerd` is the gRPC client and confined OCI spec builder shared by local and EC2 sandboxes. `engine` drives BuildKit (`buildctl`) and OCI registries to build images. `aws::Cli` runs only declared calls, and each `Call` names what IAM must allow, so `pumpkin-admin policy` prints complete policies.

### `src/providers/containerd-provider`, `src/providers/ec2`, `src/providers/modal`

Containerd pins each local container to whole cores reserved among Pumpkin runs on the host. EC2 gives each sandbox its own instance in the deployment's [envelope](../glossary.md#envelope), and `ec2-boot` locks its network down and runs the sandbox container through `containerd`. Modal creates sandboxes through `pumpkin-modal.py`. Besides a provider's own crates, as `ec2` uses `ec2-boot`, only the hosts that deploy it and `config`, `controller-host`, `pumpkin` and `reap` may depend on a crate under `src/providers/`, so the rest of the workspace knows providers only through `Provider`, and the repository lint checks this.

### `src/app/runtime`

`Run::prepare` starts the record, and `Run::execute` in `lib.rs` drives the core on one thread. The core orders a run's end up to `Action::Finish`. The runtime then stops what remains, sweeps the providers, and writes `outcome.json`. Every sandbox starts through `Sandboxes::start`, and cleanup deletes whatever the providers still list of the run. The runtime depends on no provider's crate, even in tests, so it is written once against `Provider`. Every run deadline is a time on the `Host` clock, so a host that simulates time can decide every time-dependent outcome.

### `src/app/pumpkin`

`pumpkin` is one executable for every machine, a client or a controller, and for an administrator as `pumpkin-admin`. Its `main.rs` reads the command line, picks whether a command runs here or on a controller, and holds the small commands. `run.rs` and `driver.rs` start a local run and its driver, and `keydir.rs` checks a directory of members' keys for `pumpkin-admin check-members`. The crates of the next two sections hold the rest. They take values rather than flags, so none depends on `clap` or on `pumpkin`.

### `src/app/controller-protocol`, `src/app/controller`, `src/app/controller-host`, `src/app/host`, `src/app/controller-link`, `src/app/jobs`, `src/app/install`, `src/app/members`, `src/app/retention`

`controller-protocol` is the protocol between a client and its controller: the link's requests and answers, and the manifests of what the client sends, which both ends agree on. `controller` is the client's end, and reaches a controller on EC2 through `aws-host`. `controller-host` is the controller's: `serve` answers a client's link, `job` runs jobs and keeps the store of what clients sent, and `host` installs the host's software and units. `src/app/host` holds what `controller-host` and the hosts' crates share, as `provider` does for providers: the controller's settings, as its deployment writes them, the job's configuration made of them, and the host's admin path, user and system commands. `controller-link` holds the frames of answers and of the follow, cancellation and record copy streams, which both ends use, and the client's retries. Its tests drive both ends of a stream, and the retries, in memory. It stays apart from `controller-protocol`, which depends on the runtime, because the runtime's tests copy records with it. `jobs` says where a controller's jobs live and what each job's directory holds.

`install` lays out an install's files, `members` parses the members list, and `retention` decides what a controller prunes. None does I/O, so their tests pin each rule on values. Each member's SSH key runs a forced command naming them. This prevents accidents, not a hostile member, because every member's jobs run as one Unix user.

### `src/hosts/aws`, `src/hosts/containerd`

Each crate under `src/hosts/` holds the code of one kind of host that a controller runs on. `aws-host` declares the calls that `pumpkin`'s own code makes on AWS and gives each principal of a deployment the policy that `pumpkin-admin policy` prints. It finds a controller's EC2 instance by the tag that `deploy/aws` puts on it, and `aws_host::client` starts it and waits for its `sshd` for a client. It holds an EC2 controller's instance metadata lookups, gateway port check, release sync and idle stop, and `pumpkin-admin check`. `containerd-host` holds a containerd controller's settings file and envelope. `controller-host` picks a host's code by the target that its host file names, in `host::Target`. `pumpkin` calls `aws-host` itself for `pumpkin-admin check`, `policy` and `idle`, which read no host file. No host's crate depends on `controller-host`, so what both use is in `src/app/host`. A host's crate may use the providers that it deploys, as `aws-host` uses `ec2`'s permissions. Only `controller`, `controller-host` and `pumpkin` may depend on a host's crate, so each host's code stays in its own crate, and the repository lint checks this.

### `src/app/progress`, `src/app/view`, `src/app/voice`, `src/app/workspace`, `src/app/embedded`, `src/app/config`, `src/app/reap`, `src/app/task`

`view` and `ls` read records only through the runtime's readers, so they agree on a run. `progress` holds the words and rows that say what a run is doing or did, and how a command follows a run to its end. `ls`, `wait`, and `view` share them, so they describe a run alike. `view` serves the runs' records to a browser, from this machine or through the view on a controller. `voice` is how every command speaks to the person at the terminal: its messages, styles, exit statuses, and the commands it says to run next. `workspace` says where `pumpkin`'s files are on this machine, and names paths as its command lines do. `embedded` holds the files that `pumpkin` runs, `sandboxd`, `ec2-boot`, buildifier, and the Modal helper and its lock, and extracts them into the user's cache. `config` reads the machine's configuration, `pumpkin.toml`, and names a controller as its clients and its host do. `reap` stops a run's driver and removes what ended or lost runs left on their providers, which it reaches through the configuration that ran each run, for `cancel` and `reap` here and on a controller. `task` evaluates a task with `lang` and builds its images, implements `runtime::Bodies` for its bodies, and formats and lints its `.star` files.

### `src/tools/guide`, `src/tools/test-support`, `src/tools/xtask`, `dist`, `deploy`, `docs/examples`

`guide` keeps the guides' marked regions (source excerpts and test snapshots) in step with their sources. `xtask` and the tests of `lang` and `pumpkin` use it. Only tests depend on `test-support`, which holds shared test code such as the `Provider` conformance suite. `xtask` holds contributor commands, `dist` the task repository's launcher, and `docs/examples` runnable tasks.

The [AWS](../../deploy/aws/README.md) and [containerd](../../deploy/containerd/README.md) deployments make a controller on EC2 or in a privileged container. An AWS controller builds directly to ECR with BuildKit; a containerd controller builds and runs on its inner BuildKit and containerd daemons.

## Cross-cutting concerns

### Security model

Whatever a sandbox runs is untrusted. A sandbox reaches the host only through its sessions, so the session is the boundary. Containerd sandboxes have only loopback, and EC2 sandboxes reach only the gateway's address and port. Modal containers reach each other, and a [Modal companion](../providers.md#the-modal-provider) resolves public names. Ops go to the core and model requests to the closed route. Agents never reach the final call's target.

A sandbox is known by how it meets the gateway. It dials a private socket, presents an `Attestation` its provider checks, or listens where its creation said and admits the gateway by its grant.

No sandbox can reach a model provider key, because the driver's `Upstream` adds it. EC2 containers cannot reach the instance's metadata. EC2 pulls private images with its sandbox instances' IAM role, and Modal pulls them with a named Modal secret. The record keeps no request header's value, only dropped header names and the provider's request ID.

Pumpkin puts no secret in a child's arguments, which other processes can read. The driver reads model provider keys from files, and `aws` and the Modal helper get only paths to their configuration. The client sends a controller job's keys and Modal configuration over SSH standard input. Pumpkin puts only one kind of secret in a child's environment: the session secrets `sandboxd` takes before any command.

### Deadlines and spending bounds

The core's hard end (`Core::hard_end`) is when it abandons an unfinished run. If the driver dies, containerd sandboxes end with their sessions, and EC2 and Modal end sandboxes by the hard end. A route entry refuses requests once reported usage reaches its budget, but in-flight requests can overshoot.

### The run record

`log.jsonl` grows by whole lines of events, core actions, and sandbox activity. `ir.json`, `sources/`, and `provider.json` are written before it and never again, so a live reader follows only appended lines. Only the driver that holds `driver.pid`'s lock writes the record. Afterward only `Record::reap` writes it, marking a lost run failed, and only `Record::remove` removes it. `ls`, `wait`, and `view` read only the record, so a run looks the same whichever provider ran it.

### Determinism and pinning

Clippy bans hash maps with seeded order, so iteration order never changes a record or a decision. Image tags are digests of build inputs or published images. The recipe check cannot see what a `RUN` command fetches or a base image's `ONBUILD` triggers. Downloaded tools and releases are verified by checksum.

### Interfaces

Task authors rely on what [the workflow guide](../workflows.md) names. `Record::open` refuses another `record_version`. A controller job accepts settings whose `envelope` has the job's major version of its controller's deployment and at least the oldest minor it supports. A task repository runs the release its `.pumpkinversion` pins.

### Errors

Errors follow the [error conventions](style.md#errors-and-assertions). Input checks locate problems in source, and `voice::next` suggests the commands to run next.

### Testing

`cargo xtask ci` reaches no containerd daemon, BuildKit daemon, or cloud, so it tests the core, gateway, route, and runtime with local processes, loopback sockets, fake clocks, and a stand-in provider. It uses the network only to fetch pinned crates and tools on first use. `cargo xtask install-tools` fetches the tools in advance. `cargo xtask live` runs the checks that need containerd and BuildKit.

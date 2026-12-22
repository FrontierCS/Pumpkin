# Architecture

This guide maps Pumpkin's code for contributors: how a run flows, the boundaries the code keeps, and where each crate lives.

Sentences that give a reason state a boundary. Keep them true, or change them here with the code ([style guide](style.md#code-boundaries)).

## Bird's-eye view

Pumpkin runs agents on a [task](../glossary.md#task), each in its own sandbox. A final call receives their [outputs](../glossary.md#output) and returns the run's result. Agents' code is untrusted, so each part of a run gets only what the workflow grants, and no sandbox can alter the record.

A run takes five steps.

1. Pumpkin evaluates the task's Starlark to its images and a workflow IR, which declares roles, grants, model routes, the work deadline, and the final call.
2. One driver process runs the workflow, on the operator's machine or a controller. BuildKit builds the images, and providers create a sandbox per role instance.
3. In each container, `sandboxd` meets the driver's gateway by dialing it or by being dialed. It holds a session that carries files, commands, ops, and model requests.
4. The decision core, the part of the driver that does no I/O and reads no clock, turns each event into actions, which the runtime carries out and records. The model route forwards the model requests it admits.
5. Once all agents' work has ended, the final call runs on its own target and returns the result. The runtime deletes the sandboxes and writes the outcome.

![The driver reaches sandboxes through its gateway and model providers through the model route.](figures/run-machines.svg)

## Code map

Each crate lives under `src/`, in the directory of its kind: `src/libs/` holds the libraries that any crate can use, `src/providers/` the places where sandboxes run, `src/hosts/` the hosts that a controller runs on, `src/app/` the rest of Pumpkin, and `src/tools/` the contributors' tools. A crate's `description` in its manifest is the one statement of its purpose. The test `tidy_repository::manifests::code_map` makes these tables from the manifests and from the lists that the repository lint checks dependencies against, and `cargo xtask update snapshots --package xtask code_map` rewrites them.

<!-- snapshot: crates -->

<!-- prettier-ignore -->
| Crate | Directory | Purpose |
| --- | --- | --- |
| `aws` | `src/libs/aws` | Runs AWS's command line for the calls that Pumpkin declares. |
| `http-client` | `src/libs/http-client` | Makes HTTP/1.1 requests on a connection that its caller owns. |
| `ioloop` | `src/libs/ioloop` | Performs a program's I/O on one thread, on this machine or a simulated one. |
| `markdown` | `src/libs/markdown` | Finds links and sections in Pumpkin's Markdown guides. |
| `recipe` | `src/libs/recipe` | Checks that a Dockerfile's instructions name only pinned images and sources. |
| `stdx` | `src/libs/stdx` | Extends the standard library for every Pumpkin crate. |
| `tls` | `src/libs/tls` | Carries sessions and other connections over TLS. |
| `containerd-provider` | `src/providers/containerd-provider` | Runs sandboxes as containers on local containerd. |
| `ec2` | `src/providers/ec2` | Runs each sandbox on an EC2 instance of its own. |
| `ec2-boot` | `src/providers/ec2-boot` | Boots an EC2 sandbox's instance and runs its container. |
| `modal` | `src/providers/modal` | Runs sandboxes in a Modal workspace. |
| `aws-host` | `src/hosts/aws` | Holds the AWS calls and policies of a controller that `deploy/aws` makes. |
| `containerd-host` | `src/hosts/containerd` | Holds the settings and address of a controller in the privileged container that `deploy/containerd` makes. |
| `carrier` | `src/app/carrier` | Carries a session between the gateway and a sandbox's `sandboxd`. |
| `config` | `src/app/config` | Reads a machine's configuration, `pumpkin.toml`. |
| `containerd` | `src/app/containerd` | Drives containerd over gRPC to run confined containers. |
| `controller` | `src/app/controller` | Runs a client's commands on its controller. |
| `controller-host` | `src/app/controller-host` | Serves a controller's clients and runs their jobs. |
| `controller-link` | `src/app/controller-link` | Frames the streams of a controller's answers, which its client retries. |
| `controller-protocol` | `src/app/controller-protocol` | Defines what a client and its controller send each other. |
| `decision` | `src/app/decision` | Decides a run's next actions from what has happened. |
| `embedded` | `src/app/embedded` | Embeds the files that `pumpkin` runs and extracts them on first use. |
| `engine` | `src/app/engine` | Builds and publishes sandbox images with BuildKit and prunes old ones from containerd. |
| `gateway` | `src/app/gateway` | Serves the host's end of the sessions that sandboxes open. |
| `host` | `src/app/host` | Holds what a controller's host shares with each kind of host. |
| `install` | `src/app/install` | Lays out the files of a Pumpkin install. |
| `jobs` | `src/app/jobs` | Lays out where a controller keeps its jobs. |
| `lang` | `src/app/lang` | Evaluates Pumpkin's subset of Starlark to a workflow. |
| `members` | `src/app/members` | Parses a team's members and the keys that `sshd` admits. |
| `placement` | `src/app/placement` | Places each workflow role in a sandbox class. |
| `progress` | `src/app/progress` | Says what a run is doing or did. |
| `provider` | `src/app/provider` | Defines the interface that every sandbox provider implements. |
| `pumpkin` | `src/app/pumpkin` | Runs workflows as the `pumpkin` command. |
| `reap` | `src/app/reap` | Stops runs and removes what they left on their providers. |
| `retention` | `src/app/retention` | Decides what a controller's prune removes. |
| `route` | `src/app/route` | Admits an agent's model requests and forwards them upstream. |
| `runtime` | `src/app/runtime` | Drives a run and writes its record. |
| `sandboxd` | `src/app/sandboxd` | Supervises the commands in each sandbox. |
| `schema` | `src/app/schema` | Defines the JSON that Pumpkin's parts exchange and record. |
| `task` | `src/app/task` | Evaluates a task and builds its images. |
| `view` | `src/app/view` | Serves runs' records to a browser. |
| `voice` | `src/app/voice` | Speaks to the person at the terminal. |
| `workspace` | `src/app/workspace` | Locates `pumpkin`'s files on this machine. |
| `guide` | `src/tools/guide` | Keeps the guides' marked blocks in step with their sources. |
| `test-support` | `src/tools/test-support` | Holds the test code that several crates share. |
| `xtask` | `src/tools/xtask` | Runs contributor commands as `cargo xtask`. |

<!-- endsnapshot -->

<!-- snapshot: dependency-rules -->

<!-- prettier-ignore -->
| Crates under | Depend on | May be used by | So that |
| --- | --- | --- | --- |
| `src/libs/` | only each other, but in their tests | any crate | any crate of the workspace can use them |
| `src/providers/` | any crate | `config`, `controller-host`, `pumpkin`, `reap` and `xtask` in its tests, their provider's other crates (`ec2` and `ec2-boot`) and the hosts that deploy them (`aws-host` deploys `ec2` and `modal`, `containerd-host` deploys `containerd-provider`) | the rest of the workspace knows providers only through `provider::Provider` |
| `src/hosts/` | any crate | `controller`, `controller-host`, `pumpkin` and `xtask` in its tests | each host's code stays in its own crate |

<!-- endsnapshot -->

## Cross-cutting concerns

### Boundaries

The decision core does no I/O and reads no clock or randomness, so the same timed events always give the same actions. Only the core authorizes ops. It applies output grants in the same turn that checks the payload and arguments, so saving and locking an output together is atomic. The final call starts once every agent, call, and lease has ended and every work target's sandbox is deleted, so nothing from work runs during the final call.

Evaluation reads source only through its loader and stops within its bounds, so it is hermetic. Only `pumpkin` and `task` depend on `lang`, so the runtime, core, and providers never see the language. Providers supply their classes and rules, so placement does no I/O.

The gateway and `sandboxd` share only `schema`, `stdx`, and `carrier`, so they agree on the protocol and on how each carrier meets, and nothing else. A session ends on any protocol violation. A carrier binds a connection to one sandbox before its session opens, and the gateway knows no carrier or provider, so every provider's sandboxes get the same sessions. `schema`'s only production dependencies are `serde` and `serde_json`, because the small static binaries `sandboxd` and `ec2-boot` link it.

The model route stays closed, so a request reaches only the models its workflow allows. It refuses provider-side state, hosted tools, and URL fetches. It forwards only its API's headers and those its entry lists. The runtime supplies entries and budget decisions, so the route knows no run.

A provider's sweep touches only sandboxes with the run's tag, so runs sharing a provider never reach each other's sandboxes. A provider call depends only on its arguments and what the platform holds, never on an earlier call, so a new process can reap a run from its record. No provider depends on another's crate or on `gateway` outside tests, so shared code has its own crate. The runtime depends on no provider's crate, even in tests, so it is written once against `Provider`. Every run deadline is a time on the host's clock, so a host that simulates time can decide every time-dependent outcome.

The crates that `pumpkin` calls take values rather than flags, so none depends on `xflags` or on `pumpkin`. No host's crate depends on `controller-host`, so what both use is in `host`. `install`, `members` and `retention` do no I/O, so their tests pin each rule on values. `view` and `ls` read records only through the runtime's readers, so they agree on a run, and `ls`, `wait`, and `view` share `progress`, so they describe a run alike. Only tests depend on `test-support`.

### I/O

Code that is generic over `ioloop::Io` does no I/O by itself, so a simulated machine can decide the order, the time and the failures that it sees. The interface says when a child has exited. Starting, killing and reaping one stay outside it, because none waits for the child. `stdx::process` runs commands on it, but starts real processes, so code that runs one needs a stand-in for that on a simulated machine.

### Security model

Whatever a sandbox runs is untrusted. A sandbox reaches the host only through its sessions, so the session is the boundary. Containerd sandboxes have only loopback, and EC2 sandboxes reach only the gateway's address and port. Modal containers reach each other, and a [Modal companion](../providers.md#the-modal-provider) resolves public names. Ops go to the core and model requests to the closed route. Agents never reach the final call's target.

A sandbox is known by how it meets the gateway. It dials a private socket, presents an attestation that its provider checks, or listens where its creation said and admits the gateway by its grant.

No sandbox can reach a model provider key, because the driver adds it. EC2 containers cannot reach the instance's metadata. EC2 pulls private images with its sandbox instances' IAM role, and Modal pulls them with a named Modal secret. The record keeps no request header's value, only dropped header names and the provider's request ID.

Pumpkin puts no secret in a child's arguments, which other processes can read. The driver reads model provider keys from files, and `aws` and the Modal helper get only paths to their configuration. The client sends a controller job's keys and Modal configuration over SSH standard input. Pumpkin puts only one kind of secret in a child's environment: the session secrets `sandboxd` takes before any command.

Each member's SSH key runs a forced command naming them. This prevents accidents, not a hostile member, because every member's jobs run as one Unix user.

### Deadlines and spending bounds

The core's hard end is when it abandons an unfinished run. If the driver dies, containerd sandboxes end with their sessions, and EC2 and Modal end sandboxes by the hard end. A route entry refuses requests once reported usage reaches its budget, but in-flight requests can overshoot.

### The run record

Inside `runtime`, the `record` module owns the on-disk layout. Add a typed operation there when a new reader or writer needs data. State who consumes it and which failures it must survive. The repository check flags direct `fs` imports and paths elsewhere in `runtime/src`.

The driver holds the `driver.pid` lock while writing the record. Readers follow complete lines of `log.jsonl` and can read the workflow and provider data once the log appears. After the driver exits, a reap can record a lost run's failure and add deletion receipts.

### Determinism and pinning

Clippy bans hash maps with seeded order, so iteration order never changes a record or a decision. Image tags are digests of build inputs or published images. The recipe check cannot see what a `RUN` command fetches or a base image's `ONBUILD` triggers. Downloaded tools and releases are verified by checksum.

### Interfaces

Task authors rely on what [the workflow guide](../workflows.md) names. A build refuses a record of another `record_version`. A controller job accepts settings whose `envelope` has the job's major version of its controller's deployment and at least the oldest minor it supports. The launcher runs the release its `.pumpkinversion` pins.

### Errors

Errors follow the [error conventions](style.md#errors-and-assertions). Input checks locate problems in source, and errors suggest the commands to run next.

### Testing

`cargo xtask ci`, with or without `--full`, reaches no containerd daemon, BuildKit daemon, or cloud, so it tests the core, gateway, route, and runtime with local processes, loopback sockets, fake clocks, and a stand-in provider. It uses the network only to fetch pinned crates and tools on first use. `cargo xtask install-tools` fetches the tools in advance. `cargo xtask live` runs the checks that need containerd and BuildKit.

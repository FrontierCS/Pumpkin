# Architecture

This guide maps Pumpkin's code for contributors: how a run flows, the boundaries the code keeps, and where each crate lives.

Sentences that give a reason state a boundary. Keep them true, or change them here with the code ([style guide](style.md#code-boundaries)).

## Bird's-eye view

Pumpkin runs agents on a [task](../glossary.md#task), each in its own sandbox. A final call receives their [outputs](../glossary.md#output) and returns the run's result. Agents' code is untrusted, so each part of a run gets only what the workflow grants, and no sandbox can alter the record.

A run takes five steps.

1. Pumpkin evaluates the task's Starlark to its images and a workflow IR, which declares roles, grants, model routes, the work deadline, and the final call.
2. One driver process runs the workflow, on the operator's machine or a controller. BuildKit builds the images, and providers create a sandbox per role instance.
3. In each container, `sandboxd` meets the driver's gateway by dialing it, or over a stream that the provider connects. It holds a session that carries files, commands, ops, and model requests.
4. The decision core, the part of the driver that does no I/O and reads no clock, turns each event into actions, which the runtime carries out and records. The model route forwards the model requests it admits.
5. Once all agents' work has ended, the final call runs on its own target and returns the result. The runtime deletes the sandboxes and writes the outcome.

![The driver reaches sandboxes through its gateway and model providers through the model route.](figures/run-machines.svg)

## Code map

Each crate lives under `src/`, in the directory of its kind: `src/libs/` holds the libraries that any crate can use, `src/providers/` the places where sandboxes run, `src/app/` the rest of Pumpkin, and `src/tools/` the contributors' tools. This command lists each crate with its purpose:

```sh
rg --no-heading '^description' --glob Cargo.toml src
```

A crate under `src/libs/` depends on no crate of the workspace outside that directory, except in its tests, so any crate can use it. The rest of the workspace knows a provider only through `provider::Provider`, so only the crates that choose among the providers depend on a provider's crate. A provider that is a program, as Docker's is, depends on libraries alone, such as `provider-calls`, which defines [what it is asked](../provider-programs.md), and no crate depends on it.

Pumpkin ships what needs no account, and no cloud holds up its tests or a release. So a cloud's program and deployment are an [example](../examples/README.md), which people copy and own.

## Cross-cutting concerns

### Boundaries

The decision core does no I/O and reads no clock or randomness, so the same timed events always give the same actions. Only the core authorizes ops. It applies output grants in the same turn that checks the payload and arguments, so saving and locking an output together is atomic. The final call starts once every agent, call, and lease has ended and every work target's sandbox is deleted, so nothing from work runs during the final call.

Evaluation reads source only through its loader and stops within its bounds, so it is hermetic. Only `pumpkin` and `task` depend on `lang`, so the runtime, core, and providers never see the language. Providers supply their classes and rules, so placement does no I/O.

The gateway and `sandboxd` share only `schema`, `stdx`, and `carrier`, so they agree on the protocol and on how each carrier meets, and nothing else. A session ends on any protocol violation. A carrier binds a connection to one sandbox before its session opens, and the gateway doesn't know which carrier or provider did, so every provider's sandboxes get the same sessions. `schema`'s only production dependencies are `serde` and `serde_json`, because the small static `sandboxd` links it.

The model route stays closed, so a request reaches only the models its workflow allows. It refuses provider-side state, hosted tools, and URL fetches. It forwards only its API's headers and those its entry lists. The runtime supplies entries and budget decisions, so the route knows no run.

A provider's sweep touches only sandboxes with the run's tag, so runs sharing a provider never reach each other's sandboxes. A provider call depends only on its arguments and what the platform holds, never on an earlier call, so a new process can reap a run from its record. No provider depends on another's crate or on `gateway` outside tests, so shared code has its own crate. The runtime depends on no provider's crate, even in tests, so it is written once against `Provider`. Every run deadline is a time on the host's clock, so a host that simulates time can decide every time-dependent outcome.

The crates that `pumpkin` calls take values rather than flags, so none depends on `xflags` or on `pumpkin`. `members` and `retention` do no I/O, so their tests pin each rule on values. `view` and `ls` read records only through the runtime's readers, so they agree on a run, and `ls`, `wait`, and `view` share `progress`, so they describe a run alike. Only tests depend on `test-support`.

### Security model

Whatever a sandbox runs is untrusted. A sandbox reaches the host only through its sessions, so the session is the boundary. Containerd sandboxes have only loopback, and so do those of a program without companions. With some, they have a network that joins them alone. The program's guide says what more they reach. Ops go to the core and model requests to the closed route. Agents never reach the final call's target.

A sandbox is known by how it meets the gateway. It dials a private socket, or its provider, a program, connects the gateway to it over a stream. There, `sandboxd` refuses a sandbox that isn't closed, as far as it sees from within: one with a way out, without a memory limit, as root, or whose root another sandbox could have changed.

No sandbox can reach a model provider key, because the driver adds it. A program's platform pulls the images by a right of its own. The record keeps no request header's value, only dropped header names and the provider's request ID.

Pumpkin puts no secret in a child's arguments, which other processes can read, or in its environment, which its own children inherit. The driver reads model provider keys from files, and a provider's program gets only the paths of those with its logins. The client sends a controller job's keys and logins over SSH standard input.

Each member's SSH key runs a forced command naming them. This prevents accidents, not a hostile member, because every member's jobs run as one Unix user.

### Deadlines and spending bounds

The core's hard end is when it abandons an unfinished run. If the driver dies, the sandboxes end with their sessions. Each end of a session gives it up after 150 seconds without a byte, so they end too if the driver freezes or the network fails, whatever carries the session. A route entry refuses requests once reported usage reaches its budget, but in-flight requests can overshoot.

### The run record

Inside `runtime`, the `record` module owns the on-disk layout. Add a typed operation there when a new reader or writer needs data. State who consumes it and which failures it must survive.

The driver holds the `driver.pid` lock while writing the record. Readers follow complete lines of `log.jsonl` and can read the workflow and provider data once the log appears. After the driver exits, a reap can record a lost run's failure and add deletion receipts.

### Determinism and pinning

Clippy bans hash maps with seeded order, so iteration order never changes a record or a decision. Image tags are digests of build inputs or published images. The recipe check cannot see what a `RUN` command fetches or a base image's `ONBUILD` triggers. Downloaded tools and releases are verified by checksum.

### Interfaces

Task authors rely on what [the workflow guide](../workflows.md) names. A build refuses a record of another `record_version`. A controller's job accepts settings whose `envelope` has the major version that its build takes, and at least the oldest minor. The launcher runs the release its `.pumpkinversion` pins.

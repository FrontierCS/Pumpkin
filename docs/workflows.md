# Writing workflows

A workflow sets out the roles, their grants, the work deadline, and the final call that receives the agents' outputs and returns the run's result. A task's entry file declares it with one `workflow()` call. This page is for task authors. It says how those parts fit together, and [the workflow language](language.md) covers their Starlark. [`examples/hello`](examples/hello/task.star) is a complete workflow that needs no model.

[Keys](#keys) gives what each key of a workflow means. Tasks may rely on the workflow language, sandbox paths and limits, and `sandboxctl`'s JSON.

## Roles

Each role is a template for sandboxes: an image, a non-root user, and the resources each sandbox needs. Pumpkin uses those requirements to [place the role](providers.md#placing-a-run). The `runtime` key determines what runs in the sandbox.

- An **agent** starts its command once. Its `grants` name the functions it can call, and its `egress` sets its [model route](models.md). Each agent ends when it exits, when its finalize grace ends, or at the shared work deadline (`deadline_seconds`), whichever comes first.
- A **target** runs commands sent by a call's body. Commands on a [work target](glossary.md#work-target) cannot make ops or model requests: its processes can outlive a call, so Pumpkin could not tell which job made a request.
- A **runner** provides a fresh sandbox for each lease. Its holder can run commands and copy files, but the runner has no egress or grants. A runner may declare `companions`: containers beside its `main` container. [Providers](providers.md) says which support them. [`examples/companions`](examples/companions/task.star) starts a service in each container.

A role's `assets` are pinned files mounted read-only in each sandbox's `main` container. [Providers](providers.md) says which support them.

A role's image is built from its [recipe](glossary.md#recipe), a Dockerfile. Pin base images by digest, downloaded files by checksum, and Git repositories by full commit. Otherwise the image's tag, a digest of its inputs, would not name what the image holds. `pumpkin check` refuses other fetches but cannot see what a `RUN` command downloads. So download files in a `FROM scratch AS <name>` stage with an `ADD --checksum` for each, and read them with `RUN --mount=type=bind,from=<name>` or `COPY --from=<name>`. An install from a lockfile that pins each package by checksum, such as `npm ci` or `pnpm install --frozen-lockfile`, pins its downloads too.

Every sandbox has a `/pumpkin` directory. In it, `in/` holds the agent's standard input and `out/` holds files to collect in the record. Commands use `home/` as their `HOME`, and Pumpkin collects their output under `log/`.

## Grants

An agent calls a grant by name. Pumpkin checks each call against the grant before running it.

- A **job function** runs its body on a target. The reply gives the job number immediately. Use `sandboxctl status` for its state, remaining quota, and eventual return value. The agent has no direct access to the target.
- An **output grant** lets an agent save its output, finish work, or do both in one call. The command returns a receipt immediately.
- A **session** lets its holder open and close runner leases. To overlap other work, start a detached process from a command. Pumpkin doesn't time it or report its exit. On close, Pumpkin collects `main`'s `out/` and the log of a command still running in any container, but not a companion's `out/`.

`pumpkin check` refuses a workflow that breaks any of these rules:

- A job function or the final call names every target, and a session names every runner, so no role goes unused.
- An agent names a `per_call` target in at most one of its job functions. Other agents can name that target too.
- The final call's target is a `per_call` target that no job function names, so the final call has its target to itself.
- An agent can name a runner in at most one session. Other agents can name the same runner.
- A target's session names a runner that no other session names.
- No target has the image of a runner that an agent leases, or of that runner's companions.

## Agent output

An agent's output is one payload for the final call. Pumpkin saves the bytes as they are. Each save replaces the agent's previous output. Editing the original file, printing to stdout, or leaving files in `/pumpkin/out/` has no effect on the saved bytes.

Give an agent `{"name": "final", "output": "submit"}` to support both commands below.

- `sandboxctl call final answer.tar` saves the file as the agent's output. The reply's `returned.state` is `stored`.
- `sandboxctl call final answer.tar --arg finalize=true` saves the file and locks the output in one call. The reply's `returned.state` is `accepted`. A refusal changes nothing.

For separate commands, use `{"name": "select", "output": "save"}` and `{"name": "finish", "output": "finish"}`. Neither accepts `--arg`. Run `sandboxctl call select answer.tar` to save, then `sandboxctl call finish` to lock the last saved output. Finishing without a prior save leaves the output absent. Saving without a file stores a zero-byte payload.

The final call receives the last saved payload even if the agent never locks it.

## The final call

The final call starts once every agent's work has ended and all work calls, leases, and sandboxes are gone. [Hello](examples/hello/task.star)'s result is `bytes` and `lines`. A failed final call leaves the run without a result.

## Bodies

Define each body as a top-level function in a file loaded by the entry file. Give the `body` field the function itself, as in `"body": count`. Pumpkin reads the caller's argument names, types and defaults from the function definition.

Calls use the sources that Pumpkin recorded and checked at startup, so editing a file during a run doesn't change what its calls run. Declare parameters in this order.

1. The sandbox handle, annotated `Target`.
2. The caller's bytes as a `Payload`. For the final call, leave this parameter unannotated. Pumpkin passes the dict of agent outputs as the second positional argument, as in [Hello's `final_call(target: Target, outputs)`](examples/hello/final.star).
3. Any caller parameters, each annotated `str`, `int`, or `bool`. The caller passes each as `--arg <name>=<value>` to `sandboxctl call`, and Pumpkin reads it as its declared type before running the body. A final call has no caller parameters.
4. Any keyword-only parameters after `*`. A job function's or the final call's `keywords` supply them. `keywords` must be JSON data: functions, NaN and infinities are refused, even inside a list or dict.

| Example call                                                           | What it does                                                                                                                                   |
| ---------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------- |
| `target.put("/task/input", payload)`                                   | Writes a file at the path, creating missing parent directories                                                                                 |
| `target.run(["/opt/check"])`                                           | Runs the command in the target's `cwd` and waits for it, whatever its exit status                                                              |
| `target.capture(["wc", "-c"], stdin = payload)`                        | Runs the command and returns its standard output if it exits 0                                                                                 |
| `target.get("/pumpkin/out/result.json")`                               | Returns the text of the file at the path                                                                                                       |
| `target.caller()`                                                      | Returns the calling agent's role in a job's body                                                                                               |
| `target.with_runner("cpp", compile_source, "/source")`                 | Calls `compile_source(runner, "/source")` on a fresh lease. Closes it even on failure and returns the callback's result after runner deletion. |
| `runner.put(source, "/work/src", container = "builder")`               | Copies the target's tree to a new path in the runner                                                                                           |
| `runner.run(["compile"], timeout_seconds = 30, container = "builder")` | Returns a dict with `end`, `stdout_tail`, and `stderr_tail` for the command                                                                    |
| `runner.get("/work/result", "/out", container = "builder")`            | Copies the runner's file or tree into a new directory on the target, where a file keeps its name                                               |

`target.get` and `target.capture` return UTF-8 text of at most 1 MiB. Larger text fails the body rather than being cut short. Use a runner handle only inside its callback. Its methods accept `container` to select a companion and default to `main`.

A refused runner op, failed copy, unstarted command, incomplete command output, or expired lease fails the body. Failure to delete a runner fails the run.

Return a dict with names as keys and JSON values, at most 1 MiB as JSON. An invalid return value or evaluation error, such as `fail()` or reading a missing file, fails the body. The record keeps the reason, and the caller learns only that the body failed.

## From inside a sandbox

Agents, and commands in a `per_call` target that holds sessions, can make [ops](glossary.md#op) with `sandboxctl`. Run `sandboxctl ops` to list the role's grants, help, limits, and parameters, including any runner companions. Use `sandboxctl ops --text` for shell usage. See `sandboxctl --help` for arguments and exit statuses, and [Op replies](#op-replies) for what each prints.

![An agent calls a job function with sandboxctl. The driver checks the grant, replies with the job number, and runs the body on its target. The agent reads the result through sandboxctl status.](figures/call.svg)

## What `pumpkin check` cannot catch

`pumpkin check` validates role and grant references and checks each body's signature against its kind, but it does not run bodies. Their statements execute only during a call, so a misspelled method passes the check and fails the first call that reaches it.

## Op replies

`sandboxctl` prints each reply as JSON on one line, and its `kind` names it.

<!-- snapshot: op-replies -->

<!-- prettier-ignore -->
| Key | Present | Meaning |
| --- | --- | --- |
| `kind = "ops"` | yes | Either: The reply to `sandboxctl ops`. |
| `role` | yes | The caller's role. A name: at most 64 characters of a-z, 0-9, `_` and `-`, starting with a letter. |
| `remaining_seconds` | yes | The time left to work, in whole seconds rounded down: from when the op reached its owner, or later, until its caller's work ends. |
| `resources` | yes | The caller's CPU and memory limits: its role's. |
| `resources.cpu_millis` | yes | The CPU limit, in thousandths of a CPU. |
| `resources.memory_bytes` | yes | The memory limit, in bytes. |
| `grants` | yes | The grants that the caller holds, each with its limits. |
| `grants[].kind = "job"` | yes | Either: A job function, with the limits that the workflow gives it. |
| `grants[].help` |  | The public description of the call, its payload and its result, shown to its caller. |
| `grants[].name` | yes | The name that the caller calls it by. A name: at most 64 characters of a-z, 0-9, `_` and `-`, starting with a letter. |
| `grants[].payload_max_bytes` | yes | As the workflow gives it. |
| `grants[].calls` | yes, or `null` | As the workflow gives it, or `null` for no limit. |
| `grants[].cumulative_seconds` | yes, or `null` | As the workflow gives it, or `null` for no limit. |
| `grants[].call_timeout_seconds` | yes | As the workflow gives it. |
| `grants[].arguments` |  | The parameters that the caller gives, by name, each as `--arg <name>=<value>`. Each `<name>`: A name: at most 64 characters of a-z, 0-9, `_` and `-`, starting with a letter. |
| `grants[].arguments.<name>.type = "str"` | yes | Either: Any text. |
| `grants[].arguments.<name>.default` |  | The value when the caller gives none. |
| `grants[].arguments.<name>.type = "int"` | yes | Or: A signed integer in decimal digits. |
| `grants[].arguments.<name>.default` |  | The value when the caller gives none. |
| `grants[].arguments.<name>.type = "bool"` | yes | Or: `true` or `false`. |
| `grants[].arguments.<name>.default` |  | The value when the caller gives none. |
| `grants[].kind = "session"` | yes | Or: A session, with the limits that the workflow gives it. |
| `grants[].help` |  | The public description of the call, its payload and its result, shown to its caller. |
| `grants[].name` | yes | The name that the caller calls it by. A name: at most 64 characters of a-z, 0-9, `_` and `-`, starting with a letter. |
| `grants[].instances` | yes | As the workflow gives it. |
| `grants[].instance_seconds` | yes | As the workflow gives it. |
| `grants[].cumulative_seconds` | yes, or `null` | As the workflow gives it, or `null` for no limit. |
| `grants[].commands` | yes, or `null` | As the workflow gives it, or `null` for no limit. |
| `grants[].transfer_bytes` | yes | As the workflow gives it. |
| `grants[].companions` |  | The companions that each lease's runner holds beside `main`, which a command or a copy names as its `container`. Absent, none. The name of a runner's companion, and its host name within the sandbox. It is a DNS label of at most 63 characters of a-z, 0-9 and `-`, which starts with a letter and ends with a letter or a digit. It is neither `main`, the name of the runner's own container, nor `localhost`. |
| `grants[].remaining` | yes | What it has left, as a lease opened now would have its own time whole. Each time is in whole seconds, rounded down. |
| `grants[].remaining.instances` | yes | How many more of the session's leases may be open now. |
| `grants[].remaining.instance_seconds` | yes | The lease's own time left: all of it until its runner is ready, none once it has ended. |
| `grants[].remaining.cumulative_seconds` | yes, or `null` | The session's time left, which each of its leases open at once spends, or `null` if the session doesn't limit it. |
| `grants[].remaining.commands` | yes, or `null` | The session's commands left, a transfer counting as one, or `null` if the session doesn't limit them. |
| `grants[].kind = "output"` | yes | Or: An output grant, which saves or locks the caller's output. |
| `grants[].help` |  | The public description of the call and its payload, shown to its caller. |
| `grants[].name` | yes | The name that the caller calls it by. A name: at most 64 characters of a-z, 0-9, `_` and `-`, starting with a letter. |
| `grants[].mode` | yes | What a call does, as the workflow gives it. |
| `grants[].mode = "submit"` |  | Either: Replace the output and, with `--arg finalize=true`, lock it in the same call. |
| `grants[].mode = "save"` |  | Or: Replace the output without locking it. |
| `grants[].mode = "finish"` |  | Or: End work with the last output, even if there is none. Takes no payload. |
| `grants[].payload_max_bytes` | yes | The most bytes a payload may hold: the final call's limit, since the final call receives the output. It is 0 for `finish`, which takes no payload. |
| `kind = "call"` | yes | Either: A job function's: the job that runs the call, queued, which `status` follows, and what the function has left now that the call counts against it. |
| `job` | yes | The job's number, which `sandboxctl status` takes. |
| `remaining` | yes | What the function has left now that the call counts against it. |
| `remaining.calls` | yes, or `null` | The calls left, or `null` if the function doesn't limit them. |
| `remaining.seconds` | yes, or `null` | The call time left, in whole seconds rounded down, or `null` if the function doesn't limit it. |
| `kind = "call"` | yes | Or: An output grant's: what the call did with the caller's output. |
| `returned` | yes | What the call did, under the name a completed job's status gives its result, so that `sandboxctl call --wait` prints what came back as `returned` for either kind of grant. |
| `returned.state = "stored"` | yes | Either: The payload replaced the caller's output, and its work goes on. |
| `returned.state = "accepted"` | yes | Or: The caller's output is locked: its ops are refused from now on, and its work ends after its grace. A `submit` call's payload replaced the output first. A `finish` call saves nothing, so the output is the last one saved, or absent if there was none. |
| `remaining_seconds` | yes | The time left to work, in whole seconds rounded down: from when the op reached its owner, or later, until the deadline, or, once the call has ended the work, until the end of the grace to wind down, if that comes first. |
| `kind = "status"` | yes | Or: The reply to `sandboxctl status`. |
| `job` | yes | The job's number. |
| `state` | yes | Where the job is. |
| `state = "queued"` |  | Either: Accepted; its body hasn't started. |
| `state = "running"` |  | Or: Its body is running, or has ended and its target is being cleaned up. |
| `state = "completed"` |  | Or: The body returned. |
| `state = "errored"` |  | Or: The body didn't return. |
| `returned` |  | Once the body has returned. What a body returned, by name, each with its value. |
| `failure` |  | Why the job gave no result, once it has ended without one. |
| `failure.code` | yes | What went wrong. |
| `failure.code = "call_timeout"` |  | Either: The call's body ran past its timeout. |
| `failure.code = "call_error"` |  | Or: The call's body failed before it returned. |
| `failure.message` | yes | What happened, in a sentence. |
| `model_requests_over_budget` |  | Once the job has ended, how many of its target's model requests the route had barred for a spent budget by then, if any. |
| `remaining` | yes | What its function has left. |
| `remaining.calls` | yes, or `null` | The calls left, or `null` if the function doesn't limit them. |
| `remaining.seconds` | yes, or `null` | The call time left, in whole seconds rounded down, or `null` if the function doesn't limit it. |
| `kind = "lease"` | yes | Or: The reply to a session's `open`, `run`, `put`, `get` and `close`. |
| `lease` | yes | The lease's number, which the session's other functions take. |
| `remaining` | yes | What the lease and its session have left now that the op counts against them. Each time is in whole seconds, rounded down. |
| `remaining.instances` | yes | How many more of the session's leases may be open now. |
| `remaining.instance_seconds` | yes | The lease's own time left: all of it until its runner is ready, none once it has ended. |
| `remaining.cumulative_seconds` | yes, or `null` | The session's time left, which each of its leases open at once spends, or `null` if the session doesn't limit it. |
| `remaining.commands` | yes, or `null` | The session's commands left, a transfer counting as one, or `null` if the session doesn't limit them. |
| `kind = "lease_status"` | yes | Or: The reply to a session's `status`. It goes to the lease's holder alone, since it carries the ends of its commands' output. |
| `lease` | yes | The lease's number. |
| `state` | yes | How it is doing. |
| `state = "starting"` |  | Either: Its runner is starting. |
| `state = "ready"` |  | Or: Its runner is ready, and runs none of its commands. |
| `state = "running"` |  | Or: Its runner runs a command, or collects what the command wrote, or a tree moves to or from it. |
| `state = "closing"` |  | Or: It was closed, or its time ran out, and its runner is being removed, until which it holds its instance of its session's `instances`; then it is `closed` or `expired`. |
| `state = "closed"` |  | Or: It was closed, as its holder asked or as its holder's work ended. |
| `state = "expired"` |  | Or: Its time, or its session's, ran out. |
| `state = "failed"` |  | Or: Its runner failed to start, as when its provider had no room, or failed as it ran: no fault of its holder's, which may open another. |
| `elapsed_seconds` | yes | The time since it was opened, in whole seconds rounded down, its runner's start included. |
| `busy_seconds` | yes | Of the time it has been charged for, from its runner's ready until its close, how long a command or transfer of its ran, in whole seconds rounded down. |
| `idle_seconds` | yes | The rest of the time it has been charged for, likewise. |
| `failure` | yes, or `null` | Why its runner failed, as the run and its provider said it, of at most 3 KiB; `null` unless it has. |
| `last` | yes, or `null` | The last command or transfer it ran; `null` until it has run one. |
| `last.kind = "command"` | yes | Either: A program that it ran. |
| `last.command` | yes | Its number among the lease's commands and transfers, from 0. |
| `last.end` | yes, or `null` | How it ended; `null` while it runs, and for one that ran when its lease ended. |
| `last.end.exited` |  | Either: It exited, or a signal killed it. |
| `last.end.exited.code` |  | Either: It exited with this status. |
| `last.end.exited.signal` |  | Or: This signal killed it. |
| `last.end = "timed_out"` |  | Or: It ran past its timeout, and was killed. |
| `last.end = "unstarted"` |  | Or: It didn't start, for the reason its standard error's end gives. |
| `last.stdout` | yes | The end of what it wrote to its standard output, at most 21 KiB as JSON writes it; empty until it has ended. |
| `last.stderr` | yes | The same of its standard error. |
| `last.kind = "transfer"` | yes | Or: A tree that it copied to or from its runner. |
| `last.transfer` | yes | Its number among the lease's commands and transfers, from 0. |
| `last.end` | yes, or `null` | How it ended; `null` while it runs, and for one that ran when its lease ended. |
| `last.end.moved` |  | Either: The whole tree arrived at its destination. |
| `last.end.moved.entries` | yes | How many entries arrived, directories included. |
| `last.end.moved.bytes` | yes | How many bytes of files arrived. |
| `last.end.failed` |  | Or: It failed, or was cut short by its lease's end, for this reason, of at most 3 KiB in a status: what of the tree arrived before then stays at its destination. |
| `remaining` | yes | What the lease and its session have left. Each time is in whole seconds, rounded down. |
| `remaining.instances` | yes | How many more of the session's leases may be open now. |
| `remaining.instance_seconds` | yes | The lease's own time left: all of it until its runner is ready, none once it has ended. |
| `remaining.cumulative_seconds` | yes, or `null` | The session's time left, which each of its leases open at once spends, or `null` if the session doesn't limit it. |
| `remaining.commands` | yes, or `null` | The session's commands left, a transfer counting as one, or `null` if the session doesn't limit them. |
| `kind = "refused"` | yes | Or: The owner refused the op, and did nothing, for the reason given. |
| `message` | yes | The reason. |
| `busy` |  | True if the caller can retry this uncharged call once the current call ends. |

<!-- endsnapshot -->

## Keys

<!-- snapshot: workflow-keys -->

<!-- prettier-ignore -->
| Key | Required | Meaning |
| --- | --- | --- |
| `name` | yes | The name that `ls` and the run's record give the workflow. A workflow's name, such as `vendor/task`: at most 128 characters of A-Z, a-z, 0-9, `.`, `_`, `-` and `/`, and not empty. |
| `deadline_seconds` | yes | How long all agents may work, counted from their start, at the latest from the longest agent startup bound after run start. With the longest finalize grace and the final call's timeout, at most 30 days. |
| `roles` | yes | The sandboxes in declaration order, including at least one agent. |
| `roles[].name` | yes | How grants, sessions and the final call name the role, unique among the roles. A name: at most 64 characters of a-z, 0-9, `_` and `-`, starting with a letter. |
| `roles[].image` | yes | What an `image()` call gives. An image, by the digest of its manifest: `sha256:` and its 64 lowercase hexadecimal digits. |
| `roles[].assets` |  | The files that each of the role's sandboxes holds in `main`, never in a companion, each asset read-only at its path. No two are at one path, or one below another, and an agent's `dirs` and `files` are outside them. Only a class that holds assets takes the role. |
| `roles[].assets[].path` | yes | Where the asset is in each sandbox. A path in a sandbox that a role holds an asset at: one that a workflow may put a file at, outside `/dev`, `/proc` and `/sys`. |
| `roles[].assets[].files` | yes | The files it holds. An asset's files, each pinned by its SHA-256: at least one, at most 100000, no two at one path, and none below another's path. |
| `roles[].assets[].files[].path` | yes | Where it is below its asset's path. It holds no newline. A relative path of one or more components, none of them empty, `.` or `..`, so that it stays below the directory it is joined to. |
| `roles[].assets[].files[].url` | yes | Where the file is fetched from. An `https://` URL with a host, of at most 8000 bytes, with no user, and no whitespace or control character. |
| `roles[].assets[].files[].size` | yes | In bytes. |
| `roles[].assets[].files[].sha256` | yes | The SHA-256 that the fetched file has. A content digest: `sha256:` and its 64 lowercase hexadecimal digits. |
| `roles[].user` | yes | The numeric user and group, neither of them root, that the role's commands run as. |
| `roles[].user.uid` | yes | The user's number. |
| `roles[].user.gid` | yes | The group's number. |
| `roles[].needs` | yes | What each of the role's sandboxes needs. |
| `roles[].needs.cpu_millis` | yes | The CPU limit, in thousandths of a CPU. |
| `roles[].needs.memory_bytes` | yes | The memory limit, in bytes, a whole number of MiB. |
| `roles[].needs.gpu` |  | The GPUs, of one model. |
| `roles[].needs.gpu.count` | yes | How many of them each sandbox needs. |
| `roles[].needs.gpu.model` | yes | What each of them is, the same for all. A GPU's model, as `nvidia-smi` names the device, such as `NVIDIA H100 80GB HBM3`: not empty, and with no control character. |
| `roles[].needs.cpu_features` |  | The flags of the CPU that the role's commands rely on. A CPU's flag, as `/proc/cpuinfo` names it, such as `avx512f`: lowercase ASCII letters, digits and `_`, at least one. |
| `roles[].needs.cpu_model` |  | The model of the CPU that the role's sandboxes run on. A CPU's model, as `/proc/cpuinfo` names it in `model name`, such as `AMD EPYC 7R13 Processor`: not empty, and with no control character. |
| `roles[].runtime` | yes | What runs in the role's sandboxes. |
| `roles[].runtime.agent` |  | Either: An agent harness, whose `files`, `stdin` and `env` the agent can read and the record keeps: keep secrets out of them. |
| `roles[].runtime.agent.command` | yes | The command that launches the harness, as the role's user. |
| `roles[].runtime.agent.command.argv` | yes | The whole command line; the image's own `ENTRYPOINT` and `CMD` are not used. A command's program and arguments. The program is not empty, and nothing holds a NUL byte. |
| `roles[].runtime.agent.command.env` |  | Variables added to the image's environment. The image's variables come first, then Pumpkin's own `HOME=/pumpkin/home`, then these, each overriding the ones before. A command that can make ops then has the directory of `/.pumpkin/bin/sandboxctl` put first on `PATH`. Environment entries, each name set once. An environment entry, written `NAME=value`. The name is a POSIX environment variable name, and the value holds no NUL byte. Defaults to none. |
| `roles[].runtime.agent.command.cwd` | yes | The directory the command starts in. An absolute path without empty, `.` or `..` components. |
| `roles[].runtime.agent.dirs` |  | Directories to make as the role's user before the command starts, in order of their paths, each with its `mode`, whatever the umask. Each one's parent is in the image or among them. A directory that the image has already is kept as it is. |
| `roles[].runtime.agent.dirs[].path` | yes | Where it is made. A path in a sandbox that a workflow may put a directory or a file at: an absolute path other than `/`, outside the directories that hold Pumpkin's own files. |
| `roles[].runtime.agent.dirs[].mode` | yes | Its permission bits, to which the owner's read, write and search are added. Permission bits for a file's owner, its group and others: `0` and three octal digits, such as `0644`. |
| `roles[].runtime.agent.files` |  | Text files to write as the role's user after `dirs`, each with its `mode` as given, whatever the umask, in a directory that the image has or `dirs` makes. A file that the image has already fails the agent's start. No path of `dirs` and `files` is given twice, and none is below a file. |
| `roles[].runtime.agent.files[].path` | yes | Where it is written. A path in a sandbox that a workflow may put a directory or a file at: an absolute path other than `/`, outside the directories that hold Pumpkin's own files. |
| `roles[].runtime.agent.files[].mode` | yes | Its permission bits. Permission bits for a file's owner, its group and others: `0` and three octal digits, such as `0644`. |
| `roles[].runtime.agent.files[].content` | yes | The text it holds. |
| `roles[].runtime.agent.prepend_grant_help` |  | Prepend this role's grant guide and a task heading to `stdin`. Defaults to `false`. |
| `roles[].runtime.agent.stdin` |  | The task input, which the command reads on its standard input. Absent, empty. |
| `roles[].runtime.agent.finalize_grace_seconds` | yes | How long the agent may keep running after a call of its ends its work. Its ops are refused meanwhile, while its model route stays open. The agent ends on exit, at the end of its grace or at the shared deadline, whichever comes first. 0 ends its work in that call's step. |
| `roles[].runtime.agent.egress` |  | The agent's routes out, open while it works. Defaults to none. |
| `roles[].runtime.agent.egress.model` |  | The routes to the upstreams' models. A model route: one entry at least, each for an API in which the role's code writes model requests. Each model is in one entry alone for its API, and a request goes through the entry for its API that allows its model. |
| `roles[].runtime.agent.egress.model[].api` | yes | The API that the requests are written in. |
| `roles[].runtime.agent.egress.model[].api = "responses"` |  | Either: OpenAI's Responses API. |
| `roles[].runtime.agent.egress.model[].api = "chat"` |  | Or: OpenAI's Chat Completions API, which most clients of a provider that speaks OpenAI's API write. |
| `roles[].runtime.agent.egress.model[].api = "messages"` |  | Or: Anthropic's Messages API. |
| `roles[].runtime.agent.egress.model[].api = "generate_content"` |  | Or: Google's Gemini API: its `generateContent` and `streamGenerateContent` methods. |
| `roles[].runtime.agent.egress.model[].models` | yes | The models that requests may name. The models a route allows: at least one, each listed once. The name of a model the model provider serves: one word. |
| `roles[].runtime.agent.egress.model[].request_headers` |  | The request headers that the route passes upstream as sent, besides the API's own: those a client's product adds to it. Any other request header stays behind. The name of an HTTP header that a model route's entry passes: at most 64 lowercase characters of an HTTP token ([RFC 9110](https://www.rfc-editor.org/rfc/rfc9110.html#section-5.6.2)). None names a header that carries a credential, picks an account, signs a request, frames a message or sets its coding, which the route passes for no workflow. The refusal covers each API's own headers and HTTP's framing; the headers that a gateway in front of a provider gives meaning to are the operator's to keep off, since no list here can name every gateway's. |
| `roles[].runtime.agent.egress.model[].response_headers` |  | The response headers that the route passes back as the upstream sent them, besides the API's own. Any other response header stays behind. The name of an HTTP header that a model route's entry passes: at most 64 lowercase characters of an HTTP token ([RFC 9110](https://www.rfc-editor.org/rfc/rfc9110.html#section-5.6.2)). None names a header that carries a credential, picks an account, signs a request, frames a message or sets its coding, which the route passes for no workflow. The refusal covers each API's own headers and HTTP's framing; the headers that a gateway in front of a provider gives meaning to are the operator's to keep off, since no list here can name every gateway's. |
| `roles[].runtime.agent.egress.model[].budget` |  | Absent, unbounded. The most that a role's model requests through one entry of its route may cost, over all the role's sandboxes, at the prices that the run's configuration gives each model's tokens. A run starts only if every kind of token of each model of the entry has a price. What is counted is the tokens that each response through the entry reported, priced once it has ended; one that reported none, or more input read from and written to the cache than input, adds nothing. Once the count reaches the budget, the route refuses each later request through the entry with a 400 that says that its budget is exhausted, and no other entry's. Requests in flight then are answered all the same, so the spend may pass the budget by what they cost. |
| `roles[].runtime.agent.egress.model[].budget.microusd` | yes | Millionths of a US dollar, such as `15 * USD` for $15. |
| `roles[].runtime.agent.grants` |  | The functions the agent may call while it works. Each is written as its `name`, an optional `help`, and one key, its function's kind, that holds the function. |
| `roles[].runtime.agent.grants[].name` | yes | Unique among the role's grants. A name: at most 64 characters of a-z, 0-9, `_` and `-`, starting with a letter. |
| `roles[].runtime.agent.grants[].help` |  | The public description of the call, its payload and its result, shown to its caller. The body's source, its docstring and its keywords stay on the host. |
| `roles[].runtime.agent.grants[].job` |  | Either: A job function, whose body each call runs on `target`, as a job that the caller follows. The body receives a handle to its target's sandbox and the caller's payload. Its return is the job's result. The function runs one call at a time: a call made while one of its calls is queued, running or releasing its sandbox is refused. The caller may hear how a call ended while its sandbox is still being deleted. |
| `roles[].runtime.agent.grants[].job.target` | yes | The fresh or shared target on which the body runs. A name: at most 64 characters of a-z, 0-9, `_` and `-`, starting with a letter. |
| `roles[].runtime.agent.grants[].job.body` | yes | The `def` that runs each call. |
| `roles[].runtime.agent.grants[].job.keywords` |  | The keyword arguments that each call passes the body, by the keyword-only parameter each names; absent, none. |
| `roles[].runtime.agent.grants[].job.payload_max_bytes` | yes | The most bytes a call's payload may hold, at most 64 MiB, since it comes in an op. |
| `roles[].runtime.agent.grants[].job.calls` |  | The most calls the holder may make. |
| `roles[].runtime.agent.grants[].job.cumulative_seconds` |  | The most time the holder's calls may take in all, each counting once it has ended. |
| `roles[].runtime.agent.grants[].job.call_timeout_seconds` | yes | The timeout of each call, counted from the body's start. A call also ends with the function's cumulative time, or with the work phase, if either comes first. |
| `roles[].runtime.agent.grants[].session` |  | Or: A session, which leases runners. The host's six functions over leases of `runner`, each lease a fresh instance of the role that runs the commands its holder sends, called as `<name>.open`, `.run`, `.put`, `.get`, `.status` and `.close`. A lease runs one command or transfer at a time, across all its containers, until the holder closes it, its time runs out, or the holder's work ends: the work phase, for the agent; its body, for a target's call. Its time runs from when its runner is ready until it ends. A target's limits are each call's: a call starts with all of them. |
| `roles[].runtime.agent.grants[].session.runner` | yes | The runner role that each lease starts afresh. Distinct agents may lease the same runner role. A target's session names a runner no other session names. An agent's runner, and each of its companions, has an image no target has. A name: at most 64 characters of a-z, 0-9, `_` and `-`, starting with a letter. |
| `roles[].runtime.agent.grants[].session.instances` | yes | The most leases open at once, each until its runner is gone. |
| `roles[].runtime.agent.grants[].session.instance_seconds` | yes | The most time each lease may last. |
| `roles[].runtime.agent.grants[].session.cumulative_seconds` |  | The most time the session's leases may last in all, each lease open at once counting. |
| `roles[].runtime.agent.grants[].session.commands` |  | The most commands the session's leases may run in all, each transfer of a tree to or from a lease's runner counting as one. |
| `roles[].runtime.agent.grants[].session.transfer_bytes` | yes | The most bytes of files each transfer may move, at most 1 GiB: a tree that holds more is refused as it is collected. |
| `roles[].runtime.agent.grants[].output` |  | Or: An output grant, which saves or locks the caller's output. |
| `roles[].runtime.agent.grants[].output = "submit"` |  | Either: Replace the output and, with `--arg finalize=true`, lock it in the same call. |
| `roles[].runtime.agent.grants[].output = "save"` |  | Or: Replace the output without locking it. |
| `roles[].runtime.agent.grants[].output = "finish"` |  | Or: End work with the last output, even if there is none. Takes no payload. |
| `roles[].runtime.target` |  | Or: A target runs the commands a call's body sends. Each command runs as the role's user, as an agent's `command` runs, with the body's argument vector. |
| `roles[].runtime.target.lifetime` |  | Which calls share a sandbox. Absent, each call has its own. |
| `roles[].runtime.target.lifetime = "per_call"` |  | Either: Each call owns its sandbox until its body ends. |
| `roles[].runtime.target.lifetime = "work_phase"` |  | Or: All work-phase calls use one sandbox, one complete body at a time, which keeps the files each body leaves, a failed one's too. A call while another's body runs, or while that body's runner is being deleted, is refused as busy, and isn't charged. Once the sandbox's session has ended, each later call is refused, and the agents work on. Once the work phase's calls have ended, the run collects the sandbox's output and deletes it, before the final call. |
| `roles[].runtime.target.cwd` | yes | The directory each command starts in. An absolute path without empty, `.` or `..` components. |
| `roles[].runtime.target.env` |  | Variables added to each command's environment, as an agent's `command.env` is. Environment entries, each name set once. An environment entry, written `NAME=value`. The name is a POSIX environment variable name, and the value holds no NUL byte. Defaults to none. |
| `roles[].runtime.target.egress` |  | The target's routes out, open while a call's body runs. Defaults to none. |
| `roles[].runtime.target.egress.model` |  | The routes to the upstreams' models. A model route: one entry at least, each for an API in which the role's code writes model requests. Each model is in one entry alone for its API, and a request goes through the entry for its API that allows its model. |
| `roles[].runtime.target.egress.model[].api` | yes | The API that the requests are written in. |
| `roles[].runtime.target.egress.model[].api = "responses"` |  | Either: OpenAI's Responses API. |
| `roles[].runtime.target.egress.model[].api = "chat"` |  | Or: OpenAI's Chat Completions API, which most clients of a provider that speaks OpenAI's API write. |
| `roles[].runtime.target.egress.model[].api = "messages"` |  | Or: Anthropic's Messages API. |
| `roles[].runtime.target.egress.model[].api = "generate_content"` |  | Or: Google's Gemini API: its `generateContent` and `streamGenerateContent` methods. |
| `roles[].runtime.target.egress.model[].models` | yes | The models that requests may name. The models a route allows: at least one, each listed once. The name of a model the model provider serves: one word. |
| `roles[].runtime.target.egress.model[].request_headers` |  | The request headers that the route passes upstream as sent, besides the API's own: those a client's product adds to it. Any other request header stays behind. The name of an HTTP header that a model route's entry passes: at most 64 lowercase characters of an HTTP token ([RFC 9110](https://www.rfc-editor.org/rfc/rfc9110.html#section-5.6.2)). None names a header that carries a credential, picks an account, signs a request, frames a message or sets its coding, which the route passes for no workflow. The refusal covers each API's own headers and HTTP's framing; the headers that a gateway in front of a provider gives meaning to are the operator's to keep off, since no list here can name every gateway's. |
| `roles[].runtime.target.egress.model[].response_headers` |  | The response headers that the route passes back as the upstream sent them, besides the API's own. Any other response header stays behind. The name of an HTTP header that a model route's entry passes: at most 64 lowercase characters of an HTTP token ([RFC 9110](https://www.rfc-editor.org/rfc/rfc9110.html#section-5.6.2)). None names a header that carries a credential, picks an account, signs a request, frames a message or sets its coding, which the route passes for no workflow. The refusal covers each API's own headers and HTTP's framing; the headers that a gateway in front of a provider gives meaning to are the operator's to keep off, since no list here can name every gateway's. |
| `roles[].runtime.target.egress.model[].budget` |  | Absent, unbounded. The most that a role's model requests through one entry of its route may cost, over all the role's sandboxes, at the prices that the run's configuration gives each model's tokens. A run starts only if every kind of token of each model of the entry has a price. What is counted is the tokens that each response through the entry reported, priced once it has ended; one that reported none, or more input read from and written to the cache than input, adds nothing. Once the count reaches the budget, the route refuses each later request through the entry with a 400 that says that its budget is exhausted, and no other entry's. Requests in flight then are answered all the same, so the spend may pass the budget by what they cost. |
| `roles[].runtime.target.egress.model[].budget.microusd` | yes | Millionths of a US dollar, such as `15 * USD` for $15. |
| `roles[].runtime.target.sessions` |  | The body's session grants, with fresh quotas per call. A `per_call` sandbox's commands may also use them. A session that a target holds, written as an agent's grant of one is: `{"name": "box", "session": {…}}`. |
| `roles[].runtime.target.sessions[].name` | yes | Unique among the target's sessions. A name: at most 64 characters of a-z, 0-9, `_` and `-`, starting with a letter. |
| `roles[].runtime.target.sessions[].help` |  | The public description shown to this target when it queries its grants. |
| `roles[].runtime.target.sessions[].session` | yes | As an agent's grant of a session. The host's six functions over leases of `runner`, each lease a fresh instance of the role that runs the commands its holder sends, called as `<name>.open`, `.run`, `.put`, `.get`, `.status` and `.close`. A lease runs one command or transfer at a time, across all its containers, until the holder closes it, its time runs out, or the holder's work ends: the work phase, for the agent; its body, for a target's call. Its time runs from when its runner is ready until it ends. A target's limits are each call's: a call starts with all of them. |
| `roles[].runtime.target.sessions[].session.runner` | yes | The runner role that each lease starts afresh. Distinct agents may lease the same runner role. A target's session names a runner no other session names. An agent's runner, and each of its companions, has an image no target has. A name: at most 64 characters of a-z, 0-9, `_` and `-`, starting with a letter. |
| `roles[].runtime.target.sessions[].session.instances` | yes | The most leases open at once, each until its runner is gone. |
| `roles[].runtime.target.sessions[].session.instance_seconds` | yes | The most time each lease may last. |
| `roles[].runtime.target.sessions[].session.cumulative_seconds` |  | The most time the session's leases may last in all, each lease open at once counting. |
| `roles[].runtime.target.sessions[].session.commands` |  | The most commands the session's leases may run in all, each transfer of a tree to or from a lease's runner counting as one. |
| `roles[].runtime.target.sessions[].session.transfer_bytes` | yes | The most bytes of files each transfer may move, at most 1 GiB: a tree that holds more is refused as it is collected. |
| `roles[].runtime.runner` |  | Or: A runner, which runs the commands its lease's holder sends, in a fresh instance for each lease. Each command runs as the role's user, as an agent's `command` runs, with the holder's argument vector. |
| `roles[].runtime.runner.cwd` | yes | The directory each command starts in. An absolute path without empty, `.` or `..` components. |
| `roles[].runtime.runner.env` |  | Variables added to each command's environment, as an agent's `command.env` is. Environment entries, each name set once. An environment entry, written `NAME=value`. The name is a POSIX environment variable name, and the value holds no NUL byte. Defaults to none. |
| `roles[].runtime.runner.companions` |  | The containers that each of the runner's sandboxes holds beside its own, each named once among them. They share the sandbox's `needs` and its lifetime. Only a class that holds companions takes the runner, and it is refused, before any image is built, if they are more than its provider's sandbox holds for its needs. |
| `roles[].runtime.runner.companions[].name` | yes | How a command or a copy names its container. The name of a runner's companion, and its host name within the sandbox. It is a DNS label of at most 63 characters of a-z, 0-9 and `-`, which starts with a letter and ends with a letter or a digit. It is neither `main`, the name of the runner's own container, nor `localhost`. |
| `roles[].runtime.runner.companions[].image` | yes | An image that no target has, if an agent leases the runner. An image, by the digest of its manifest: `sha256:` and its 64 lowercase hexadecimal digits. |
| `roles[].runtime.runner.companions[].user` | yes | The user the companion's commands run as. |
| `roles[].runtime.runner.companions[].user.uid` | yes | The user's number. |
| `roles[].runtime.runner.companions[].user.gid` | yes | The group's number. |
| `roles[].runtime.runner.companions[].cwd` | yes | The directory each command starts in. An absolute path without empty, `.` or `..` components. |
| `roles[].runtime.runner.companions[].env` |  | Variables added to each command's environment, as an agent's `command.env` is. Environment entries, each name set once. An environment entry, written `NAME=value`. The name is a POSIX environment variable name, and the value holds no NUL byte. Defaults to none. |
| `final` | yes | The call that receives the outputs and returns the run's result. The body receives a fresh sandbox of `target` and every agent's output, by role, in declaration order. An output is a payload of zero or more bytes, or `None` if absent. The host starts the target, calls the body even if every output is `None`, and ends the target once the body returns. What it returns is the run's result: each of its entries is a value the run shows, in the order the body gives them. |
| `final.target` | yes | The target that the call starts, which no job function names. A name: at most 64 characters of a-z, 0-9, `_` and `-`, starting with a letter. |
| `final.body` | yes | The `def` that the call runs. |
| `final.keywords` |  | The keyword arguments that the call passes the body, by the keyword-only parameter each names; absent, none. |
| `final.payload_max_bytes` | yes | The most bytes of each agent's output, at most 64 MiB, since each arrives in an op. |
| `final.timeout_seconds` | yes | The call's timeout, counted from its target's start. |

<!-- endsnapshot -->

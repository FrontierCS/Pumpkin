# Writing workflows

A workflow sets out the roles, their grants, the work deadline, and the final call that receives the agents' outputs and returns the run's result. A task's entry file declares it with one `workflow()` call. This page is for task authors. It says how those parts fit together, and [the workflow language](language.md) covers their Starlark. [`examples/hello`](../examples/hello/task.star) is a complete workflow that needs no model.

[`ir.rs`](../crates/schema/src/ir.rs) and its [modules](../crates/schema/src/ir/) document each key, its bounds, and its default.

## Roles

Each role is a template for sandboxes: an image, a non-root user, and the resources each sandbox needs. Pumpkin uses those requirements to [place the role](providers.md#placing-a-run). Set `needs.memory_bytes` to a positive multiple of 1 MiB, such as `256 * MiB`. The `runtime` key determines what runs in the sandbox.

- An **agent** starts its command once. Its `grants` name the functions it can call, and its `egress` sets its [model route](models.md). Each agent ends when it exits, when its finalize grace ends, or at the shared work deadline (`deadline_seconds`), whichever comes first.
- A **target** runs commands sent by a call's body. Its `lifetime` key says which calls share a sandbox. The default, `per_call`, gives each call a fresh sandbox. A [work target](glossary.md#work-target), `work_phase`, keeps one sandbox for all of work. That sandbox serves one body at a time and keeps files between calls. Commands on a work target cannot make ops or model requests. A work target's processes can outlive a call, so Pumpkin could not tell which job made a request.
- A **runner** provides a fresh sandbox for each lease. Its holder can run commands and copy files, but the runner has no egress or grants. A runner may declare [companions](../crates/schema/src/ir.rs): containers beside its `main` container. Companions need a [Modal class](providers.md#the-modal-provider), since no other provider supports them. [`examples/companions`](../examples/companions/task.star) starts a service in each container.

A role's [assets](../crates/schema/src/ir/asset.rs) are pinned files mounted read-only in each sandbox's `main` container. All three [providers](providers.md) support assets.

A `trusted` role, such as `"trusted": {"secrets": ["token"]}`, shares the host's network and reads each named secret file from the machine's configuration at `/run/secrets/<name>`. Only local containerd with `[containerd.trusted]` places it, so give it only code you trust with the host's network. [Ralph](../examples/ralph/README.md) uses one for Claude Code's subscription login.

A role's image is built from its [recipe](glossary.md#recipe), a Dockerfile. Pin base images by digest, downloaded files by checksum, and Git repositories by full commit. Otherwise the image's tag, a digest of its inputs, would not name what the image holds. `pumpkin check` refuses other fetches but cannot see what a `RUN` command downloads. So download files in a `FROM scratch AS <name>` stage with an `ADD --checksum` for each, and read them with `RUN --mount=type=bind,from=<name>` or `COPY --from=<name>`.

Every sandbox has a [`/pumpkin` directory](../crates/schema/src/sandbox.rs). In it, `in/` holds the agent's standard input and `out/` holds files to collect in the record. Commands use `home/` as their `HOME`, and Pumpkin collects their output under `log/`.

## Grants

An agent calls a grant by name. A grant has a `name`, optional `help`, and one of `job`, `output`, or `session`. Pumpkin checks each call against the grant before running it.

- A **job function** accepts one call at a time and runs its body on a target. The reply gives the job number immediately. Use `sandboxctl status` for its state, remaining quota, and eventual return value. The agent has no direct access to the target.
- An **output grant** lets an agent save its output, finish work, or do both in one call. The command returns a receipt immediately.
- A **session** lets its holder open and close runner leases. Each lease runs one command or file transfer at a time across all its containers. To overlap other work, start a detached process from a command. Pumpkin doesn't time it or report its exit. On close, Pumpkin collects `main`'s `out/` and the log of a command still running in any container, but not a companion's `out/`.

A target's `sessions` key gives its body sessions too, with fresh quotas for each call. Commands in a `per_call` target can use them as well.

`pumpkin check` refuses a workflow that breaks any of these rules:

- A job function or the final call names every target, and a session names every runner, so no role goes unused.
- An agent names a `per_call` target in at most one of its job functions. Other agents can name that target too.
- The final call's target is a `per_call` target that no job function names, so the final call has its target to itself.
- An agent can name a runner in at most one session. Other agents can name the same runner.
- A target's session names a runner that no other session names.
- No target has the image of a runner that an agent leases, or of that runner's companions.

## Agent output

An agent's output is one payload for the final call. Pumpkin saves the bytes as they are and refuses payloads larger than the final call's `payload_max_bytes`. Each save replaces the agent's previous output. Editing the original file, printing to stdout, or leaving files in `/pumpkin/out/` has no effect on the saved bytes.

Give an agent `{"name": "final", "output": "submit"}` to support both commands below.

- `sandboxctl call final answer.tar` saves the file as the agent's output. The reply's `returned.state` is `stored`.
- `sandboxctl call final answer.tar --arg finalize=true` saves the file and locks the output in one call. The reply's `returned.state` is `accepted`. A refusal changes nothing.

For separate commands, use `{"name": "select", "output": "save"}` and `{"name": "finish", "output": "finish"}`. Neither accepts `--arg`. Run `sandboxctl call select answer.tar` to save, then `sandboxctl call finish` to lock the last saved output. Finishing without a prior save leaves the output absent. Saving without a file stores a zero-byte payload.

After locking, Pumpkin refuses further ops from that agent. The agent can wind down for `finalize_grace_seconds`, up to the work deadline. The final call receives the last saved payload even if the agent never locks it.

### Migrating a task

Remove the `now` body and its load. Keep the grant name and choose how the agent can save and lock its output.

| Previous behavior                         | New grant entry      | Agent change                                              |
| ----------------------------------------- | -------------------- | --------------------------------------------------------- |
| Save with an optional `finalize` argument | `"output": "submit"` | None                                                      |
| Save only                                 | `"output": "save"`   | Pass the file alone                                       |
| Lock the last saved output                | `"output": "finish"` | Omit the file                                             |
| Always save and lock                      | `"output": "submit"` | Pass `--arg finalize=true` on every call that should lock |

The last option also lets the agent save without locking. Move any custom computation to a job. Output grants return fixed receipts and use the final call's size limit. Update tools that read `sandboxctl ops` to look for `kind` equal to `output` and read its `mode`. If you pass `--sandboxd`, use the binary from the same build.

## The final call

The final call starts once every agent's work has ended and all work calls, leases, and sandboxes are gone. It runs on a fresh sandbox of its target. The body receives a dict of agent outputs keyed by role in declaration order. Each value is a `Payload`, or `None` if the agent never saved an output. The final call runs even if every value is `None`.

The dict the final body returns is the run's result, and Pumpkin shows its values in order. For example, [Hello](../examples/hello/task.star) returns `bytes` and `lines`. A failed final call leaves the run without a result.

## Bodies

Define each body as a top-level function in a file loaded by the entry file. Give the `body` field the function itself, as in `"body": count`. Pumpkin reads the caller's argument names, types and defaults from the function definition. If your task supplies a dict with `file` and `def`, load the function and pass it directly.

Calls use the sources that Pumpkin recorded and checked at startup, so editing a file during a run doesn't change what its calls run. Declare parameters in this order.

1. The sandbox handle, optionally annotated `Target`.
2. For a job, the caller's bytes, optionally annotated `Payload`. For the final call, leave this parameter unannotated. Pumpkin passes the dict of agent outputs as the second positional argument, as in [Hello's `final_call(target: Target, outputs)`](../examples/hello/final.star).
3. Any caller parameters, each annotated `str`, `int`, or `bool`. The caller passes each as `--arg <name>=<value>` to `sandboxctl call`, and Pumpkin reads it as its declared type before running the body. A final call has no caller parameters.
4. Any keyword-only parameters after `*`. A job function's or the final call's `keywords` supply them. Give these parameters JSON data. Functions, NaN and infinities are invalid, even inside a list or dict.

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

Agents, and commands in a `per_call` target that holds sessions, can make [ops](glossary.md#op) with `sandboxctl`, which comes first on `PATH`. Run `sandboxctl ops` to list the role's grants, help, limits, and parameters, including any runner companions. Use `sandboxctl ops --text` for shell usage. See `sandboxctl --help` for arguments and exit statuses, and [`sandbox::op`](../crates/schema/src/sandbox/op.rs) for reply fields.

![An agent calls a job function with sandboxctl. The driver checks the grant, replies with the job number, and runs the body on its target. The agent reads the result through sandboxctl status.](figures/call.svg)

## What `pumpkin check` cannot catch

`pumpkin check` validates role and grant references and checks each body's signature against its kind, but it does not run bodies. Their statements execute only during a call, so a misspelled method passes the check and fails the first call that reaches it.

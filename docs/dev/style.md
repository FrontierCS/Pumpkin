# Coding style

This guide is for anyone changing Pumpkin's Rust code.

## Types and ownership

Parse input into types that express what the rest of the program can rely on. See [Parse, don't validate](https://lexi-lambda.github.io/blog/2019/11/05/parse-don-t-validate/).

A controller's configuration has two optional fields, an address and an EC2 region. The parser turns them into one `Find`, which is an address or a region, and rejects both or neither, so no caller handles the impossible cases. [Controller parser](../../crates/pumpkin/src/config.rs)

Prefer exhaustive matches so the compiler identifies the callers affected by a new variant.

Decode only as much of a stored record as the caller's decision needs. `pumpkin reap` reads an ended run's state and sandbox IDs and not its verdict, so it still cleans up after a build whose verdict it cannot read. [Outcome reader](../../crates/runtime/src/record/ending.rs) · [Cleanup of an older record](../../crates/runtime/tests/it/reap.rs)

Name numbers by what they measure, with the unit last, as `cpu_millis` does, so a caller reads a value without looking up its scale. [Sandbox resource request](../../crates/schema/src/ir.rs)

Give each setting one home. Use a flag for a per-run choice and `pumpkin.toml` for machine configuration. Use environment variables for system locations such as `HOME`.

Keep secrets out of a child's arguments, which any process on the machine can read. Pass them in a file or on standard input. Use the environment, which only processes that may trace the child can read, only when the program takes the secret no other way. For example, an upstream's `key_file` names the file the driver reads its API key from. [Upstream configuration](../models.md#upstreams-and-prices)

## Changing state

When a caller expects one change, work out all its effects before applying the first. A now function that sets a submission, ends the agent's work, and then sets a submission again is refused for its last effect. The decision core checks the whole sequence before committing any of it, so the refused call changes nothing. [Now functions](../../crates/decision/src/call/now.rs) · [Decision tests](../../crates/decision/tests/it.rs)

## Limits and deadlines

Bound queues, buffers, reads, retries, recursion, and waits that a caller or stalled peer could otherwise grow indefinitely. Take the bound from the protocol or an established implementation. Give it a name where it is enforced. A loop intended to run forever returns `!`.

When a caller sets a deadline for an operation, pass it through every step. A fresh timeout at each step would let a slow step use its full allowance and leave the later waits theirs. The EC2 launch passes one `Deadline` through its steps, so time spent on one counts against the rest. [EC2 launch sequence](../../providers/ec2/src/launch.rs)

For a transfer that may take as long as it needs, bound the time spent waiting for progress, as a controller upload does. [Upload writer](../../crates/pumpkin/src/link/store.rs)

When bounding a remote operation, ask what the other side might have done by the time the caller gives up, and decide how cleanup can identify that work even if the reply never arrives. A `docker create` that the driver gives up on may still make a container, whose ID the driver never learns. So the create request labels the container with the run ID. The run's cleanup finds it by that label, or a later `pumpkin reap` does if the engine registers it after the run's last sweep. [Docker create](../../providers/docker/src/lib.rs) · [Runtime cleanup](../../crates/runtime/src/sandbox.rs)

## Errors and assertions

Handle reachable input, I/O, and permission errors at the boundary. Prefer a type or an exhaustive match that rules out an impossible case. If an `unreachable!` remains, trace its premise to the code that establishes it, and say in its message why only a bug reaches it.

When a comment describes an internal condition that must hold, first try to express it in a type. If a bug could still break that condition, check it with `assert!`, not `debug_assert!`, which release builds skip. Keep the reason for the constraint when a maintainer would otherwise have to guess it. [TigerStyle on assertions](https://github.com/tigerbeetle/tigerbeetle/blob/0aeb306561365e21b97775c729bfc439f6c16d72/docs/TIGER_STYLE.md#safety)

When constants depend on each other, check their relationship at compile time, as the image pruner's disk thresholds do. [Disk pruning](../../crates/engine/src/prune.rs)

Give an error its own type when the caller needs to distinguish outcomes. Report parse problems together so users can fix them in one pass. For an error that only needs displaying, a message usually suffices.

Describe what went wrong and what input would work. For example, `the program is empty: name one`. When reporting a failure from another operation, add context such as the affected path. Callers branch on typed errors, never on Pumpkin's wording.

On a reusable connection, decide what the peer will be doing when it receives an error. The upload client writes a group of files before it reads any reply, so the controller drains the group before it refuses one: otherwise each side could block writing to the other. [Upload handler](../../crates/pumpkin/src/serve.rs) · [Controller protocol tests](../../crates/pumpkin/tests/it/controller.rs)

## Code boundaries

Start with the nearest implementation and its tests. Extend an existing helper when it fits. Move a test helper into `crates/test-support` when a second crate needs it.

Place new code according to [the architecture guide](../architecture.md). Update the guide when you add, remove, or rename a crate or change a documented boundary. Prefer an interface that expresses the choices its callers need. If two consumers must agree on a rule, give the rule one owner. Keep provider-specific behavior inside the provider.

For a batch operation, decide what the caller needs when only part of the batch succeeds. A provider's `delete` attempts every sandbox, returns a reason for each deletion it could not confirm, and counts an absent sandbox as deleted, so the caller can retry. [Sandbox cleanup interface](../../crates/provider/src/lib.rs) · [Modal deletion](../../providers/modal/src/sandboxes.rs)

## Performance

Look for work that pays a fixed cost each time around a loop. A controller upload groups small files in one request, so they share a round trip. [Upload groups](../../crates/pumpkin/src/link/store.rs)

Before adding concurrency, ask what the caller is waiting for and what each worker costs. A controller upload opens another SSH connection, at the cost of a handshake, only when enough large files remain. [Upload scheduling](../../crates/pumpkin/src/controller/send/upload.rs)

## Contributor tools

Write contributor tooling in Rust under `cargo xtask`. Keep the task runner on one thread, so it holds no shared state and needs no locks. Submit independent child processes with `stdx::process::Runs`, which hands back each completion in turn, and use each completion to start work that depends on its result. Use another language when an external program, SDK, or task interface requires it.

In scripts and command examples, spell out options when the tool's help lists a long form.

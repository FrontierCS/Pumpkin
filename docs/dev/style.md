# Coding style

This guide is for anyone changing Pumpkin's Rust code. Each section states a principle and shows where Pumpkin's code follows it.

## Types and ownership

Parse input into types that express what the rest of the program can rely on. See [Parse, don't validate](https://lexi-lambda.github.io/blog/2019/11/05/parse-don-t-validate/).

A controller can have a fixed address, or Pumpkin can find it in an EC2 region. Both fields are optional in the configuration file. Keeping two `Option`s in the client would leave every caller with four cases, even though only two make sense.

The parser rejects configurations that give both an address and a region or give neither. It returns a controller whose `find` field holds either `Find::Address(address)` or `Find::Ec2 { region, interface }`. Only the EC2 case has a choice of public or private interface. The SSH client uses that distinction to keep separate host-key entries for a controller's public and private addresses. [Controller parser](../../crates/pumpkin/src/config.rs) · [SSH client](../../crates/pumpkin/src/controller.rs)

Prefer exhaustive matches so the compiler identifies the callers affected by a new variant.

Let the caller's decision determine how much of a stored record it needs to understand. `pumpkin wait` reads a run's verdict to report the result. For an ended run, `pumpkin reap` needs its state and the IDs of its sandboxes. Requiring `reap` to decode the verdict would leave sandboxes behind whenever an older build wrote a verdict the current build cannot read. [Outcome reader](../../crates/runtime/src/record/ending.rs) · [Cleanup of an older record](../../crates/runtime/tests/it/reap.rs)

Use one owner where possible. Introduce synchronization when callers need to share a value.

Name numbers by what they measure, with the unit last. A sandbox request for `cpu_millis: 500` asks for half a CPU. The unit belongs in the field name so every caller can read the request without looking up its scale. [Sandbox resource request](../../crates/schema/src/ir.rs)

Give each setting one home. Use a flag for a per-run choice and `pumpkin.toml` for machine configuration. Use environment variables for system locations such as `HOME`.

Keep secrets out of a child's arguments, which any process on the machine can read. Pass them in a file or on standard input. Use the environment, which only processes that may trace the child can read, only when the program takes the secret no other way. For example, an upstream's `key_file` names the file the driver reads its API key from. [Upstream configuration](../models.md#upstreams-and-prices)

## Changing state

When a caller expects one change, work out all its effects before applying the first. Consider an agent that calls `set_submission`, then `end_work`, then `set_submission` again in the same now function. The last effect is invalid because the agent has ended its work. Applying effects as they arrive would leave a submission recorded and the agent locked, even though Pumpkin refused the call. The decision core checks the sequence using local variables before committing the submission or ending work. [Now functions](../../crates/decision/src/call/now.rs) · [Decision tests](../../crates/decision/tests/it.rs)

## Limits and deadlines

Bound queues, buffers, reads, retries, recursion, and waits that a caller or stalled peer could otherwise grow indefinitely. Take the bound from the protocol or an established implementation. Give it a name where it is enforced. A loop intended to run forever returns `!`.

When a caller sets a deadline for an operation, pass it through every step. Starting an EC2 sandbox involves launching the instance, setting its shutdown timer, and waiting for EC2 to list it. A fresh timeout at each step would let a slow launch consume its full allowance and still leave two more waits. Passing the same `Deadline` makes time spent launching count against the time left. A step may also cap its own wait, as the wait for EC2's listing does. It still ends by the shared deadline. [EC2 launch sequence](../../providers/ec2/src/launch.rs)

For a transfer that may take as long as it needs, bound the time spent waiting for progress. A large controller upload can keep going while the connection accepts bytes. If it stops accepting bytes, the sender times out. [Upload writer](../../crates/pumpkin/src/link/store.rs)

When bounding a remote operation, ask what the other side might have done by the time the caller gives up. Decide how cleanup can identify that work even if the reply never arrives.

Consider a driver waiting for `docker create`. At the deadline it can stop the `docker` process. The engine may still finish creating the container after `docker` exits. In that case the driver has a failed request and no container ID to delete.

Pumpkin labels the container with the run ID in the create request. When creation fails, the runtime remembers which provider to check. After work drains, it asks that provider for the run's sandboxes and deletes those it finds. If the engine registers the container after the run's last sweep, a later `pumpkin reap` can find it by the same label. [Docker create](../../providers/docker/src/lib.rs) · [Runtime cleanup](../../crates/runtime/src/sandbox.rs)

## Errors and assertions

Handle reachable input, I/O, and permission errors at the boundary. Prefer a type or an exhaustive match that rules out an impossible case. If `unreachable!()` remains, trace its premise to the code that establishes it. Document the invariant when that connection is unclear.

When a comment describes an internal condition that must hold, first try to express it in a type. If a bug could still break that condition, check it with `assert!` where it matters. Keep the reason for the constraint when a maintainer would otherwise have to guess it. [TigerStyle on assertions](https://github.com/tigerbeetle/tigerbeetle/blob/0aeb306561365e21b97775c729bfc439f6c16d72/docs/TIGER_STYLE.md#safety)

When constants depend on each other, check their relationship at compile time. The image pruner starts above one disk threshold and tries to get usage down to a lower one. It needs room to prune before Pumpkin refuses new builds. The assertion `LOW_PERCENT < HIGH_PERCENT && HIGH_PERCENT < REFUSED_PERCENT` keeps that order whenever a threshold changes. [Disk pruning](../../crates/engine/src/prune.rs)

Give an error its own type when the caller needs to distinguish outcomes. Report parse problems together so users can fix them in one pass. For an error that only needs displaying, a message usually suffices.

Describe what went wrong and what input would work. For example, `the program is empty: name one`. When reporting a failure from another operation, add context such as the affected path. Callers branch on typed errors, never on Pumpkin's wording.

On a reusable connection, decide what the peer will be doing when it receives an error. The upload client writes a group of files before it reads any replies. If the controller stops reading and tries to send a refusal immediately, each side can block writing to the other. The controller drains the rest of the group before sending its replies. The next request then starts at a frame boundary. [Upload handler](../../crates/pumpkin/src/serve.rs) · [Controller protocol tests](../../crates/pumpkin/tests/it/controller.rs)

## Code boundaries

Start with the nearest implementation and its tests. Extend an existing helper when it fits. Move a test helper into `crates/test-support` when a second crate needs it.

Place new code according to [the architecture guide](../architecture.md). Update the guide when you add, remove, or rename a crate or change a documented boundary. Prefer an interface that expresses the choices its callers need. If two consumers must agree on a rule, give the rule one owner. Keep provider-specific behavior inside the provider.

For a batch operation, decide what the caller needs when only part of the batch succeeds. A provider's `delete` takes a run and a slice of sandbox IDs. If one deletion fails, the provider still attempts the others. If the provider loses the reply, a sandbox may already be gone. It returns a reason for each ID whose deletion it could not confirm. The caller can retry those IDs because deleting an absent sandbox counts as success. [Sandbox cleanup interface](../../crates/provider/src/lib.rs) · [Modal deletion](../../providers/modal/src/sandboxes.rs)

## Performance

Look for work that pays a fixed cost each time around a loop. A controller upload can spend a round trip acknowledging each file. The client groups small files in one request so they share that round trip. [Upload groups](../../crates/pumpkin/src/link/store.rs)

Before adding concurrency, ask what the caller is waiting for and what each worker costs. A controller job waits for its last file. Opening extra SSH connections for a small upload costs another handshake. When enough large files remain, the client opens extra connections and sends the largest remaining transfers first. That keeps a large file from waiting until the other connections have run out of work. [Upload scheduling](../../crates/pumpkin/src/controller/send/upload.rs)

## Contributor tools

Write contributor tooling in Rust under `cargo xtask`. Keep the task runner on one thread, so it holds no shared state and needs no locks. Submit independent child processes with `stdx::process::Runs`, which hands back each completion in turn, and use each completion to start work that depends on its result. Use another language when an external program, SDK, or task interface requires it.

In scripts and command examples, spell out options when the tool's help lists a long form.

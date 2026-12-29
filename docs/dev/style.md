# Coding style

This guide is for anyone changing Pumpkin's Rust code. The [writing guide](writing.md) covers its comments and names. Where this guide is silent, follow [Google's Rust style guide](https://google.github.io/styleguide/rustguide.html), except its rules for Chromium alone. Where the two differ, follow this guide: Pumpkin's public enums stay exhaustive, so the compiler finds the callers a new variant affects. Existing code that breaks either guide is no precedent.

## Types and ownership

Parse input into types that express what the rest of the program can rely on. See [Parse, don't validate](https://lexi-lambda.github.io/blog/2019/11/05/parse-don-t-validate/).

A controller's configuration names it under the key of how the client finds it: `aws` with a region, or `ssh` with an address. serde refuses both or neither, and a Modal part beside an address has no key to go under, so no caller handles the impossible cases. [Controller table](../../src/app/config/src/lib.rs)

Prefer exhaustive matches, so the compiler finds the callers a new variant affects.

Prefer an enum to a `bool` parameter whose meaning a call site doesn't show. `copy(true)` says nothing, and `copy(Overwrite::Replace)` says what it does.

Prefer borrowing to cloning, and one owner to `Rc` or `Arc`. Share ownership only when the code that avoids it is much harder to follow.

Define a trait for code that is generic over it or takes it as `dyn`, test doubles included. Methods of one type belong in its `impl`, not in a trait of their own.

Return a small private struct rather than a multi-value tuple when callers may stop needing one of its parts, so `rustc`'s `dead_code` lint flags unused fields instead of hiding them behind `_`.

Decode only as much of a stored record as the caller's decision needs. `pumpkin reap` reads an ended run's state and sandbox IDs but not its verdict, so it still cleans up after a build whose verdict it cannot read. [Outcome reader](../../src/app/runtime/src/record/ending.rs) · [Cleanup of an older record](../../src/app/runtime/tests/it/reap.rs)

Name numbers by what they measure, with the unit last, as in `cpu_millis`. A caller then reads a value without looking up its scale. [Sandbox resource request](../../src/app/schema/src/ir.rs)

Give each setting one home. Use a flag for a per-run choice and `pumpkin.toml` for machine configuration. Read an environment variable only if the world outside Pumpkin defines it, such as `HOME`.

Pass nothing between Pumpkin's own processes by an environment variable, which each of their children would inherit. Name the few variables that a child needs, and set one only for another's program that takes the value no other way. [Commands and their environments](../../src/libs/process/src/command.rs)

Keep secrets out of a child's arguments, which any process on the machine can read. Pass them in a file or on standard input. Use the environment only when the program takes the secret no other way. Only processes that may trace the child can read its environment. For example, an upstream's `key_file` names the file the driver reads its API key from. [Upstream configuration](../models.md#upstreams-and-prices)

## Changing state

Sync a file only when a later reader trusts it without a check. After a machine crash, a reap must read the files that name a run's sandboxes, so the runtime syncs those files and their directories. A crash may cut short the rest of the record, and its readers allow for that. [Record durability](../../src/app/runtime/src/record.rs)

When a caller expects one change, check every part before applying the first. An agent can replace and lock its output in one call. If the new payload is too large or the `finalize` argument is invalid, the previous output must stay in place and the agent must still be able to submit. [Decision tests](../../src/app/decision/tests/it.rs)

## Limits and deadlines

Bound queues, buffers, reads, retries, recursion, and waits that a caller or stalled peer could otherwise grow without limit. Take the bound from the protocol or an established implementation. Name it where it is enforced. A loop meant to run forever returns `!`.

When a caller sets a deadline for an operation, pass it through every step. With a fresh timeout at each step, a slow step could use its full allowance, and the later waits would get theirs. The EC2 launch passes one `Deadline` through its steps, so time spent on one counts against the rest. [EC2 launch sequence](../../src/providers/ec2/src/launch.rs)

For a transfer that may take as long as it needs, bound the time spent waiting for progress. A controller upload does this. [Upload writer](../../src/app/controller/src/link.rs)

When bounding a remote operation, ask what the other side might have done by the time the caller gives up. Decide how cleanup can identify that work even if the reply never arrives. A container creation RPC that the driver gives up on may still make a container, and the driver never learns its ID. So the create request labels the container with the run ID. The run's cleanup finds it by that label. If containerd registers it after the run's last sweep, a later `pumpkin reap` finds it. [Containerd create](../../src/providers/containerd-provider/src/lib.rs) · [Runtime cleanup](../../src/app/runtime/src/sandbox.rs)

## Errors and assertions

Handle reachable input, I/O, and permission errors at the boundary. Prefer a type or an exhaustive match that rules out an impossible case. If an `unreachable!` remains, trace its premise to the code that establishes it, and say in its message why only a bug reaches it.

When a comment describes an internal condition that must hold, first try to express it in a type. If a bug could still break that condition, check it with `assert!`, not `debug_assert!`, which release builds skip. Never assert on what the program read, such as a file, a reply or an older record: that is input, and the boundary handles it as an error. Keep the reason for the constraint when a maintainer would otherwise have to guess it. [TigerStyle on assertions](https://github.com/tigerbeetle/tigerbeetle/blob/0aeb306561365e21b97775c729bfc439f6c16d72/docs/TIGER_STYLE.md#safety)

When constants depend on each other, check their relationship at compile time. The image pruner does this for its disk thresholds. [Disk pruning](../../src/app/engine/src/prune.rs)

Give an error its own type when the caller needs to distinguish outcomes. Report parse problems together so users can fix them in one pass. For an error that only needs displaying, return a `String`, and add context such as a path with `stdx::Context`.

Describe what went wrong and what input would work. For example, `the program is empty: name one`. When reporting a failure from another operation, add context such as the affected path. Callers branch on typed errors, never on Pumpkin's wording.

On a reusable connection, decide what the peer will be doing when it receives an error. The upload client writes a group of files before it reads any reply, so the controller drains the group before it refuses one. Otherwise each side could block writing to the other. [Upload handler](../../src/app/controller-host/src/serve.rs) · [Controller protocol tests](../../src/app/pumpkin/tests/it/controller.rs)

## Code boundaries

Put a decision where it can be tested on plain values, and leave reading and writing at the edges. The controller's prune reads its directories, then asks `retention` what to remove, given the values it saw and the time. [Prune decisions](../../src/app/retention/src/lib.rs)

When a caller already knows which case it is in, let it branch, rather than passing a flag down for the callee to test. Push loops the other way, into a function that takes the whole batch.

Start with private items. Use `pub` for what callers need. These are the only two visibilities. Sibling modules can share a private item in their common parent. A private module can share its `pub` items within the crate and let the parent re-export selected items.

A public method on an exported type is visible to other crates even if its `impl` sits in a private module. Put the method where its callers can use it privately, or make it a function in a private module.

Design each public operation for its callers. When two public operations of the same API share part of their implementation, put that part in a private helper. Otherwise one operation tends to grow options that only the other needs. Separate APIs can use each other even when they live in one module.

If callers could write the same shortcut with the public API alone, implement it that way. For example, `placed.startup(role)` is short for `placed.placement(role).startup`.

Start with the nearest implementation and its tests. Extend an existing helper when it fits. Move a test helper into `src/tools/test-support` when a second crate needs it.

Prefer a clean break to a bridge that keeps an old interface working. Interfaces inside one build, such as those between crates or between a client and the controller it installs its build on, change freely. A workflow or configuration file may break when the [review guide](review.md) shows its authors how to migrate. A run's record must stay readable by later builds, as the run's IR reader shows with older forms. [Older IR forms](../../src/app/runtime/src/record/log/roles.rs)

Delete the code, docs and tests that a change makes obsolete, in that same change.

Place new code according to [the architecture guide](architecture.md). Update the guide when you change a documented boundary. Prefer an interface that expresses the choices its callers need. If two consumers must agree on a rule, give the rule one owner. Keep provider-specific behavior inside the provider.

At OS and kernel boundaries, rely on documented contracts and non-mutating operations rather than mutating shared descriptor state or coding around kernel-specific quirks.

After deleting a variant, branch, or helper, trace surviving callers and callees until nothing remains to collapse: parameters where every caller passes the same value, tuple return elements every caller discards, visibility wider than the item's callers need, and sibling helpers that now repeat the same work.

For a batch operation, decide what the caller needs when only part of the batch succeeds. A provider's `delete` attempts every sandbox, returns a reason for each deletion it could not confirm, and counts an absent sandbox as deleted, so the caller can retry. [Sandbox cleanup interface](../../src/app/provider/src/lib.rs) · [Modal deletion](../../src/providers/modal/src/sandboxes.rs)

## Performance

Look for work that pays a fixed cost each time around a loop. A controller upload groups small files in one request, so they share a round trip. [Upload groups](../../src/app/controller/src/send/upload.rs)

Before adding concurrency, ask what the caller is waiting for and what each worker costs. A controller upload opens another SSH connection, which costs a handshake, only when enough large files remain. [Upload scheduling](../../src/app/controller/src/send/upload.rs)

## Contributor tools

Write contributor tooling in Rust under `cargo xtask`, as plain steps. Use another language when an external program, SDK, or task interface requires it. Add a check only for a mistake that happened, or plainly will, and that the compiler, Clippy and a reviewer miss.

In scripts and command examples, spell out options when the tool's help lists a long form.

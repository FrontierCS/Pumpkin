---
name: integrate-pumpkin-provider
description: Add, port or review a Pumpkin resource provider that allocates sandboxes. Use when adapting an existing provider or carrier to the execution driver, including cleanup after crashes. Excludes model routes and task harnesses.
---

# Integrate a Pumpkin resource provider

Read `lib.rs` and `values.rs` in the target checkout’s `crates/provider/src/` first. Compare the incoming branch's contract and follow a real call from `crates/pumpkin/src/run.rs` to creation and from `reaping.rs` back to deletion. Preserve the provider's actual isolation, placement, network, quota and lifetime guarantees. Identify any missing guarantee before changing the shared interface.

## Choose by how the sandbox connects

Check the carrier on **both ends**, including how it binds the peer to a single sandbox before the session starts. Keep the provider's existing carrier and binary packaging if they fit. If the branches put the same responsibility in different places, follow the target's ownership boundary.

- **Local socket.** Follow `providers/containerd/src/plan.rs`. `Meeting::Local` uses `operation::Prepare` and `operation::Plan`. Yield readiness and absolute deadlines. Checkpoint a locally chosen ID before dispatch. Continue a cancelled operation until required cleanup or protection finishes.
- **Sandbox dials a private gateway.** Follow `providers/ec2/src/launch.rs`. `Meeting::Private` uses `command::Service<PrivateDial, (Created, Admits)>`. Keep admission fast and deterministic.
- **Gateway dials a listening sandbox.** Follow `providers/modal/src/sandboxes.rs` and `helper.rs`. `Meeting::Listen` uses `command::Service<ListenDials, Listened>`. Supply `Some(&publisher)` for `companions` only if the provider supports companion images. Return a relay exactly when the launch includes companions.

A host and port in `Endpoint` cannot describe a WebSocket upgrade. For a new transport trace `crates/runtime/src/execution/linux/{cloud,tunnel}.rs`, `crates/carrier` and the matching `sandboxd` entry point through the whole session. Establish where framing terminates and how the peer is authenticated. Agree on any missing transport boundary before extending the protocol. Keep SDK rules out of shared gateway logic.

## Port the effects

Keep setup, reservation and publication on `Provider`. Move a blocking cloud `Creator::create` to a resumable command job. The driver owns the process, sockets, timers and journal. A helper may call a blocking SDK.

Use `command::call` for a single external command without a claim, `command::locate` for repeated lookup under one deadline, and `command::ready` for an immediate result. Implement `Job` for every launch and for operations with several commands.

1. Build the launch request in `Service::start`. The first `Step::Run` must launch. Do discovery before this job. Use `Time::create_by` for startup and enforce `Create::hard_end` independently of driver survival. Use the supplied clock and absolute deadlines throughout.
2. Resume each dispatched `Run` or `Setup` exactly once with its output, including failure. Other steps resume with `None`. `Sleep` takes an absolute time. Yield one `Step::Claim(id)` as soon as an ID is known, before another command or a terminal error, even if the endpoint is unusable. `Created.id` must equal the claimed ID. Finish shutdown safeguards with `Run` before using `Step::Setup` for admission. After a failed claim or cancellation the driver skips setup or interrupts it, including retry waits.
3. Tag the request by run and unique launch name. Yield `Step::Unsent` only when the first command exits successfully with a typed reply proving it never attempted the create call. On resumption return `Step::Done(Err(reason))`. Never infer this from error text or an SDK failure during creation. Recover a lost reply through `Operations::locate` without launching again. An empty listing, a timeout or acceptance of a delete request alone cannot prove release.
4. For startup, `List::Ended(ids)` needs positive evidence that a watched sandbox ended. For cleanup, `List::Inventory` lists all visible sandboxes the run still needs to release. Listings can lag a launch, so cleanup also checks recorded IDs.
5. Check ownership before console reads and deletion. Try every ID and report exactly the failures. Preserve evidence until release is confirmed. Reopen the same account, region, workspace or namespace using nonsecret identity in `Ready::report`. For cloud cleanup reuse `command::reaper` to implement `Sweep` on a fresh connection.

For queued launches trace both paths in `crates/runtime/src/sandbox/sweep.rs`. Whether the ID came from `Claim` or `locate`, cleanup must be able to release the sandbox by that ID. Use a ticket as the ID only if it remains sufficient to find and release every resulting resource after a restart. Otherwise identify the lifecycle gap before implementing the port.

## Wire and verify

Follow the closest provider through its manifest, `crates/pumpkin/src/{config,run,reaping}.rs`, placement policy, image and sandboxd delivery, and the stored report. Check controller settings and packaging where the integration touches them. Keep local checks offline and isolate Linux dependencies behind live features. Pass explicit local `--config` and `--runs` paths for development runs.

Start with `providers/modal/tests/it/commands.rs` for a lost reply and a broken tunnel. Exercise a fresh reap where the first lookup is empty and a later lookup finds the sandbox. Check ownership refusal, cancellation racing allocation and a second reap after deletion. Run the affected package tests and `cargo xtask ci`. Check portability when shared interfaces change.

A new provider does not have to implement `provider::Simulated`. If adding a peer, feed the same jobs scripted replies and virtual time. Check independent resource inventory and fault reachability. See `docs/dev/testing.md`. Report which guarantees were exercised locally and which still need authorized live evidence.

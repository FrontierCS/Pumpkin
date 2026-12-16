# Records and the page

Every run has a record: a directory that the run's driver writes as the run goes. No sandbox can alter it. `pumpkin wait`, `pumpkin ls`, and the page that `pumpkin view` serves read only the record, so they agree about a run wherever it ran. This page is for the operator: it says where to look in a record, what the page shows, and how spend is counted.

A local run's record is `.pumpkin/runs/<id>/`, unless `--runs` names another directory. Once a controller run ends, `pumpkin wait` copies its record to `.pumpkin/runs/<name>/<id>/`, where `<name>` is the controller's name. `pumpkin wait` and `pumpkin run --wait` print the record's path when the run ends. As in [running workflows](running.md), `pumpkin` stands for the launcher or a checkout's `.pumpkin/bin/pumpkin`.

## What a record holds

| To see                                                                         | Read                                              |
| ------------------------------------------------------------------------------ | ------------------------------------------------- |
| how the run ended, its result, usage, and cost                                 | `outcome.json`                                    |
| every event of the run, in order, and the driver's actions                     | `log.jsonl`                                       |
| what the driver printed after the start, such as why a sandbox failed to start | `driver.log`                                      |
| the workflow as it ran, and where each role was placed                         | `ir.json`, `provider.json`                        |
| the arguments that started the run, and the Pumpkin build that ran it          | `record.json`                                     |
| the text of each file that evaluating the task read                            | `sources/`                                        |
| each agent's command output and what it left in its `out/`                     | `agents/<role>/log/`, `agents/<role>/out/`        |
| each call's command output, the files its body got, and its target's output    | `jobs/<n>/log/`, `jobs/<n>/got/`, `jobs/<n>/out/` |
| a [work target](glossary.md#work-target)'s log and output                      | `shared/<role>/log/`, `shared/<role>/out/`        |
| each lease's runner output                                                     | `leases/<n>/log/`, `leases/<n>/out/`              |
| each payload, including saved agent outputs, by its SHA-256                    | `payloads/<digest>`                               |
| each model request and response                                                | `model/`                                          |
| the launch, assigned ID or deletion of a sandbox                               | `sandboxes.jsonl`                                 |
| the last staged ownership update                                               | `sandboxes.next`                                  |
| the sandboxes a reap deleted                                                   | `reaps.jsonl`                                     |

From a record directory, these `jq` queries select sandbox startup and asset publication events:

```sh
jq --compact-output 'select(.event.kind == "sandbox_created" or .event.kind == "sandbox_met")' log.jsonl
jq --compact-output 'select(.event.kind == "container_met")' log.jsonl
jq --compact-output 'select(.event.kind == "asset_published")' log.jsonl
```

The driver locks `driver.pid` and records ownership in `sandboxes.jsonl`. A cloud launch first records its name, then its assigned ID. Containerd records which operation could still create a resource. A missing reply or an empty listing alone cannot prove that a sandbox is gone.

Each nonblank line pairs a checksum with an update. For each `slot`, the last `receipt` replaces earlier ones. A null receipt withdraws a request known never to have started. A pending receipt carries the operation the provider must confirm, even when its value is null. For a created sandbox, `delete.state` records the result of a deletion attempt. The journal checksum covers the run ID, byte offset and padded update.

The driver tries to delete each allocation once. A failed deletion can leave the sandbox running, even if a later listing omits its ID. Before deleting a sandbox found only in a listing, Pumpkin records its provider and ID in a fresh `listed/<offset>` slot. Check the journal and run `pumpkin reap` to try again.

If a reap cannot save a slot, it leaves the sandbox alone and tries to save its provider and ID under `unrecorded_sandboxes` in `outcome.json`. Cleanup stays pending. After fixing the write error, run `pumpkin reap` again. It checks `unrecorded_checksum` against the run ID and the full list of providers and sandbox IDs. It then moves these IDs into the journal before trying to delete them, even if they no longer appear in the listing.

Configured providers can share an inventory. The same ID can also name different allocations in two regions. Pumpkin keeps explicit claims separate by provider name. If another provider lists an ID the driver has already handled, the driver records that sighting separately for an operator. It does the same when several providers list an ID that no claim identifies. Verify the accounts and regions before reaping. The next reap checks each recorded provider separately.

A reap records confirmed removals in `reaps.jsonl`. Each checksum covers the run ID, provider, sandbox ID, removal time and ownership slots. A receipt clears only the created sandboxes in those slots. A provider may reuse an ID for a later launch.

Older removal receipts without `slots` remain in the record. They cannot clear a claim, so a copy that relies on them stays unsettled and the controller keeps its record. A reap waits to retry those IDs until it has resolved all uncertain launches. Run `pumpkin reap` to confirm deletion again, then `pumpkin wait` to refresh the copy.

Keep the directory name, journal and `sandboxes.next` intact. A reap can repair an interrupted append from the synced update in `sandboxes.next` only if it can verify the entire reconstructed journal. Use a matching Pumpkin build for recovery. This build reads `pumpkin.record/v2` only.

On a controller that also runs older Pumpkin builds, resolve pending cleanup promptly. Once more than 14 days have passed since the run's owner last copied the record, an older job can prune the controller's copy even if the new journal still lists an unresolved launch.

To retry cleanup, keep the recorded provider available. `pumpkin reap` reads `provider.json`. For cloud providers it also reads the configuration at the run's `--config` path or the default location. If the provider kind or identity check fails, restore the original settings and credentials before retrying.

- Containerd uses the recorded socket and namespace. Keep the original daemon at that address.
- EC2 checks the AWS account, region and scheduler group.
- Modal checks the workspace name and the recorded environment's name and ID. A change to the profile's default environment does not redirect cleanup. For older records that name only the workspace, set the profile to the original environment before reaping. Pumpkin cannot verify which environment those runs used.

## Reading the outcome

A finished `outcome.json` has `state: "finished"`. Its `agents` array lists every agent in declaration order. Each entry names the role and the reason its work ended. If the agent never saved an output, `output` is `null`. Otherwise, `output.payload.digest` identifies the saved bytes, `output.payload.size` gives their count (zero for an empty output), and `output.finalized` says whether the agent locked the output.

The `verdict` records the final call. If its `kind` is `returned`, the result holds the values in the order the final body returned them. If it is `no_result`, `failure` records a timeout or an error and its reason. A failed run instead records `state: "failed"` and a reason, and an interrupted run records `state: "interrupted"` and the signal.

The driver publishes `outcome.json` with `cleanup` set to `pending` before it deletes the final sandbox. It can then add usage, driver measurements and a cleanup error. It cannot change the verdict or agent results. While the driver holds the lock, `pumpkin wait` keeps following a pending result. If cleanup is still pending when the driver exits, `wait` reports the verdict and exits with status 1.

If the driver exits without an outcome, a reap marks the run failed with `cleanup` set to `pending`, even if the log contains the final call's return. Cleanup stays pending until a reap successfully sweeps every recorded provider, even when the journal lists no sandboxes. A successful reap preserves any `cleanup_error` from the driver. It never reruns the workflow.

`pumpkin wait --outcome` prints the whole outcome. After the README's [Hello run](../README.md#start), set `run_id` to the ID it printed, and show the verdict from the Pumpkin checkout:

```sh
./pumpkin wait --runs .pumpkin/runs --outcome "${run_id:?set run_id to the Hello run ID}" | jq '.verdict'
```

<!-- snapshot: hello-outcome -->

<!-- prettier-ignore -->
```json
{
  "kind": "returned",
  "result": {
    "values": [
      {
        "name": "bytes",
        "value": 6
      },
      {
        "name": "lines",
        "value": 1
      }
    ]
  }
}
```

<!-- endsnapshot -->

`pumpkin ls`, the `pumpkin wait` summary, and the page shorten long results and failure reasons. The log keeps each call's return value or failure reason in full.

`usage` lists sandbox counts and lifetimes by provider and class, and model request and token counts. Run duration and sandbox lifetimes are strings in nanoseconds. A work target's sandbox counts once across all its calls. If a sweep deletes a sandbox whose role is unknown, `usage.unplaced_sandbox` marks the cost as partial. That sandbox counts toward no class's count, time, or price.

If a log write fails, the run stops and still attempts cleanup. When `usage.incomplete_log` is true, the totals cover only the events Pumpkin could record and read.

`driver` reports the driver's CPU time, the CPU time of children it waited for, and its peak resident memory in bytes. For a controller run, `job` gives the systemd unit and its cgroup CPU time, peak memory and peak task count. CPU times are nanoseconds encoded as strings. A measurement the driver could not read is `null`. The `pumpkin wait` summary gives the same figures on its `driver:` line. An outcome written by a reap for a lost run has neither `usage` nor `driver`. These fields may also be absent if the driver stopped just after publishing the verdict.

The log names each agent caller by its role index (`agent-<n>`), and numbers jobs and leases across the run. Each call keeps its command output and the files its body got under `jobs/<n>/`, even on a work target. The `start_final_call` action lists the agent outputs by role.

For each call, the log keeps:

- the op and its reply, and the call's start
- each `put`, with its path and the payload's digest
- each `run`, with its argv and how it ended
- each `get`, with its path and the digest of what it got
- what the body returned, or why it failed

## Model exchanges

`model/<n>.request` keeps the body as it went upstream, or as the caller sent it if the route refused it. `model/<n>.response` holds the bytes the upstream sent, even if the route then refused the caller. If the route refused before any upstream bytes arrived, the response file holds that refusal.

Conversation items and repeated fields, such as tool definitions, are stored once by digest under `model/items/`. If the driver cannot store an item separately, it keeps the whole request body instead. The route records the names of the headers it dropped, but not their values, so the model provider key stays out of the record.

If the driver cannot confirm that it saved an exchange, the run log notes the failure. The `kept` field of `model_answered` lists the files and byte counts the recorder confirmed. Reported usage still counts toward the budget.

## The page

Run `pumpkin view` and open the printed address to browse local or controller records. Open a run to see its summary, sandbox timeline, connections, and log, which follows a live run.

Hover over the start of a sandbox's lane to inspect its startup timings. These cover the wait for creation, the provider's creation phases, the wait to meet the gateway, and setup. For a sandbox with companions, the timeline shows how many containers met, the first and slowest meeting times, and any missing containers.

Each caller's model trace groups requests into threads. Each step shows what the caller added and what the model answered.

The page listens on `127.0.0.1`, accepts only local host names, and requires the token in its address. So no other machine, user, or site can read the runs through it. But the record's directory is made with mode `0755` less the umask, so other users of the machine may read it. Cancel is the page's only action that changes a run. For a local record it runs `pumpkin cancel --runs <dir> <run>`, and for a controller run `pumpkin cancel --controller <name> <run>`. The page displays the command's reply.

## Spend

Cost combines sandbox lifetimes at each class's hourly rate and reported tokens at the model prices recorded at startup. `pumpkin ls` shows the total. The `pumpkin wait` summary includes tokens and spend for each budget. A cost without a price is unknown, never zero. So `ls` shows `-` for a run where nothing has a price, such as one on the local containerd provider. A trailing `+` marks a partial total, such as one that leaves out an unpriced class.

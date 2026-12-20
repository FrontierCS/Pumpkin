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
| each payload, including saved agent outputs, by its SHA-256                    | `payloads/<hex digits>`                           |
| each model request and response                                                | `model/`                                          |
| the sandboxes a reap deleted                                                   | `reaps.jsonl`                                     |

From a record directory, these `jq` queries select sandbox startup and asset publication events:

```sh
jq --compact-output 'select(.event.kind == "sandbox_created" or .event.kind == "sandbox_met")' log.jsonl
jq --compact-output 'select(.event.kind == "container_met")' log.jsonl
jq --compact-output 'select(.event.kind == "asset_published")' log.jsonl
```

If the driver exits without writing `outcome.json`, the run is lost, and a later reap writes a failed outcome for it.

## File formats

- `record.json`, written first, holds `record_version`, which a Pumpkin build refuses if it isn't its own; `args`: `--runs` and `--config` with their absolute paths, each `--arg`, and the entry's absolute path; and, if it names the build that made it, `pumpkin`, `{"version", "commit"}`, with the commit `{"hash", "date"}` or `null`.
- `driver.pid` is locked while the driver lives, and holds its process ID.
- `provider.json`, written before the log, holds `providers`, each with its `report` and `classes` (`startup_seconds`, and `usd_per_hour` if priced); `roles`, each with its `provider` and `class`; and `routes`, if it keeps them, each role's entries (`api`, `upstream`, the upstream's `idle_read_timeout_seconds` unless it is the writing build's default, and `models`, each with its `upstream_name` and `usd_per_mtok` if priced).
- The directory of each sandbox that the run created, among `agents/<role>/`, `shared/<role>/`, `jobs/<n>/` and `leases/<n>/`, holds a `sandbox.json`: `provider`, `id`, `gpus` once known, and `delete.state`, `deleted` or `failed`, once tried.
- `outcome.json`'s `state` is `finished`, with what [Reading the outcome](#reading-the-outcome) says, `failed`, with a `reason`, or `interrupted`, with a `signal`. Unlike a reap's of a lost run, the driver's adds `usage`, if the run began its log, and `driver`, what the driver used.
- `sockets/` is where private sandboxes meet the gateway, which a reap removes.

`log.jsonl` is one JSON object a line, appended as the run goes and never changed; a line counts once its newline is there. A line has `seq`, its number from 0, and `at_ns`, when it was written, which never decreases; and then either `note`, a sentence for the operator, or `event`, an object whose `kind` names it, with `observed_ns`, when it happened, and `actions`, what the runtime did about it, in order. A thread that observed an event hands it over to be written, so its `observed_ns` may be before an earlier line's `at_ns`. An event that the runtime tells and the core never decided, such as a sandbox's create or delete, has no actions. It has an `observed_ns` only if the runtime timed it. The first line is `run_started`, observed at 0.

Every `..._ns` is a string of decimal digits, a count of nanoseconds, or `null` where there is none, as for a command without a timeout or a CPU time that the driver couldn't read. Most are times since the run started. Durations are `timeout_ns`, and a phase's or an `asset_published`'s `took_ns`. The `unix_ns` of `run_started` is a time since the Unix epoch, by the driving machine's clock. The largest unsigned 64-bit integer stands for anything longer. Grants appear by name, ops, leases and jobs by number, except a status request's `job`, the string the agent sent, payloads by size and digest, and a `caller` or `holder` as `agent-<role index>` or `job-<n>`. A crash of the machine may cut a lost run's log short.

## Reading the outcome

A finished `outcome.json` has `state: "finished"`. Its `agents` array lists every agent in declaration order. Each entry names the role and the reason its work ended. If the agent never saved an output, `output` is `null`. Otherwise, `output.payload.digest` identifies the saved bytes, `output.payload.size` gives their count (zero for an empty output), and `output.finalized` says whether the agent locked the output.

The `verdict` records the final call. If its `kind` is `returned`, the result holds the values in the order the final body returned them. If it is `no_result`, `failure` records a timeout or an error and its reason. A failed run instead records `state: "failed"` and a reason, and an interrupted run records `state: "interrupted"` and the signal.

After the README's [Hello run](../README.md#start), set `run_id` to the ID it printed, and show the verdict from the Pumpkin checkout:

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

`usage` lists sandbox counts and lifetimes by provider and class, and model request and token counts. Run duration and sandbox lifetimes are strings in nanoseconds. A work target's sandbox counts once across all its calls. If cleanup deletes a sandbox whose role is unknown, `usage.unplaced_sandbox` marks the cost as partial. That sandbox counts toward no class's count, time, or price.

If a log write fails, the run stops and still attempts cleanup. Check each `sandbox.json` for its deletion status. When `usage.incomplete_log` is true, the totals cover only the events Pumpkin could record and read.

`driver` gives what the driver used: its CPU time, `cpu_ns`, that of the children it waited for, `children_cpu_ns`, and its peak resident memory, `peak_memory_bytes`. A controller's job adds `driver.job`: its systemd `unit`, and the `cpu_ns`, `peak_memory_bytes` and `peak_tasks_count` of the unit's cgroup. CPU times are nanoseconds as strings, and a figure the driver couldn't read is `null`. The `pumpkin wait` summary gives the same figures on its `driver:` line. An outcome that a reap wrote for a lost run has neither `usage` nor `driver`.

The log names each agent caller by its role index (`agent-<n>`), and numbers jobs and leases across the run. Each call keeps its command output and the files its body got under `jobs/<n>/`, even on a work target. The `start_final_call` action lists the agent outputs by role.

For each call, the log keeps:

- the op and its reply, and the call's start
- each `put`, with its path and the payload's digest
- each `run`, with its argv and how it ended
- each `get`, with its path and the digest of what it got
- what the body returned, or why it failed

## Model exchanges

`model/<n>.request` keeps the body as it went upstream, or as the caller sent it if the route refused it, with its conversation items and repeated fields replaced by their digests. `model/<n>.response` holds the bytes the upstream sent, even if the route then refused the caller. If the route refused before any upstream bytes arrived, the response file holds that refusal.

Conversation items and repeated fields, such as tool definitions, are stored once by digest under `model/items/`. The route records the names of the headers it dropped, but not their values, so the model provider key stays out of the record.

## The page

Open the address that `pumpkin view` prints, which holds the token that the page needs. It lists the runs newest first, as `ls` does. Open a run to see its summary, sandbox timeline, connections, and log, which follows a live run. The page changes a run only by a cancel, which runs `pumpkin cancel`.

Hover over the start of a sandbox's lane to inspect its startup timings. These cover the wait for creation, the provider's creation phases, the wait to meet the gateway, and setup. For a sandbox with companions, the timeline shows how many containers met, the first and slowest meeting times, and any missing containers.

Each caller's model trace groups requests into threads. Each step shows what the caller added and what the model answered.

The record's directory is made with mode `0755` less the umask, so other users of the machine may read it.

## Spend

Cost combines sandbox lifetimes at each class's hourly rate and reported tokens at the model prices recorded at startup. `pumpkin ls` shows the total. A cost without a price is unknown, never zero. So `ls` shows `-` for a run where nothing has a price, such as one on the local containerd provider. A trailing `+` marks a partial total, such as one that leaves out an unpriced class.

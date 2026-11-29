# Records and the page

Every run has a record: a directory that the run's driver writes as the run goes and that no sandbox can reach. `pumpkin wait`, `pumpkin ls`, and the page that `pumpkin view` serves read only the record, so they agree about a run wherever it ran. This page is for the operator: it says where to look in a record, what the page shows, and how spend is counted.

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
| each payload, including each submission, by its SHA-256                        | `payloads/<digest>`                               |
| each model request and response                                                | `model/`                                          |
| the sandboxes a reap deleted                                                   | `reaps.jsonl`                                     |

From a record directory, these `jq` queries select sandbox startup and asset publication events:

```sh
jq --compact-output 'select(.event.kind == "sandbox_created" or .event.kind == "sandbox_met")' log.jsonl
jq --compact-output 'select(.event.kind == "container_met")' log.jsonl
jq --compact-output 'select(.event.kind == "asset_published")' log.jsonl
```

The [record module](../crates/runtime/src/record.rs) describes each file's fields. A live driver holds the lock on `driver.pid`. If the driver exits without writing `outcome.json`, the run is lost, and a later reap writes a failed outcome for it.

## Reading the outcome

A finished `outcome.json` has `state: "finished"`. Its `agents` array lists every agent in declaration order. Each entry names the role, the reason its work ended, and its submission. A submission gives the submitted payload's digest and byte size and whether the agent finalized it. A role that submitted nothing has a JSON `null` submission. An empty file has a digest and a size of zero.

The `verdict` records the final call. If its `kind` is `returned`, the result holds the values in the order the final body returned them. If it is `no_result`, `failure` records a timeout or an error and its reason. A failed run instead records `state: "failed"` and a reason, and an interrupted run records `state: "interrupted"` and the signal.

`pumpkin wait --outcome` prints the whole outcome. After the [quickstart](../README.md#quickstart)'s Hello run, set `run_id` to the ID it printed, and show the verdict from the Pumpkin checkout:

```sh
.pumpkin/bin/pumpkin wait --runs .pumpkin/runs --outcome "${run_id:?set run_id to the Hello run ID}" | jq '.verdict'
```

<!-- snapshot: hello-outcome -->

<!-- prettier-ignore -->
```json
{
  "kind": "returned",
  "result": {
    "values": [
      {
        "name": "score",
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

The other views shorten what they show. A `pumpkin ls` row shows a result's numbers, booleans, and one-line strings as far as the row has room. The page and the `pumpkin wait` summary shorten long results and failure reasons, and the page shortens other long strings too. The log keeps each call's return value or failure reason in full.

`usage` lists sandbox counts and lifetimes by provider and class, and model request and token counts. Run duration and sandbox lifetimes are strings in nanoseconds. A work target's sandbox counts once across all its calls. If a sweep deletes a sandbox whose role is unknown, `usage.unplaced_sandbox` marks the cost as partial. That sandbox counts toward no class's count, time, or price.

`driver` reports the driver's CPU time, the CPU time of children it waited for, and its peak resident memory in bytes. A controller job adds `job`: its systemd unit, and the unit's cgroup CPU time, peak memory, and peak task count. CPU times are nanoseconds encoded as strings, and a measurement the driver could not read is `null`. The `pumpkin wait` summary gives the same figures on its `driver:` line. An outcome that a reap wrote for a lost run has neither `usage` nor `driver`.

The log names each agent caller by its role index (`agent-<n>`), and numbers jobs and leases across the run. Each call keeps its command output and the files its body read under `jobs/<n>/`, even on a work target. The `start_final_call` action lists, by role, the submission that the final call receives for each agent.

For each call, the log keeps:

- the op and its reply, and the call's start
- each `put`, with its path and the payload's digest
- each `run`, with its argv and how it ended
- each `get`, with its path and the digest of what it got
- what the body returned, or why it failed

## Model exchanges

`model/<n>.request` keeps the body as it went upstream, or as the caller sent it if the route refused it. `model/<n>.response` holds the bytes the upstream sent, even if the route then refused the caller. If the route refused before any upstream bytes arrived, the response file holds that refusal.

Conversation items and repeated fields, such as tool definitions, are stored once by digest under `model/items/`. The route records the names of the headers it dropped, but not their values, so the model provider key stays out of the record.

## The page

Run `pumpkin view` and open the printed address to browse local or controller records. The page lists runs newest first with their `pumpkin ls` summaries. Open a run to see its summary, sandbox timeline, connections, and log. The log follows a live run.

Hover over the start of a sandbox's lane to inspect its startup timings. These cover the wait for creation, the provider's creation phases, the wait to meet the gateway, and setup. For a sandbox with companions, the timeline shows how many containers met, the first and slowest meeting times, and any missing containers.

Each caller's model trace groups requests into threads. Each step shows what the caller added and what the model answered.

By default the page follows the browser's color scheme. The browser remembers a choice made in the header. Append `&scheme=light`, `&scheme=dark`, or `&scheme=system` after the token to override it for that address.

The page listens on `127.0.0.1`, accepts only local host names, and requires the token in its address. So no other machine, user, or site can read the runs through it. The record itself is another matter: its directory is made with mode `0755` less the umask, so other users of the machine may read it. Cancel is its only action that changes a run. For a local record it runs `pumpkin cancel --runs <dir> <run>`, and for a controller run `pumpkin cancel --controller <name> <run>`. The page displays the command's reply.

## Spend

Cost combines sandbox lifetimes at each class's hourly rate and reported tokens at the model prices recorded at startup. `pumpkin ls` shows the total. The `pumpkin wait` summary includes tokens and spend for each budget. A cost without a price is unknown, never zero. So `ls` shows `-` for a run of which nothing has a price, such as one on the local Docker engine, and a trailing `+` marks a partial total, such as one that leaves out an unpriced class.

# Records and the page

Every run has a record: a directory that the run's driver writes as the run goes. No sandbox can alter it. `pumpkin wait`, `pumpkin ls`, and the page that `pumpkin view` serves read only the record, so they agree about a run wherever it ran. This page is for the operator: it says where to look in a record, what the page shows, and how spend is counted.

A local run's record is `.pumpkin/runs/<id>/`, unless `--runs` names another directory. A controller run's copy, which [its member makes](providers.md#following-controller-runs), is `.pumpkin/runs/<name>/<id>/`, where `<name>` is the controller's name. `pumpkin wait` and `pumpkin run --wait` print the record's path when the run ends. As in [running workflows](running.md), `pumpkin` stands for the launcher or a checkout's `.pumpkin/bin/pumpkin`.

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

- `record.json`, written first, holds `record_version`, which a Pumpkin build refuses if it isn't its own, the arguments that run the task again, and the build that made the record.
- `driver.pid` is locked while the driver lives, and holds its process ID.
- `provider.json`, written before the log, holds the providers and classes the run uses, each role's placement, and the model routes with the prices in effect.
- The directory of each sandbox that the run created, among `agents/<role>/`, `shared/<role>/`, `jobs/<n>/` and `leases/<n>/`, holds a `sandbox.json` that names the sandbox and says whether its deletion was confirmed.
- `sockets/` is where private sandboxes meet the gateway, which a reap removes.

`log.jsonl` is one JSON object a line, appended as the run goes and never changed; a line counts once its newline is there. A line is either a `note`, a sentence for the operator, or an `event`, whose `kind` names it, with the `actions` that the runtime took on it, in order. A line's `at_ns` never decreases, but an event's `observed_ns` may be before an earlier line's `at_ns`, because a thread that observed it hands it over to be written.

Every `..._ns` is a string of decimal digits, a count of nanoseconds, or `null` where there is none. Most are times since the run started. Strings keep every digit, which a JSON number would round. A crash of the machine may cut a lost run's log short.

## Reading the outcome

A finished `outcome.json` has `state: "finished"`. Its `agents` array lists every agent in declaration order. Each entry names the role and the reason its work ended. If the agent never saved an output, `output` is `null`. Otherwise, `output.payload.digest` identifies the saved bytes, `output.payload.size` gives their count (zero for an empty output), and `output.finalized` says whether the agent locked the output.

The `verdict` records the final call. If its `kind` is `returned`, the result holds the values in the order the final body returned them. If it is `no_result`, `failure` records a timeout or an error and its reason. A run that did not finish records `state: "failed"` with a reason, or `state: "interrupted"` with the signal.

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

`usage` lists sandbox counts and lifetimes by provider and class, and model request and token counts. A work target's sandbox counts once across all its calls. If cleanup deletes a sandbox whose role is unknown, `usage.unplaced_sandbox` marks the cost as partial. That sandbox counts toward no class's count, time, or price.

If a log write fails, the run stops and still attempts cleanup. Check each `sandbox.json` for its deletion status. When `usage.incomplete_log` is true, the totals cover only the events Pumpkin could record and read.

`driver` gives what the driver used: its CPU time, that of the children it waited for, and its peak memory. A controller's job adds what its systemd unit used. A figure the driver couldn't read is `null`. An outcome that a reap wrote for a lost run has neither `usage` nor `driver`.

For each call, the log keeps what the body did on its target, step by step, and what it returned or why it failed.

## Model exchanges

`model/<n>.request` keeps the request body with its conversation items and repeated fields, such as tool definitions, replaced by their digests, and stores each of those once under `model/items/`. `model/<n>.response` holds the bytes the upstream sent, even if the route then refused the caller. If the route refused before any upstream bytes arrived, the response file holds that refusal.

The route records the names of the headers it dropped, but not their values, so the model provider key stays out of the record.

## The page

Open the address that `pumpkin view` prints, which holds the token that the page needs. The page changes a run only by a cancel, which runs `pumpkin cancel`.

Other users of the machine may read a record, so keep secrets out of a task's files and arguments.

## Spend

Cost combines sandbox lifetimes at each class's hourly rate and reported tokens at the model prices recorded at startup. `pumpkin ls` shows the total. A cost without a price is unknown, never zero. So `ls` shows `-` for a run where nothing has a price. A trailing `+` marks a partial total, such as one that leaves out an unpriced class.

# Native hypergraph benchmark

Five Codex agents, `alice`, `bob`, `carol`, `dan`, and `eve`, write C++ programs that compute exact hypergraph core numbers. Each works in a private Git checkout and can send messages on a shared board, train on two feedback graphs, and submit a patch archive. The final call times each submission, and the team's score is the best of them. For a quick scripted run, use the [small team example](../team/README.md).

## Run the team

You need:

- `pumpkin`, built from the checkout root with `cargo xtask build`, as in the [quickstart](../../README.md#quickstart);
- an [upstream configuration](../../docs/models.md#upstreams-and-prices) that serves a Responses API model supporting Codex's native tools, whose name you set as `MODEL`;
- providers with room for the sandboxes below;
- `python3` and the `zstd` command, to run the checker, `verify.py`.

During work, the five agents need 8 vCPUs and 32 GiB each at once. Each agent's training call in progress adds a runner of 8 vCPUs and 4 GiB. A local Docker engine reserves whole cores for all of the run's sandboxes at the start and refuses the run on a machine with fewer cores than they need. So run it on providers whose classes fit an 8-vCPU, 32 GiB sandbox, such as EC2's.

| Workflow setting                                    | Value                                                      |
| --------------------------------------------------- | ---------------------------------------------------------- |
| Work deadline                                       | 90 min                                                     |
| `board`, `train_judge` (per sandbox)                | 0.5 vCPU, 256 MiB                                          |
| `train_worker`, `judge` (per sandbox)               | 8 vCPU, 4 GiB                                              |
| `alice`, `bob`, `carol`, `dan`, `eve` (per sandbox) | 8 vCPU, 32 GiB                                             |
| `train` per agent                                   | 100 calls, up to 1840 s and 256 KiB per call, 5400 s total |
| Final call                                          | Up to 9200 s, after work ends                              |

The command below sets no model spending limit. To give each agent a $5 model budget, configure model prices and add `--arg budget_microusd=5000000` to `check` and `run`. A budget covers model tokens only. Your provider bills the sandboxes separately, at its own rates, for as long as they run. That can be all 90 minutes of work, then up to 9200 s of the final call.

These commands follow a local run. For a run on a controller, leave `--runs .pumpkin/runs` out of `wait`, and first set the shell variable `records` to `.pumpkin/runs/<controller-name>`, where `pumpkin` keeps copies of that controller's records. Then run these commands from the checkout root:

```sh
task=examples/hypergraph-benchmark/task.star
.pumpkin/bin/pumpkin check "$task" --arg "model=${MODEL:?set MODEL}" &&
team=$(.pumpkin/bin/pumpkin run "$task" --arg "model=$MODEL") &&
.pumpkin/bin/pumpkin wait --runs .pumpkin/runs --outcome "$team" &&
python3 examples/hypergraph-benchmark/verify.py "${records:-.pumpkin/runs}/$team"
```

The checker verifies the submitted bytes, the final call's verdict and timer samples, the board messages, and the sandbox deletion receipts. It prints a JSON summary with the team's `best` score, its `winners`, and each role's score and status. Scores vary from run to run, even with the same model.

## How the final call scores

The final call's target, `judge`, compiles each submission, checks every core number, and times the correct executions. A role's score comes from the median parallel time across the final workloads, as the task statement's [scoring rules](base/repo/README.md#scoring) give it. A role that submitted nothing has no score.

The team's score is the highest role score, and every role that reaches it is a winner. If evaluating any role ends in an error, the team result is incomplete and has no score. The record keeps each submission's digest and, for each evaluated role, the evaluation's JSON and evidence archive.

Beating the reference, Ligra's own `HyperKCore-Efficient.C`, is a separate result that leaves the score unchanged. It requires passing the parallel and one-thread comparisons on every final workload. So a one-thread execution that fails keeps the role's score but rules out beating the reference.

The task statement, starter stub, edit scope, evaluator, and the benchmark's verifier are adapted from a public benchmark under [CC BY 4.0](https://creativecommons.org/licenses/by/4.0/). The image builds use a pinned revision of Julian Shun's MIT-licensed [Ligra framework](https://github.com/jshun/ligra/tree/8763202ef09ebf8c5f7d7787cf72f3ca55efbe4c). Ligra supplies the starter tree, the `HyperKCore-Efficient.C` reference, and the `randHypergraph` workload generator. The `judge` image's build checks every [workload](base/repo/README.md#workload) by its SHA-256 digest.

## Replay the submissions

The replay compiles and times a finished run's submissions again in a fresh `judge` sandbox of 8 vCPUs and 4 GiB, without model calls. It needs the run's record and `team` set to its ID, as above.

`prepare.py` checks the digests and lengths of the run's submissions and copies them to `examples/benchmark-replay/`, replacing an earlier replay's. Git ignores this directory, but the replay's `judge` image is built with it. Prepare and run the replay with:

```sh
python3 examples/hypergraph-benchmark/replay/prepare.py "${records:-.pumpkin/runs}/${team:?set team to the run ID}" &&
.pumpkin/bin/pumpkin check examples/hypergraph-benchmark/replay/task.star &&
.pumpkin/bin/pumpkin run examples/hypergraph-benchmark/replay/task.star --wait --outcome
```

The verdict lists each role's original and replay scores and names the replay's winners. `outcomes_reproduced` is true when every role keeps its status and the same roles earn a nonzero score. Fresh timings can change the ranking.

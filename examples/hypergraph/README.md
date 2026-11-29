# Hypergraph core numbers

One Codex agent computes a core number for every vertex in [graph.json](graph.json), can score two drafts with its `eval` grant, and submits its answer. A _k_-core is a set of vertices in which every vertex has at least _k_ incident hyperedges lying wholly inside the set. A vertex's core number is the largest _k_ for which a _k_-core contains it. Duplicate hyperedges count separately. Four vertices sharing just one hyperedge have core number one, and an isolated vertex has core number zero.

## Run Codex

You need:

- `pumpkin`, built from the checkout root with `cargo xtask build`, as in the [quickstart](../../README.md#quickstart);
- an [upstream configuration](../../docs/models.md#upstreams-and-prices) that serves a Responses API model supporting Codex's native tools, whose name you set as `MODEL`;
- `python3`, to run the checker, `verify.py`.

These commands follow a local run, and the checker reads its record from `.pumpkin/runs`. For a run on a controller, leave `--runs .pumpkin/runs` out of `wait`, and first set the shell variable `records` to `.pumpkin/runs/<controller-name>`, where `pumpkin` keeps copies of that controller's records. Then run these commands from the checkout root:

```sh
task=examples/hypergraph/task.star
.pumpkin/bin/pumpkin check "$task" --arg "model=${MODEL:?set MODEL to the configured model name}" &&
codex=$(.pumpkin/bin/pumpkin run "$task" --arg "model=$MODEL") &&
.pumpkin/bin/pumpkin wait --runs .pumpkin/runs "$codex" &&
python3 examples/hypergraph/verify.py "${records:-.pumpkin/runs}/$codex"
```

The checker ends with one line in this form, where the score is 1 only for the exact vector:

```text
<id>: score=<0 or 1>, <n> model requests, sandboxes deleted (<count> on <provider>/<class>, ...), Pumpkin <commit>
```

Compare the commit and the providers it reports with the build and providers you intended to run.

To set a $0.50 model budget, configure model prices and add `--arg budget_microusd=500000` to `check` and `run`. An admitted request can take spending past that amount, as [model budgets](../../docs/models.md#a-budget) explain.

## How it works

| Workflow setting                   | Value                                  |
| ---------------------------------- | -------------------------------------- |
| Work deadline                      | 5 min                                  |
| `evaluator`, `judge` (per sandbox) | 0.5 vCPU, 256 MiB                      |
| `agent` (per sandbox)              | 1 vCPU, 1 GiB                          |
| `eval` per agent                   | 2 calls, up to 30 s and 1 KiB per call |
| Vertices in `graph.json`           | 12                                     |

Each `eval` call and the final call enumerate vertex subsets in a fresh sandbox, and only the exact vector earns a point. The checker requires a successful model response with output tokens and a finalized submission of one integer per vertex. It also checks the score and that every sandbox was deleted.

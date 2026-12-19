# Hypergraph core numbers

One Codex agent computes a core number for every vertex in [graph.json](graph.json), can score two drafts with its `eval` grant, and submits its answer. A _k_-core is a set of vertices in which every vertex has at least _k_ incident hyperedges lying wholly inside the set. A vertex's core number is the largest _k_ for which a _k_-core contains it. Duplicate hyperedges count separately. Four vertices sharing just one hyperedge have core number one, and an isolated vertex has core number zero.

## Run Codex

Give a Responses API model that supports Codex's native tools, from a configuration with its upstream, as [the examples' guide](../README.md) says:

```sh
./pumpkin run examples/hypergraph/task.star --config ~/.config/pumpkin/examples.toml --arg model=model-a --wait
```

The run ends with `score=1` only for the exact vector.

To set a $0.50 model budget, configure model prices and add `--arg budget_microusd=500000`. An admitted request can take spending past that amount, as [model budgets](../../docs/models.md#a-budget) explain.

## How it works

| Workflow setting                   | Value                                  |
| ---------------------------------- | -------------------------------------- |
| Work deadline                      | 5 min                                  |
| `evaluator`, `judge` (per sandbox) | 0.5 vCPU, 256 MiB                      |
| `agent` (per sandbox)              | 1 vCPU, 1 GiB                          |
| `eval` per agent                   | 2 calls, up to 30 s and 1 KiB per call |
| Vertices in `graph.json`           | 12                                     |

Each `eval` call and the final call enumerate vertex subsets in a fresh sandbox, and only the exact vector earns a point.

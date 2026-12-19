# Pumpkin examples

These tasks show Pumpkin's features. Start with Hello, which the README's [Start](../README.md#start) runs on local containerd and BuildKit. Each row names a task's entry file and what it needs beyond BuildKit to build its images.

| Entry file                                     | Workflow                                                                                                                                           | Needs                                                     |
| ---------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------- |
| [hello/task.star](hello/task.star)             | A shell agent calls the `count` job and submits a greeting. The final call counts its bytes and lines.                                             | Nothing more                                              |
| [codex/task.star](codex/task.star)             | Codex writes a greeting with the model named by `--arg model=<name>`. The final call counts its bytes.                                             | A model                                                   |
| [claude_code/task.star](claude_code/task.star) | Claude Code writes a greeting in the same way.                                                                                                     | A Messages API model                                      |
| [pi/task.star](pi/task.star)                   | Pi writes a greeting in the same way.                                                                                                              | A Chat Completions model                                  |
| [qwen_code/task.star](qwen_code/task.star)     | Qwen Code writes a greeting in the same way.                                                                                                       | A Chat Completions model                                  |
| [zcode/task.star](zcode/task.star)             | ZCode writes a greeting in the same way.                                                                                                           | A Chat Completions model                                  |
| [agy/task.star](agy/task.star)                 | agy writes a greeting in the same way.                                                                                                             | A Gemini API model that [agy](harness/agy/agy.star) names |
| [hypergraph/task.star](hypergraph/task.star)   | Codex finds the core numbers of a hypergraph and can score two drafts before it submits.                                                           | A model                                                   |
| [team/task.star](team/task.star)               | Two scripted agents exchange a test graph on a shared board and submit C++ programs.                                                               | Nothing more                                              |
| [team/codex.star](team/codex.star)             | Two Codex agents write C++ hypergraph solvers and cross-check a case on the shared board.                                                          | A model                                                   |
| [assets/task.star](assets/task.star)           | In two leases, the final call checks a runner's assets by SHA-256 digest and checks that writes to them fail. A passing run returns `held=3 of=3`. | Containerd or Modal                                       |
| [companions/task.star](companions/task.star)   | The final call checks users, name resolution, and network isolation between a runner's containers, and times their round trips.                    | Modal                                                     |

Run the commands from the root of a Pumpkin checkout after building `pumpkin` with `cargo xtask build`. Or use `./pumpkin` from the README's [Start](../README.md#start) in place of `.pumpkin/bin/pumpkin`. They use the [machine's configuration](../docs/running.md#the-machines-configuration), which must name a provider that supports what the task needs. The commands below omit `--config`. Either add `--config examples/containerd.toml` to `check` and `run`, as the Start does for `run`, or copy that [example containerd configuration](containerd.toml) to `~/.config/pumpkin/pumpkin.toml`, which replaces any configuration already there. Only the containerd and Modal providers support [assets](../docs/workflows.md#roles), and only Modal supports companions. Local runs keep their records in `.pumpkin/runs`. The `wait` commands in the guides below pass it to `--runs`, so they never [act on a controller](../docs/running.md#following-and-listing-runs).

The Codex tasks load [their adapter](harness/codex/codex.star) from this repository. See [Harnesses](../docs/models.md#harnesses) to use an adapter in your own task.

For a task that uses a model, add an [upstream](../docs/models.md#upstreams-and-prices) to the configuration. Then set `MODEL` to a Responses API model that supports Codex's native tools:

```sh
.pumpkin/bin/pumpkin check examples/codex/task.star --arg "model=${MODEL:?set MODEL}" &&
.pumpkin/bin/pumpkin run examples/codex/task.star --arg "model=$MODEL" --wait
```

Model spending is uncapped unless you set a budget. For example, `--arg budget_microusd=500000` gives each agent a $0.50 model budget, which requires the model's prices in the configuration.

The [hypergraph](hypergraph/README.md) and [team](team/README.md) guides give their run commands and a checker that verifies each run's record.

# Pumpkin examples

These tasks show Pumpkin's features. Start with Hello, which the README's [Start](../README.md#start) runs on local containerd and BuildKit. Each row names a task's entry file and what it needs beyond BuildKit to build its images.

| Entry file                                     | Workflow                                                                                                                                           | Needs                                                     |
| ---------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------- |
| [hello/task.star](hello/task.star)             | A shell agent calls the `count` job and submits a greeting. The final call counts its bytes and lines.                                             | Nothing more                                              |
| [codex/task.star](codex/task.star)             | Codex writes a greeting with the model named by `--arg model=<name>`. The final call counts its bytes.                                             | A Responses API model                                     |
| [claude_code/task.star](claude_code/task.star) | Claude Code writes a greeting in the same way.                                                                                                     | A Messages API model                                      |
| [pi/task.star](pi/task.star)                   | Pi writes a greeting in the same way.                                                                                                              | A Chat Completions model                                  |
| [qwen_code/task.star](qwen_code/task.star)     | Qwen Code writes a greeting in the same way.                                                                                                       | A Chat Completions model                                  |
| [zcode/task.star](zcode/task.star)             | ZCode writes a greeting in the same way.                                                                                                           | A Chat Completions model                                  |
| [agy/task.star](agy/task.star)                 | agy writes a greeting in the same way.                                                                                                             | A Gemini API model that [agy](harness/agy/agy.star) names |
| [hypergraph/task.star](hypergraph/task.star)   | Codex finds the core numbers of a hypergraph and can score two drafts before it submits.                                                           | A Responses API model                                     |
| [team/task.star](team/task.star)               | Two scripted agents exchange a test graph on a shared board and submit C++ programs.                                                               | Nothing more                                              |
| [team/codex.star](team/codex.star)             | Two Codex agents write C++ hypergraph solvers and cross-check a case on the shared board.                                                          | A Responses API model                                     |
| [assets/task.star](assets/task.star)           | In two leases, the final call checks a runner's assets by SHA-256 digest and checks that writes to them fail. A passing run returns `held=3 of=3`. | Containerd or Modal                                       |
| [companions/task.star](companions/task.star)   | The final call checks users, name resolution, and network isolation between a runner's containers, and times their round trips.                    | Modal                                                     |

Run the commands from a directory that holds these examples in `examples/`: a Pumpkin checkout, or a task repository with a copy of them from the release's [install](../docs/running.md#installing). There, `./pumpkin` is the launcher that the Start or [Installing](../docs/running.md#installing) downloads. In a checkout built with `cargo xtask build`, use `.pumpkin/bin/pumpkin` in its place. Each command names its [configuration](../docs/running.md#the-machines-configuration) with `--config`, so that it never [acts on a controller](../docs/running.md#following-and-listing-runs) that your default configuration names. The [example containerd configuration](containerd.toml) runs tasks on local containerd and BuildKit. Only the containerd and Modal providers support [assets](../docs/workflows.md#roles), and only Modal supports companions.

```sh
./pumpkin run examples/team/task.star --config examples/containerd.toml --wait
```

For a task that uses a model, copy `examples/containerd.toml` to `~/.config/pumpkin/examples.toml` and add an [upstream](../docs/models.md#upstreams-and-prices) that serves the model. Its `key_file` names the file that holds the upstream's key, below the configuration's directory:

```toml
[upstreams.gateway]
url = "https://gateway.example/v1"
key_file = "gateway-key"

[[upstreams.gateway.models]]
name = "model-a"
upstream_name = "provider/model-a"
```

Then name the model with `--arg model`. For Codex, give a Responses API model that supports Codex's native tools:

```sh
./pumpkin run examples/codex/task.star --config ~/.config/pumpkin/examples.toml --arg model=model-a --wait
```

Model spending is uncapped unless you set a budget. For example, `--arg budget_microusd=500000` gives each agent of a task that loads [budget.star](budget.star) a $0.50 model budget, which requires the model's prices in the configuration.

To copy a task into a task repository of your own, copy its directory, `PUMPKIN.star`, `budget.star` if the task loads it, and the [harness adapters](../docs/models.md#harnesses) it loads.

# Pumpkin examples

These tasks show Pumpkin's features. Start with Hello, which the README's [Start](../../README.md#start) runs on local containerd and BuildKit. Each row names a task's entry file and what it needs beyond BuildKit to run.

<!-- snapshot: examples -->

<!-- prettier-ignore -->
| Entry file | Workflow | Needs |
| --- | --- | --- |
| [agy/task.star](agy/task.star) | agy writes a greeting with the model named by `--arg model=<name>`. The final call counts the submitted bytes. | A Gemini API model that [agy](harness/agy/agy.star) names |
| [assets/task.star](assets/task.star) | Check SHA-256 digests and refused writes across two runner leases, without a model. | Containerd or Modal |
| [claude_code/task.star](claude_code/task.star) | Claude Code writes a greeting with the model named by `--arg model=<name>`. The final call counts the submitted bytes. | A Messages API model |
| [codex/task.star](codex/task.star) | Codex writes a greeting with the model named by `--arg model=<name>`. The final call counts the submitted bytes. | A Responses API model |
| [companions/task.star](companions/task.star) | Check container users, name resolution and network isolation, and time round trips between a runner and its companions without a model. | Modal |
| [hello/task.star](hello/task.star) | A shell agent calls the `count` job and submits a greeting. The final call counts its bytes and lines. | Nothing more |
| [hypergraph/task.star](hypergraph/task.star) | Find the core numbers of a hypergraph, with Codex on a named model. | A Responses API model |
| [pi/task.star](pi/task.star) | Pi writes a greeting with the model named by `--arg model=<name>`. The final call counts the submitted bytes. | A Chat Completions model |
| [qwen_code/task.star](qwen_code/task.star) | Qwen Code writes a greeting with the model named by `--arg model=<name>`. The final call counts the submitted bytes. | A Chat Completions model |
| [team/task.star](team/task.star) | Two scripted agents test and submit C++ programs for hypergraph core numbers. | Nothing more |
| [team/codex.star](team/codex.star) | Two Codex agents write C++ hypergraph solvers and cross-check a case on the shared board. | A Responses API model |
| [zcode/task.star](zcode/task.star) | ZCode writes a greeting with the model named by `--arg model=<name>`. The final call counts the submitted bytes. | A Chat Completions model |

<!-- endsnapshot -->

Run these commands beside the [launcher](../running.md#installing). Use `./pumpkin examples` to list the examples and `./pumpkin examples --path` to find their directory. Each command names a [configuration](../running.md#the-machines-configuration) explicitly so it won't use a controller from your default configuration.

```sh
./pumpkin run "$(./pumpkin examples --path team)" --config "$(./pumpkin examples --path containerd.toml)" --wait
```

For a task that uses a model, copy the file named by `./pumpkin examples --path containerd.toml` to `~/.config/pumpkin/examples.toml` and add an [upstream](../models.md#upstreams-and-prices) that serves the model, with the [keys](../configuration.md#keys) that it takes:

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
./pumpkin run "$(./pumpkin examples --path codex)" --config ~/.config/pumpkin/examples.toml --arg model=model-a --wait
```

Model spending is uncapped unless you set a budget. For example, `--arg budget_microusd=500000` gives each agent of a task that loads [budget.star](budget.star) a $0.50 [model budget](../models.md#a-budget), which needs the model priced in the configuration.

To copy a task into a task repository of your own, copy its directory, `PUMPKIN.star`, `budget.star` if the task loads it, and the [harness adapters](../models.md#harnesses) it loads.

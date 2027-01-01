# Pumpkin examples

These tasks show Pumpkin's features, and [aws](aws/README.md), [kubernetes](kubernetes/README.md) and [modal](modal/README.md) show how to run it on a cloud or in a cluster. Start with Hello, which the README's [Start](../../README.md#start) runs on local containerd and BuildKit. `./pumpkin examples` lists them all, and the text at the top of each entry file says what the task does and needs. For a task that takes `--arg model=<name>`, the `api` under `egress` in its [harness](harness/)'s file is the one that the model's upstream must serve.

## Running locally

Run these commands beside the [launcher](../running.md#installing). They read the examples from the release cache and use a local [configuration](../running.md#the-machines-configuration). You can also [run an example on a controller](../running.md#running-an-example-on-a-controller).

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

To run Codex locally, name a Responses API model that supports Codex's native tools:

```sh
./pumpkin run "$(./pumpkin examples --path codex)" --config ~/.config/pumpkin/examples.toml --arg model=model-a --wait
```

Model spending is uncapped unless you set a budget. For example, `--arg budget_microusd=500000` gives each agent of a task that loads [budget.star](budget.star) a $0.50 [model budget](../models.md#a-budget), which needs the model priced in the configuration.

## Copying examples

Use `./pumpkin examples --path` to find the examples directory. To edit an example, copy `PUMPKIN.star` and its task directory into a new directory. For tasks that load `budget.star` or [harness adapters](../models.md#harnesses), copy those too, keeping their paths relative to `PUMPKIN.star`.

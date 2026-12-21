# <img src="docs/figures/logo.svg" width="32" alt="Pumpkin logo"> Pumpkin

Pumpkin provides abstraction and orchestration for workflows of agents: one or more commands, such as AI coding agents, each in its own sandbox.

- **Abstraction.** You declare a workflow in [Starlark](docs/language.md): its agents, the functions you grant each, the models each may use, and a final call that returns the run's result.
- **Orchestration.** Pumpkin runs each sandbox through a [provider](docs/providers.md): containerd, EC2, or [Modal](https://modal.com). It checks each call against its grant, refuses model requests outside a route or once their budget is spent, and ends the agents' work at the workflow's deadline.
- **Isolation.** Pumpkin gives no sandbox a model provider key or a way to alter the run's record: its model requests go through Pumpkin. Each provider confines its sandboxes' network, and its section of the providers guide says what they can still reach.

![pumpkin evaluates a task's sources to the workflow IR and builds its images. The driver, one process for each run, has a provider create a sandbox for each instance of a role. It writes the record, which no sandbox can alter and which pumpkin wait, ls, and view read.](docs/figures/overview.svg)

## Start

Run the [Hello workflow](docs/examples/hello/task.star) on Linux x86-64 with local containerd and BuildKit:

```console
$ git clone https://github.com/FrontierCS/Pumpkin && cd Pumpkin
$ curl --fail --location --output .pumpkinversion https://github.com/FrontierCS/Pumpkin/releases/latest/download/pumpkinversion
$ read -r tag _ < .pumpkinversion && git checkout --quiet "$tag"
$ curl --fail --location --remote-name "https://github.com/FrontierCS/Pumpkin/releases/download/$tag/pumpkin"
$ chmod +x pumpkin
$ ./pumpkin run docs/examples/hello/task.star --config docs/examples/containerd.toml --wait
```

It needs a containerd daemon and BuildKit, whose version [Providers](docs/providers.md) gives, with `buildctl` on `PATH` and a BuildKit daemon configured with `[worker.containerd]` in the namespace that the configuration names. If your daemons listen elsewhere, adjust `docs/examples/containerd.toml` as [Configuration](docs/configuration.md#keys) says.

The run's summary includes this line, where the ID and record path vary:

<!-- snapshot: hello-summary -->

<!-- prettier-ignore -->
```text
pumpkin: run <id> finished with a result (bytes=6 lines=1); its record is <path>
```

<!-- endsnapshot -->

To inspect the run, open the URL that `./pumpkin view --runs .pumpkin/runs` prints. For your own tasks, pin a release in a repository of their own, as [Installing](docs/running.md#installing) says.

## Documentation

<!-- snapshot: guides -->

<!-- prettier-ignore -->
| Guide | Description |
| --- | --- |
| [configuration](docs/configuration.md) | Configure providers, controllers and model upstreams in `pumpkin.toml`. |
| [controller](docs/controller.md) | Install a controller, check its deployment and inspect IAM policies. |
| [glossary](docs/glossary.md) | Look up the terms used in Pumpkin's commands and guides. |
| [language](docs/language.md) | Write and format tasks in Pumpkin's subset of Starlark. |
| [models](docs/models.md) | Choose models, set budgets and configure upstreams and prices. |
| [providers](docs/providers.md) | Compare sandbox features, isolation and lifetimes, and submit work to a controller. |
| [record](docs/record.md) | Inspect a run's files, outcome, model exchanges and costs. |
| [running](docs/running.md) | Install Pumpkin, check a task, start a run and follow or stop it. |
| [workflows](docs/workflows.md) | Define roles, grants, deadlines and the final call that returns a result. |

<!-- endsnapshot -->

[Examples](docs/examples/README.md) include complete tasks you can adapt.

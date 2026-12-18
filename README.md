# <img src="docs/figures/logo.svg" width="32" alt="Pumpkin logo"> Pumpkin

Pumpkin provides abstraction and orchestration for workflows of agents: one or more commands, such as AI coding agents, each in its own sandbox.

- **Abstraction.** You declare a workflow in [Starlark](docs/language.md): its agents, the functions you grant each, the models each may use, and a final call that returns the run's result.
- **Orchestration.** Pumpkin runs each sandbox through a [provider](docs/providers.md): containerd, EC2, or [Modal](https://modal.com). It checks each call against its grant, refuses model requests outside a route or once their budget is spent, and ends the agents' work at the workflow's deadline.
- **Isolation.** Pumpkin gives no sandbox a model provider key or a way to alter the run's record: its model requests go through Pumpkin. Each provider confines its sandboxes' network, and its section of the providers guide says what they can still reach.

![pumpkin evaluates a task's sources to the workflow IR and builds its images. The driver, one process for each run, has a provider create a sandbox for each instance of a role. It writes the record, which no sandbox can alter and which pumpkin wait, ls, and view read.](docs/figures/overview.svg)

## Start

Run the [Hello workflow](examples/hello/task.star) on Linux x86-64 with local containerd and BuildKit:

```console
$ git clone https://github.com/FrontierCS/Pumpkin && cd Pumpkin
$ curl --fail --location --remote-name https://github.com/FrontierCS/Pumpkin/releases/latest/download/pumpkin
$ curl --fail --location --output .pumpkinversion https://github.com/FrontierCS/Pumpkin/releases/latest/download/pumpkinversion
$ chmod +x pumpkin
$ ./pumpkin run examples/hello/task.star --config examples/containerd.toml --wait
```

It needs two free cores, a containerd daemon, and BuildKit 0.11 or newer: `buildctl` on `PATH` and a daemon configured with `[worker.containerd]` sharing the same namespace (`pumpkin` by default). Adjust `host`, `socket`, or `namespace` in `examples/containerd.toml` if your daemons listen elsewhere.

An agent submits a greeting, and the final call returns its byte and line counts. The run's summary includes this line, where the ID and record path vary:

<!-- snapshot: hello-summary -->

<!-- prettier-ignore -->
```text
pumpkin: run <id> finished with a result (bytes=6 lines=1); its record is <path>
```

<!-- endsnapshot -->

To inspect the run, open the URL that `./pumpkin view --runs .pumpkin/runs` prints. For your own tasks, [pin a release](docs/running.md#installing) the same way in a repository of their own.

## Documentation

- **Write a task.** Adapt one of the [examples](examples/README.md). Define [roles and grants](docs/workflows.md) in [Starlark](docs/language.md). Give a role access to models through a [route](docs/models.md#a-route).
- **Run and inspect a task.** Configure [sandbox providers](docs/providers.md) and [model upstreams and prices](docs/models.md#upstreams-and-prices). [Start and follow a run](docs/running.md), then inspect its [record](docs/record.md).
- **Develop Pumpkin.** Start with the [architecture](docs/architecture.md) to find the code behind a run, and [AGENTS.md](AGENTS.md) for the commands a change needs. See [coding style](docs/dev/style.md), [testing](docs/dev/testing.md), [writing](docs/dev/writing.md), and [preparing a change for review](docs/dev/review.md).

The [glossary](docs/glossary.md) defines Pumpkin's terms.

## Contributing

Write an issue so that someone can start the work from it. Keep each PR focused on one change. Title and describe it as the [review guide](docs/dev/review.md) says.

Disclose AI assistance with the `AI-assisted:` trailer that [AGENTS.md](AGENTS.md) describes. An agent may draft an issue or a PR, but you open it yourself, after reading and editing the draft. Be prepared to explain any code you submit.

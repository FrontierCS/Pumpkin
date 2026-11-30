# <img src="docs/figures/logo.svg" width="32" alt="Pumpkin logo"> Pumpkin

Pumpkin runs AI agents on a task, each in its own sandbox, and scores what they submit. A task is a set of Starlark files that declares a workflow. The workflow says which agents run, which functions and models each may use, and on what budget. A final call scores the submissions once the agents' work ends.

Each run of a workflow takes place on local Docker, EC2, or Modal and keeps a record that no sandbox can alter. Operators can follow a run as it happens and inspect its record afterward.

![pumpkin evaluates the task's sources and builds its images. The driver runs the workflow in sandboxes that a provider creates, and writes the record, which no sandbox can alter and which pumpkin wait and pumpkin ls read.](docs/figures/overview.svg)

Start with the [quickstart](#quickstart), which runs a small workflow on local Docker. The [glossary](docs/glossary.md) defines Pumpkin's terms.

## Documentation

- **Write a task.** Run the [quickstart](#quickstart), then adapt one of the [examples](examples/README.md). Define [roles and grants](docs/workflows.md) in [Starlark](docs/language.md). Give a role access to models through a [route](docs/models.md#a-route).
- **Run and inspect a task.** Configure [sandbox providers](docs/providers.md) and [model upstreams and prices](docs/models.md#upstreams-and-prices). [Start and follow a run](docs/running.md), then inspect its [record](docs/record.md).
- **Develop Pumpkin.** Start with the [architecture](docs/architecture.md) to find the code behind a run, and [AGENTS.md](AGENTS.md) for the commands a change needs. See [coding style](docs/dev/style.md), [testing](docs/dev/testing.md), [writing](docs/dev/writing.md), and [preparing a change for review](docs/dev/review.md) when changing it.

## Quickstart

You need a clone of this repository on Linux x86-64, with Rustup and a C toolchain. The first build fetches pinned tools with `curl` and unpacks archives with `tar`. From the clone's root, build the CLI:

```sh
cargo xtask build
```

The [Hello workflow](examples/hello/task.star) submits a greeting and returns its byte and line counts. It needs a running Docker engine with BuildKit and two free cores. The [example configuration](examples/docker.toml) uses the `default` Docker context. For another engine, set `context` to the name shown by `docker context show`. Check and run the workflow:

```sh
.pumpkin/bin/pumpkin check examples/hello/task.star --config examples/docker.toml &&
.pumpkin/bin/pumpkin run examples/hello/task.star --config examples/docker.toml --wait
```

`check` prints nothing when it finds no problem. On a Docker engine that runs as root, `run` first warns that rootless Docker is recommended, as [the Docker provider](docs/providers.md#the-docker-provider) explains, and the run goes on. The run's summary includes this line, where the ID and record path vary:

<!-- snapshot: hello-summary -->

<!-- prettier-ignore -->
```text
pumpkin: run <id> finished with a result (bytes=6 lines=1); its record is <path>
```

<!-- endsnapshot -->

To inspect the local run, open the URL printed by `.pumpkin/bin/pumpkin view --runs .pumpkin/runs`, which serves the page until you stop it. Pass `--runs .pumpkin/runs` to `wait`, `ls`, `cancel`, and `reap` too, because these commands take no `--config`: if `~/.config/pumpkin/pumpkin.toml` names a controller, they otherwise act on the controller. The [examples](examples/README.md) include tasks with model access and multiple agents.

## Using Pumpkin in a task repository

A task repository is a Git repository of your own tasks, separate from this one. It pins a Pumpkin release with a `./pumpkin` launcher and a `.pumpkinversion` file at its root, so it needs no Pumpkin clone or build. Follow the [installation instructions](docs/running.md#installing) to add or upgrade the pin, then run the same commands through `./pumpkin`.

## Contributing

Write an issue so that someone can start the work from it. Keep each PR focused on one change. Title and describe it as [preparing a change for review](docs/dev/review.md) says.

Run `cargo xtask fmt` to format Rust and Markdown and `cargo xtask ci` to check the finished change.

Disclose AI assistance with the `AI-assisted:` trailer that [AGENTS.md](AGENTS.md) describes. An agent may draft an issue or a PR, but you open it yourself, after reading and editing the draft. Be prepared to explain any code you submit.

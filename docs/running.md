# Running workflows

This page is for the [operator](glossary.md#operator): whoever runs workflows with `pumpkin` and holds the machine's configuration and keys. It covers installing Pumpkin and starting, following, and cleaning up runs. [Providers](providers.md) says where sandboxes run, and [records](record.md) how to read a run's record.

A [task repository](glossary.md#task-repository) is a Git repository of tasks that pins one Pumpkin release in its `.pumpkinversion` file. Its [launcher](glossary.md#launcher), `./pumpkin`, runs that release. In this guide, `pumpkin` stands for `./pumpkin`, or for `.pumpkin/bin/pumpkin` in a Pumpkin checkout built with `cargo xtask build`. Run `pumpkin --help` for the commands and exit statuses. Each command's `--help` gives its arguments and examples.

![pumpkin evaluates the task's sources and builds its images. The driver runs the workflow in sandboxes that a provider creates, and writes the record, which no sandbox can alter and which pumpkin wait and pumpkin ls read.](figures/overview.svg)

## Installing

To install or upgrade Pumpkin in a task repository, choose a tag from the [published releases](https://github.com/FrontierCS/Pumpkin/releases). The new launcher checks its release in a temporary directory, so a failed step leaves the existing launcher and pin in place. Replace `<tag>` below with that tag and run the commands from the repository root on Linux x86-64:

```sh
(
    set -o errexit
    tag='<tag>'
    url="https://github.com/FrontierCS/Pumpkin/releases/download/$tag"
    install_dir=$(mktemp --directory "$PWD/.pumpkin-install.XXXXXXXX")
    trap 'rm --recursive --force "$install_dir"' EXIT
    cd "$install_dir"
    curl --fail --location --proto '=https' --output pumpkin "$url/pumpkin"
    curl --fail --location --proto '=https' --output .pumpkinversion "$url/pumpkinversion"
    chmod +x pumpkin
    ./pumpkin --version
    mv --target-directory .. pumpkin .pumpkinversion
)
```

Commit `pumpkin` and `.pumpkinversion` together, along with any task changes the release requires. On first use, the launcher downloads and verifies the pinned archive. It names any tool the download needs that the machine lacks. Task repositories with the same pin share the install in `~/.cache/pumpkin/`.

Each repository has a `.pumpkin/` directory, which Git ignores. It holds build and provider state, local run records in `.pumpkin/runs/`, and copies of a controller's records in `.pumpkin/runs/<name>/`, where `<name>` is the controller's name. The release cache, Docker images, and any `--runs` directory live elsewhere. The SSH client keys for controllers live in `~/.config/pumpkin/ssh/`.

## The machine's configuration

Pumpkin reads `~/.config/pumpkin/pumpkin.toml`, or the file that `--config` names. On a machine that runs workflows itself, it configures the Docker engine and the sandbox providers. On a machine that sends runs to a controller, `[controllers.<name>]` takes their place. For tasks with model access, it also configures the upstreams for their routes, the model prices, and the paths to the upstream keys.

Run `pumpkin help config` for the configuration reference and examples. The [quickstart](../README.md#quickstart) uses the [example Docker configuration](../examples/docker.toml).

## Checking a task

A task's root is the nearest directory at or above its entry file that contains `PUMPKIN.star`. `pumpkin check` evaluates the task, checks its image recipes and workflow, and lints the files it reads. It needs neither Docker nor the network. `pumpkin fmt` applies the [formatting rules](language.md#formatting-and-the-lint). Both print nothing when they succeed.

## Running

For a local run, `pumpkin run` starts a [driver](glossary.md#driver). The driver checks the task and [places its roles](providers.md#placing-a-run). Then it connects to the providers it placed roles on, builds the images, and starts the run. Exiting `run` before the start also ends the driver. Once `run` prints the run ID, the driver continues on its own and writes its output to `driver.log` in the record. With a controller, `run` prints the ID as soon as it submits the job, and the controller builds the images and runs the workflow.

A run ID combines the UTC time of the request with eight random hexadecimal digits, as in `20261116-124728-51da8048`. Commands also accept a unique prefix of the full ID or of its eight-digit suffix.

A run takes no seed: the task sources and the `--arg` values determine its workflow.

For a local run to survive logout, both the Docker engine and the driver must keep running. If logout stops rootless Docker, enable lingering with `loginctl enable-linger`. If logind kills session processes (`KillUserProcesses`), also start `run` under `systemd-run --user --scope` with lingering enabled.

## Following and listing runs

`wait`, `ls`, `cancel`, `view`, and `reap` take no `--config`. If the machine's configuration names a controller, they act on it unless `--runs` names a runs directory, and reaching a controller that `region` finds starts it if it is stopped. So for a local run, pass `--runs .pumpkin/runs`, as the commands below do. After a local run, the commands that `pumpkin` prints carry `--runs` and the run's directory, so they act on that run even where the configuration names a controller. [Following controller runs](providers.md#following-controller-runs) covers a controller's runs.

- `pumpkin wait --runs .pumpkin/runs RUN_ID` follows a run until it ends and prints its summary. To start and follow a run in one command, use `pumpkin run task.star --wait`.
- `pumpkin ls --runs .pumpkin/runs` lists live runs and runs that ended within the last day, newest first. It shows at most the 5 newest ended runs, and `--all` lists every run. Use `pumpkin ls --json` for machine-readable output.
- `pumpkin view --runs .pumpkin/runs` serves the [run records](record.md#the-page) to a browser on your machine until you stop it.

These commands only read the record, so closing one leaves the run going. For a live run, `ls` shows the phase: `publishing` sandbox images, `starting` agents, `work`, `ending` the work phase, or `final call`. Beside the phase it shows the phase's time against its bound and the cost so far. Under the phase it lists outstanding calls by function and leases by grant and state. A phase that runs past its time bound is a bug in Pumpkin, and `ls` says so.

An ended run has state `finished`, `failed`, `interrupted` by a signal, or `lost` if the driver exited without writing `outcome.json`. Its row then gives how long it ran, its cost, and its result. A `-` marks what the record does not give: the task until the record contains `ir.json`, and the cost of a run of which nothing has a price.

## Stopping runs and cleaning up

To stop a run and delete its sandboxes, run `pumpkin cancel --runs .pumpkin/runs RUN_ID` with the ID printed by `run`. To delete sandboxes left by runs that have ended, run `pumpkin reap --runs .pumpkin/runs`.

The driver's process ID is in the record's `driver.pid`. SIGTERM, SIGINT, and SIGHUP stop the driver, which then deletes the run's sandboxes. A signal that was already ignored when `run` started stays ignored. SIGKILL leaves the run lost and its sandboxes behind, and a create request still pending can make a sandbox after that. A reap deletes them. Without one, EC2 and Modal still end each sandbox by the run's [hard end](providers.md#how-long-a-sandbox-can-last).

A reap reads the providers from the `--config` path in `record.json`, or from the default configuration. It deletes the sandboxes that carry the run's tag on its providers, plus those the record still marks as undeleted. It logs each deletion in `reaps.jsonl`. A reap finds runs only through the records in its runs directory. So to remove an old record, delete its directory once the run has ended, but reap a lost run first. To find leftovers by hand, look for the run's tag:

<!-- snapshot: run-tags -->

<!-- prettier-ignore -->
| Provider | Resource | Run tag |
| --- | --- | --- |
| Docker | Container label | `pumpkin.run=<id>` |
| EC2 | Instance tag | `pumpkin:run=<id>` |
| Modal | Sandbox tag | `pumpkin-run=<id>` |

<!-- endsnapshot -->

On a controller, `reap` cleans up only the runs that the client's Pumpkin build made. It retries if the connection breaks before the reply arrives, so its output can omit runs that the first attempt already cleaned up.

# Running workflows

This page is for the [operator](glossary.md#operator): whoever runs workflows with `pumpkin` and holds the machine's configuration and keys. It covers installing Pumpkin and starting, following, and cleaning up runs. [Providers](providers.md) says where sandboxes run, and [records](record.md) how to read a run's record.

A [task repository](glossary.md#task-repository) is a Git repository of tasks that pins one Pumpkin release in its `.pumpkinversion` file. Its [launcher](glossary.md#launcher), `./pumpkin`, runs that release. In this guide, `pumpkin` stands for `./pumpkin`, or for `.pumpkin/bin/pumpkin` in a Pumpkin checkout built with `cargo xtask build`. Run `pumpkin --help` for the commands and exit statuses. Each command's `--help` gives its arguments and examples.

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

Commit `pumpkin` and `.pumpkinversion` together, along with any task changes the release requires. On first use, the launcher downloads and verifies the pinned archive. If the download needs a tool the machine lacks, the launcher names it. Task repositories with the same pin share the install in `~/.cache/pumpkin/`.

Each repository has a `.pumpkin/` directory, which Git ignores. It holds build and provider state, local run records in `.pumpkin/runs/`, and copies of a controller's records in `.pumpkin/runs/<name>/`, where `<name>` is the controller's name. The release cache, container images, and any `--runs` directory live elsewhere. The SSH client keys for controllers live in `~/.config/pumpkin/ssh/`.

## The machine's configuration

Pumpkin reads `~/.config/pumpkin/pumpkin.toml`, or the file that `--config` names. On a machine that runs workflows itself, it configures BuildKit and its sandbox providers. On a machine that sends runs to a controller, `[controllers.<name>]` takes their place. For tasks with model access, it also configures the upstreams for their routes, the model prices, and the paths to the upstream keys.

Run `pumpkin help config` for the configuration reference and examples. The [example containerd configuration](../examples/containerd.toml) runs workflows on local containerd and BuildKit.

## Checking a task

A task's root is the nearest directory at or above its entry file that contains `PUMPKIN.star`. Run `pumpkin check` before `run`: it needs no daemon or network. `pumpkin fmt` applies the [formatting rules](language.md#formatting-and-the-lint).

## Running

For a local run, `pumpkin run` starts a [driver](glossary.md#driver). The driver checks the task and [places its roles](providers.md#placing-a-run). Then it connects to the providers it placed roles on, builds the images, and starts the run. Exiting `run` before the start also ends the driver. Once `run` prints the run ID, the driver continues on its own and writes its output to `driver.log` in the record. With a controller, `run` prints the ID as soon as it submits the job, and the controller builds the images and runs the workflow.

A run ID combines the UTC time of the request with eight random hexadecimal digits, as in `20261116-124728-51da8048`. Commands also accept a unique prefix of the full ID or of its eight-digit suffix.

For a local run to survive logout, `containerd` and the driver must keep running. If logind kills session processes (`KillUserProcesses`), start `run` under `systemd-run --user --scope` with lingering enabled (`loginctl enable-linger`).

## Following and listing runs

`wait`, `ls`, `cancel`, `view`, and `reap` take no `--config`. If the default configuration names a controller and `--runs` names no runs directory, they act on that controller, and start it if it is a stopped EC2 one. So for a local run, pass `--runs .pumpkin/runs`, as the commands below do. The commands `pumpkin` prints after a local run already include it. [Following controller runs](providers.md#following-controller-runs) covers a controller's runs.

- `pumpkin wait --runs .pumpkin/runs RUN_ID` follows a run until it ends and prints its summary. To start and follow a run in one command, use `pumpkin run task.star --wait`.
- `pumpkin ls --runs .pumpkin/runs` lists live runs and recently ended ones, newest first.
- `pumpkin view --runs .pumpkin/runs` serves the [run records](record.md#the-page) to a browser on your machine until you stop it.

These commands only read the record, so closing one does not stop the run. For a live run, `ls` shows the current phase, from `publishing` sandbox images through `starting` agents, `work`, `ending` the work phase, `final call`, and `cleanup`. Beside the phase it shows the elapsed time, the time bound if there is one, and the cost so far. Once execution finishes or stops, the workflow's deadline no longer applies to cleanup. Under the phase it lists outstanding calls by function and leases by grant and state. A phase that runs past its time bound is a bug in Pumpkin, and `ls` says so.

An ended run has state `finished`, `failed`, `interrupted` by a signal, or `lost` if the driver exited without writing `outcome.json`. Its row then gives how long it ran, its cost, and its result. If the record has an outcome but does not confirm cleanup, `ls` and the run list in `view` show `cleanup unconfirmed`. The result still stands. Run `pumpkin reap --runs .pumpkin/runs` to check for remaining sandboxes and delete them. A `-` marks what the record does not give: the task until the record contains `ir.json`, and the cost if nothing in the run has a price. `ls` shows `unread` for a record that another Pumpkin build wrote in a form this one can't read.

## Stopping runs and cleaning up

To stop a run and delete its sandboxes, run `pumpkin cancel --runs .pumpkin/runs RUN_ID` with the ID printed by `run`. To delete sandboxes left by runs that have ended, run `pumpkin reap --runs .pumpkin/runs`.

The driver's process ID is in the record's `driver.pid`. SIGTERM, SIGINT, and SIGHUP tell the driver to stop and clean up the run. A signal that was already ignored when `run` started stays ignored. SIGKILL can leave sandboxes behind. A published verdict survives. If the driver left no outcome, the run is lost.

A reap reaches local containerd through the socket and namespace in `provider.json`. For EC2 and Modal it uses the `--config` path in `record.json` or the default configuration. It tries to delete the sandboxes tagged with the run ID and those the record still marks as undeleted. It records confirmed deletions in `reaps.jsonl`.

A creation request can take effect after a reap checks the provider. If Pumpkin cannot confirm a pending creation in local containerd, it reports the error and leaves the affected resources in place. Retry `reap` when the resource becomes visible. If the request never reached the daemon, a reap may never be able to confirm it. Keep the record until cleanup succeeds so a reap can still find the run.

Use the run's tag to find leftovers by hand. Local containerd also puts the tag on its leases and snapshots.

<!-- snapshot: run-tags -->

<!-- prettier-ignore -->
| Provider | Resource | Run tag |
| --- | --- | --- |
| Containerd | Container label | `pumpkin.run=<id>` |
| EC2 | Instance tag | `pumpkin:run=<id>` |
| Modal | Sandbox tag | `pumpkin-run=<id>` |

<!-- endsnapshot -->

On a controller, `reap` cleans up only the runs that the client's Pumpkin build made.

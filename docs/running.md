# Running workflows

This page is for the [operator](glossary.md#operator): whoever runs workflows with `pumpkin` and holds the machine's configuration and keys. It covers installing Pumpkin and starting, following, and cleaning up runs. [Providers](providers.md) says where sandboxes run, and [records](record.md) how to read a run's record.

A [task repository](glossary.md#task-repository) is a Git repository of tasks that pins one Pumpkin release in its `.pumpkinversion` file. Its [launcher](glossary.md#launcher), `./pumpkin`, runs that release. In this guide, `pumpkin` stands for `./pumpkin`, or for `.pumpkin/bin/pumpkin` in a Pumpkin checkout built with `cargo xtask build`. Run `pumpkin --help` for the commands.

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

Commit `pumpkin` and `.pumpkinversion` together, along with any task changes that `pumpkin check` then asks for. On first use, the launcher downloads and verifies the pinned archive. If the download needs a tool the machine lacks, the launcher names it. Task repositories with the same pin share the install in `pumpkin/` in the user's cache directory, `$XDG_CACHE_HOME` if it is an absolute path, or else `~/.cache`. The install also holds the release's `README.md` and `docs/` without the contributors' `docs/dev/`. `pumpkin help` names the install's docs directory.

At first use, `pumpkin` extracts the programs it runs into `pumpkin/install/` in the same cache directory, and removes those of a build that no `pumpkin` has used for 14 days.

Each repository has a `.pumpkin/` directory, which Git ignores. It holds build and provider state, and [the records](record.md) of its runs. The release cache, container images, and any `--runs` directory live elsewhere. The SSH client keys for controllers, and the controllers' pinned host keys, live in `~/.config/pumpkin/ssh/`.

## The machine's configuration

The machine's configuration is `~/.config/pumpkin/pumpkin.toml`, unless a command's `--config` names another file. On a machine that runs workflows itself, it sets BuildKit and its sandbox providers. On a machine that sends runs to a controller, `[controllers.<name>]` takes their place. For tasks with model access, it also configures the upstreams for their routes, the model prices, and the paths to the upstream keys.

[Configuration](configuration.md) gives its keys and examples.

## Checking a task

Run `pumpkin check` before `run`: it needs no daemon or network, and prints nothing when the task passes. With a configuration, it also refuses one without `[gateway] private` when placement puts a role on EC2. [Formatting and the lint](language.md#formatting-and-the-lint) gives the rules of `pumpkin fmt` and of the lint.

## Running

For a local run, `pumpkin run` starts a [driver](glossary.md#driver). The driver checks the task and [places its roles](providers.md#placing-a-run). Then it connects to the providers it placed roles on, builds the images, and starts the run. Exiting `run` before the start also ends the driver. Once `run` prints the run ID, the driver continues on its own and writes its output to `driver.log` in the record. With a controller, `run` prints the ID as soon as it submits the job, and the controller builds the images and runs the workflow.

For a local run to survive logout, `containerd` and the driver must keep running. If logind kills session processes (`KillUserProcesses`), start `run` under `systemd-run --user --scope` with lingering enabled (`loginctl enable-linger`).

## Following and listing runs

For a local run, pass `--runs .pumpkin/runs`, as the commands below and those that `pumpkin` prints after a local run do. [Following controller runs](providers.md#following-controller-runs) covers a controller's runs.

```sh
pumpkin wait --runs .pumpkin/runs RUN_ID
pumpkin ls --runs .pumpkin/runs
pumpkin view --runs .pumpkin/runs
```

These commands only read the record, so closing one does not stop the run. `ls` ends with a line of totals: how many runs are in each state, what they cost, and the commands that list those it left out. In a result that `ls` cuts short, `+n` counts the values left out. `ls` colours its output on a terminal unless `NO_COLOR` is set. [The page](record.md#the-page) says what `view` shows. For a live run, `ls` shows the phase: `publishing` sandbox images, `starting` agents, `work`, `ending` the work phase, or `final call`. Beside the phase it shows the phase's time against its bound and the cost so far. Under the phase it lists outstanding calls by function and leases by grant and state. A phase that runs past its time bound is a bug in Pumpkin, and `ls` says so.

An ended run has state `finished`, `failed`, `interrupted` by a signal, or `lost` if the driver exited without writing `outcome.json`. Its row then gives how long it ran, its cost, and its result. A `-` marks what the record does not give: the task until the record contains `ir.json`, and the cost if nothing in the run has a price. `ls` shows `unread` for a record that another Pumpkin build wrote in a form this one can't read.

## Stopping runs and cleaning up

```sh
pumpkin cancel --runs .pumpkin/runs RUN_ID
pumpkin reap --runs .pumpkin/runs
```

`cancel` sends the run's driver SIGTERM and waits for it to end; a run that has ended or is lost gets no signal. `ls` and `reap` report a run that they can't read or reach, and go on with the others.

SIGTERM, SIGINT and SIGHUP stop the driver cleanly: it deletes the run's sandboxes and records the run as `interrupted`. A driver that ends without handling a signal, as on SIGKILL or a crash, leaves the run lost and its sandboxes behind. After that, a pending create request can still make a sandbox. A reap deletes them. Without one, each sandbox ends as [How long a sandbox can last](providers.md#how-long-a-sandbox-can-last) says.

A reap reaches a containerd provider as `provider.json` records it, and EC2 and Modal through the configuration at the `--config` path in `record.json`, or the default one. It can't reach a provider whose containerd daemon is down, or that the configuration no longer names, and then exits 3 if nothing else failed. It deletes the sandboxes that carry the run's tag on its providers, plus those the record still marks as undeleted. It logs each deletion in `reaps.jsonl`. A reap finds runs only through the records in its runs directory. So to remove an old record, delete its directory once the run has ended, but reap a lost run first. To find leftovers by hand, look for the run's tag:

<!-- snapshot: run-tags -->

<!-- prettier-ignore -->
| Provider | Resource | Run tag |
| --- | --- | --- |
| Containerd | Container label | `pumpkin.run=<id>` |
| EC2 | Instance tag | `pumpkin:run=<id>` |
| Modal | Sandbox tag | `pumpkin-run=<id>` |

<!-- endsnapshot -->

On a controller, `reap` cleans up only the runs that the client's Pumpkin build made.

## Exit statuses

<!-- snapshot: exit-statuses -->

<!-- prettier-ignore -->
| Status | Meaning |
| --- | --- |
| 0 | The command did what it was asked. `view` never exits so: it serves until a signal stops it. |
| 1 | An error, which a `pumpkin:` line on the standard error explains. For `wait` and `run --wait`, also a run that failed, was interrupted or was lost; for `pumpkin-admin check`, also a problem that it found. |
| 2 | A usage error. |
| 3 | An outcome short of success: for `wait` and `run --wait`, a run that finished without a result; for `cancel`, and for `reap` when nothing else failed, a provider that they can't reach, which they name, so what a run left there may remain. |

<!-- endsnapshot -->

# Running workflows

Install Pumpkin, check a task, start a run and follow or stop it.

A [task repository](glossary.md#task-repository) is a Git repository of tasks that pins one Pumpkin release in its `.pumpkinversion` file. Its [launcher](glossary.md#launcher), `./pumpkin`, runs that release. In this guide, `pumpkin` stands for `./pumpkin`. Run `./pumpkin --help` for the commands.

## Guides and examples

Use `./pumpkin docs` and `./pumpkin examples` to list the guides and examples for the pinned release. Read a guide, one of its sections or an example's source by name:

```sh
./pumpkin docs workflows
./pumpkin docs workflows#roles
./pumpkin examples hello
```

A section includes its subheadings. Use the part after `#` in a link to the guide. With `--path`, a named guide or section gives the path to the Markdown file and a named example gives the path to its **entry file**. For example, `./pumpkin examples --path hello` points to `hello/task.star`. Omit the name to locate the directory with all the files.

```sh
./pumpkin docs --path
./pumpkin examples --path hello
./pumpkin examples --path containerd.toml
```

### Running an example on a controller

You can run Hello directly from the release cache with the [local configuration](examples/containerd.toml). A [controller submission](providers.md#submitting-a-job) sends files from the entry file's Git repository. Copy the example into your repository first.

From the Git repository containing `./pumpkin`, create a fresh [task root](language.md#files-and-load) and copy the whole Hello directory. Keep the name `hello` so that `//hello/count.star` and the other loads resolve. You can try the files before staging or committing them.

```sh
mkdir trial &&
    cp "$(./pumpkin examples --path)/PUMPKIN.star" trial/ &&
    cp --recursive "$(./pumpkin examples --path)/hello" trial/
```

Replace `lab` with the name in your [client configuration](configuration.md#examples). The first command checks the task locally. The second submits a job and can incur charges.

```sh
./pumpkin check trial/hello/task.star --config ~/.config/pumpkin/pumpkin.toml
./pumpkin run trial/hello/task.star --config ~/.config/pumpkin/pumpkin.toml --controller lab --wait
```

To read the result again, use `./pumpkin wait --outcome` with the same `--config` and `--controller` and the run ID. A unique prefix of the ID or its random digits also works.

## Installing

To install or upgrade Pumpkin in a task repository, choose a tag from the [published releases](https://github.com/FrontierCS/Pumpkin/releases). The new launcher checks its release in a temporary directory, so a download or verification failure leaves the existing launcher and pin in place. Replace `<tag>` below with that tag and run the commands from the repository root on Linux x86-64:

```sh
sh -eu -c '
    tag="<tag>"
    url="https://github.com/FrontierCS/Pumpkin/releases/download/$tag"
    install_dir=$(mktemp --directory "$PWD/.pumpkin-install.XXXXXXXX")
    cleanup() { rm --recursive --force "$install_dir"; }
    trap cleanup EXIT
    cd "$install_dir"
    curl --fail --location --proto "=https" --output pumpkin "$url/pumpkin"
    curl --fail --location --proto "=https" --output .pumpkinversion "$url/pumpkinversion"
    chmod +x pumpkin
    ./pumpkin --version
    mv --target-directory .. pumpkin .pumpkinversion
'
```

Commit `pumpkin` and `.pumpkinversion` together, along with any task changes that `pumpkin check` then asks for. On first use, the launcher downloads and verifies the pinned archive. If the download needs a tool the machine lacks, the launcher names it. Task repositories with the same pin share one install in the user's cache directory. `pumpkin help` names the directory of the release's docs.

Each repository has a `.pumpkin/` directory, which Git ignores. It holds build and provider state, and [the records](record.md) of its runs. The release cache, container images, and any `--runs` directory live elsewhere. The SSH client keys for controllers, and the controllers' pinned host keys, live under `~/.config/pumpkin/`.

## The machine's configuration

The machine's configuration is `~/.config/pumpkin/pumpkin.toml`, unless a command's `--config` names another file. [Configuration](configuration.md) gives its forms, keys and examples.

## Checking a task

Run `pumpkin check` before `run`. It needs no daemon or network and prints nothing when the task passes. Use the same `--config` file for both. `check` does not accept `--controller`. With a client configuration it checks model routes locally and leaves sandbox placement to the controller at run time. [Formatting and the lint](language.md#formatting-and-the-lint) gives the rules of `pumpkin fmt` and of the lint.

## Running

Use `--arg name=value` once per task argument. To follow the run, add `--wait`. To also print [the outcome](record.md#reading-the-outcome) on standard output, give both `--wait` and `--outcome`.

For a local run, `pumpkin run` starts a [driver](glossary.md#driver). Exiting `run` before the run starts also ends the driver. Once `run` prints the run ID, the driver continues on its own and writes its output to `driver.log` in the record. With a controller, `run` prints the ID as soon as it submits the job, and the controller builds the images and runs the workflow.

For a local run to survive logout, `containerd` and the driver must keep running. If logind kills session processes (`KillUserProcesses`), start `run` under `systemd-run --user --scope` with lingering enabled (`loginctl enable-linger`).

## Following and listing runs

For a local run, pass `--runs .pumpkin/runs`, so that a default configuration that names a controller isn't used. [Following controller runs](providers.md#following-controller-runs) covers a controller's runs.

```sh
pumpkin wait --runs .pumpkin/runs RUN_ID
pumpkin ls --runs .pumpkin/runs
pumpkin view --runs .pumpkin/runs
```

For `wait` or `cancel`, give a unique prefix of the run ID or its random digits. For a local record you can also give its path containing a slash. Omit `--controller` and `--config` when using a path. Use `wait --outcome` to print the outcome on standard output.

By default, `ls` shows live runs and the newest 5 runs that ended in the last 24 hours. Give one or more ID prefixes to select matching runs of any age, or use `--all` without prefixes to show everything. With `--json`, `runs` contains the selected rows in full, newest first. The default time window still applies, but the row limit does not. `older` lists the IDs outside the window and `unlisted` describes runs Pumpkin could not read.

The command to repeat a run uses the launcher's absolute path so you can paste it from another directory. It uses the repository's current pin and task files.

Closing `wait`, `ls` or `view` does not stop the run. [The page](record.md#the-page) says what `view` shows.

## Stopping runs and cleaning up

```sh
pumpkin cancel --runs .pumpkin/runs RUN_ID
pumpkin reap --runs .pumpkin/runs
```

`cancel` sends the run's driver SIGTERM and waits for it to end; a run that has ended or is lost gets no signal. `ls` and `reap` report a run that they can't read or reach, and go on with the others.

A signal that the driver catches stops it cleanly: it deletes the run's sandboxes and records the run as `interrupted`. A driver that ends without handling a signal, as on SIGKILL or a crash, leaves the run lost and its sandboxes behind. After that, a pending create request can still make a sandbox. A reap deletes them. Without one, each sandbox ends as [How long a sandbox can last](providers.md#how-long-a-sandbox-can-last) says.

A reap deletes the sandboxes that carry the run's tag on its providers, plus those the record still marks as undeleted. It can't reach a provider that is down, or that the run's configuration no longer names, and then exits 3 if nothing else failed. A reap finds runs only through the records in its runs directory. So to remove an old record, delete its directory once the run has ended, but reap a lost run first. To find leftovers by hand, look for the run's tag:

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

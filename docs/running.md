# Running workflows

Install Pumpkin, check a task, start a run and follow or stop it.

The [launcher](glossary.md#launcher), `./pumpkin`, runs the release pinned in `.pumpkinversion` beside it. Your [task root](glossary.md#task-root) can be anywhere. In this guide, `pumpkin` stands for `./pumpkin`. Run `./pumpkin --help` for the commands.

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

Run Hello directly from the release cache. Replace `lab` with the name in your [client configuration](configuration.md#examples). The first command checks the task locally. The second submits a job and can incur charges.

```sh
./pumpkin check "$(./pumpkin examples --path hello)" --config ~/.config/pumpkin/pumpkin.toml
./pumpkin run "$(./pumpkin examples --path hello)" --config ~/.config/pumpkin/pumpkin.toml --controller lab --wait
```

To read the result again, use `./pumpkin wait --outcome` with the same `--config` and `--controller` and the run ID. A unique prefix of the ID or its random digits also works.

## Installing

To install or upgrade Pumpkin in a directory of your choice, choose a tag from the [published releases](https://github.com/FrontierCS/Pumpkin/releases). The new launcher checks its release in a temporary directory, so a download or verification failure leaves the existing launcher and pin in place. Replace `<tag>` below with that tag and run the commands from that directory on Linux x86-64:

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

Keep `pumpkin` and `.pumpkinversion` together, and replace both at once. On first use, the launcher downloads and verifies the pinned archive. If the download needs a tool the machine lacks, the launcher names it. Launchers with the same pin share one install in the user's cache directory. `pumpkin help` names the directory of the release's docs. If you unpack an archive yourself, do it below a directory named `.pumpkin`, such as into `.pumpkin/release`. That directory then holds all that `bin/pumpkin` writes.

The launcher creates `.pumpkin/` beside itself. It holds build and provider state, and [the records](record.md) of its runs. The release cache, container images, and any `--runs` directory live elsewhere.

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
pumpkin show --runs .pumpkin/runs RUN_ID
pumpkin view --runs .pumpkin/runs
```

For `wait`, `show` or `cancel`, give a unique prefix of the run ID or its random digits. For a local record you can also give its path containing a slash. Omit `--controller` and `--config` when using a path. Use `wait --outcome` to print the outcome on standard output.

By default, `ls` shows live runs and the newest 5 runs that ended in the last 24 hours. Give one or more ID prefixes to select matching runs of any age, or use `--all` without prefixes to show everything. With `--json`, `runs` contains the selected rows in full, newest first. The default time window still applies, but the row limit does not. `older` lists the IDs outside the window and `unlisted` describes runs Pumpkin could not read.

The command to repeat a run uses the launcher's absolute path so you can paste it from another directory. It uses the current pin and the task files at their original paths.

`show` says how a run stands or ended, and what it did and cost. The form of its `--json` may change between releases.

Closing `wait`, `ls` or `view` does not stop the run. [The page](record.md#the-page) says what `view` shows.

## Stopping runs and cleaning up

```sh
pumpkin cancel --runs .pumpkin/runs RUN_ID
pumpkin reap --runs .pumpkin/runs
```

`cancel` sends the run's driver SIGTERM and waits for it to end; a run that has ended or is lost gets no signal. `ls` and `reap` report a run that they can't read or reach, and go on with the others.

A signal that the driver catches stops it cleanly: it collects what it can of what the agents have written, deletes the run's sandboxes and records the run as `interrupted`. A driver that ends without handling a signal, as on SIGKILL or a crash, leaves the run lost and its sandboxes behind. After that, a pending create request can still make a sandbox. A reap deletes them. If a provider's [program](providers.md#a-provider-as-a-program) was starting one, the reap fails and says when to reap again. Without a reap, each sandbox ends as [How long a sandbox can last](providers.md#how-long-a-sandbox-can-last) says.

A reap deletes the sandboxes that carry the run's tag on its providers, plus those the record still marks as undeleted. On a provider that is a program, it deletes the latter alone. If a provider is down, it exits 3 if nothing else failed. A reap finds runs only through the records in its runs directory. So to remove an old record, delete its directory once the run has ended, but reap a lost run first. To find leftovers by hand, search each provider for the run's ID, which a label or tag of each sandbox holds.

On a controller, `reap` cleans up only the runs that the client's Pumpkin build made.

## Exit statuses

<!-- prettier-ignore -->
| Status | Meaning |
| --- | --- |
| 0 | The command did what it was asked. `view` never exits so: it serves until a signal stops it. |
| 1 | An error, which a `pumpkin:` line on the standard error explains. For `wait` and `run --wait`, also a run that failed, was interrupted or was lost. |
| 2 | A usage error. |
| 3 | An outcome short of success: for `wait` and `run --wait`, a run that finished without a result; for `cancel`, and for `reap` when nothing else failed, a provider that they can't reach, which they name, so what a run left there may remain; for `ls` and `show`, a controller that doesn't answer, so they read only the runs copied here. |

# Writing a provider's program

For whoever wants sandboxes to run in a place that Pumpkin doesn't know, such as their own cloud: write a program for it, in the language that the place's own library is in. Any release may change what this guide says.

Start from one of the [examples](examples/README.md), each one file of Python, or in Rust from [pumpkin-docker](../src/providers/docker/src/main.rs).

Pumpkin runs the program once for each call, as `<program> <call> <request>`, with the request in one argument of JSON. A [JSON Schema](provider-programs.schema.json) describes each request and answer.

```text
check {...}, as a create
create {"settings":{"zone":"b","size":"large"},"id":"20261228-214116-8de6d5d8.lease-0",
  "containers":[
    {"name":"main","image":"registry.example/pumpkin/roles@sha256:5f70...",
     "user":{"uid":1000,"gid":1000},"command":["/.pumpkin/sandboxd","serve",...]},
    {"name":"db","image":"registry.example/pumpkin/roles@sha256:9c1e...",
     "user":{"uid":1000,"gid":1000},"command":[...]}],
  "cpu_millis":2000,"memory_bytes":4294967296,"until_unix_seconds":1798497796}
session {"settings":{"zone":"b"},"id":"20261228-214116-8de6d5d8.lease-0","container":"db",
  "command":["/.pumpkin/sandboxd","stdio"]}
delete {"settings":{"zone":"b"},"id":"20261228-214116-8de6d5d8.lease-0"}
```

`settings` come from these tables of [`pumpkin.toml`](configuration.md), beside its `[buildkit]`: for a check or a create, the class's over the provider's, and for a session or a delete, the provider's alone, so keep what names the place out of the classes. Any user of the machine can read them there, so keep a secret in a file, and have `files` name it:

```toml
[registries.mine]
address = "registry.example"

[providers.cloud.program]
program = "/opt/pumpkin/my-cloud"
images = { registry = "mine", repository = "pumpkin/roles" }
settings = { zone = "b" }
files = { login = "~/.config/cloud/login" } # Its path is the setting `login`.

[providers.cloud.program.classes.large]
cpu_millis = 4000
memory_bytes = 8589934592
startup_seconds = 300
settings = { size = "large" }
```

The program exits with 0 once it has done what it is asked. Otherwise it says on its standard error why not, and what to do, and exits with another status. An agent may read that, so put no secret there. The last 4 KiB, progress included, become the run's reason.

- **The program is one file,** of which a run keeps the copy that it began with. So look for nothing beside it. On a controller, whose jobs bring their members' `files`, a later call may name another path for the same file.
- **Many calls run at once,** in any directory, with `HOME`, `PATH` and what the table's [`environment`](configuration.md#keys) names. A hundred that each load a large library fill the machine. So take a file lock around what needs it, and wait for the lock before you load it, as [an example](examples/aws/sandboxes/pumpkin-ec2) does.
- **A process that you leave behind** needs a session of its own, such as by `setsid`, as Pumpkin ends a call by its process group. It has to close the standard output and error, which Pumpkin reads to their end. And a controller's job lasts until it has exited.

## Check

Could this create be done? Then print `{"version": 1}`, the version of the calls that this guide describes. Pumpkin asks before each run, and doesn't start it by a program that was written for another version.

Pumpkin asks for each class of a run, with all that the class offers, before it builds the images, so their digests are zeros. What you let pass can fail the run hours later, once its agents' work is paid for. So look as well as you can within a minute, make nothing, and refuse if you can't reach the platform. If it only throttles you, pass. Refuse times that a sandbox can't keep, such as an end after the longest time that the platform lets one run.

## Create

Start each container, then return.

<!-- prettier-ignore -->
| Key | Required | Meaning |
| --- | --- | --- |
| `settings` | yes | The `settings` of the provider's table and of the class's. Of a name in both, the class's. |
| `id` | yes | The sandbox's, which no other ever has: at most 63 lowercase letters, digits, `.` and `-`. |
| `containers` | yes | One is `main`. The others are its companions. |
| `containers[].name` | yes | A DNS label. |
| `containers[].image` | yes | For Linux on x86-64, with zstd layers. The platform pulls it by a right of its own. Its environment and working directory apply. |
| `containers[].user` | yes | Run it as this user, whom the image names too. |
| `containers[].user.uid` | yes | The user's number. |
| `containers[].user.gid` | yes | The group's number. |
| `containers[].command` | yes | The container's first process, in place of the image's entrypoint and command. It needs no capability. |
| `cpu_millis` | yes | The most CPU that the sandbox may use, or each container, where the platform can't limit them together. |
| `memory_bytes` | yes | The most memory, likewise. A container finds its limit in `/sys/fs/cgroup/memory.max`. |
| `until_unix_seconds` | yes | The sandbox's hard end, at which its containers exit. If the platform can, have it end the sandbox then, whatever they do. |

**Close it.** Give each container a fresh root and a network namespace of its own. If `main` is alone, no network interface but loopback may be up. Otherwise, all share a network that has nothing else, and find each other there by name. `sandboxd` looks as it starts, and then refuses its session:

- if an interface other than loopback is up, or with companions, if there is a default route or one by a gateway, as in every pod network, even if a policy closes it;
- if it isn't its container's first process, or runs as root;
- if `/sys/fs/cgroup/memory.max` holds no limit;
- if the role's user may write to `/`, `/.pumpkin` or what that holds, or `/pumpkin` holds files already.

It can't see two ways out that you have to close: to the machine that the containers run on, often at the network's first address, and to a name server that answers for public names. Where one sandbox could starve another, limit processes, swap and, if the platform can, disk.

**Give it CPUs of its own** if the platform can. Under a limit alone, it sees all CPUs of its machine, and two tasks that measure speed may both pin themselves to the first, and take twice as long.

**If you make a machine for each sandbox,** have it end by itself, as no delete comes if Pumpkin has died: at the hard end, once `main` has exited, and if no container starts within a time that you choose, such as an hour. `main` exits by itself a minute after the class's `startup_seconds` are over, if no session has come. If you can't, refuse the create, unless a setting of yours allows that by name. Where the platform can't close a container's network as above, make a machine too, and run the containers there with Docker.

**Leave cleaning up to the delete,** which follows however the create ends. At its deadline, even if the driver has died, or at a cancel, its process group gets SIGTERM, and ten seconds later SIGKILL. The delete runs five seconds after a create that failed, which isn't tried again. What the platform makes later runs on, and is paid for. So if it may still carry out a request that timed out, wait until you know.

**Keep what the other calls need,** such as a key, in a file that only this user can read. They run as the same user on the same machine.

## Session

Execute `command` in `container`, and carry its standard input and output, byte by byte and without a terminal. If you can, run it as another user than the image's, such as `65534:65534`, so that the role's commands can't kill it. That takes a kernel that keeps users apart: in gVisor, they can still end the container's first process.

A session can take hours, mostly silent, and a run may hold hundreds at once. So if a small program can carry it, such as `ssh`, let that replace yours. If only a large library can, let one process carry all sessions of a run, behind a small one for each, as [an example](examples/modal/pumpkin-modal) does.

- **When the input ends,** end that of `command`. It then exits, and the sandbox with it.
- **When the connection dies without a word,** have both sides notice within three minutes. Here, the program exits, or the run waits until its deadline. There, the input of `command` ends, and the sandbox with it. If your platform takes longer, the sandbox runs on that long, and is paid for, so tell your users. For `ssh`, set `ServerAliveInterval` here and `ClientAliveInterval` in the `sshd_config` there.
- **When the session is lost,** say why in the last lines on the standard error.

## Delete

Delete the sandbox, return within ten minutes, once it can't run on, and print what was there: `{"found":"db Exited (1) 3 minutes ago"}`, or `{"found":null}` if nothing was.

- **Its containers may have exited,** as each does with its session. Keep what you can of them until the delete, and say how each ended and what it wrote last, by which a person learns why a sandbox was lost.
- **It may come again,** or after a create that made nothing. Before a run, Pumpkin asks to delete `pumpkin.none`, which never exists.
- **Fail if you reach another place,** such as another account. Otherwise a sandbox that runs on counts as gone. So have the settings name the place by something that only it has. Or, as those who share them may each log in to another place, note it in a file at the create, and compare.
- **Keep reading old settings.** A reap passes those in the run's record, not today's.

## Trying it

Run these [examples](examples/README.md) with your configuration: `hello`; `companions` and `assets`, whose results have to count as many `held` as `of`; and `probe` with `--arg companion=true`, which fails if a sandbox isn't closed, be it alone or with a companion. Leave companions idle for five minutes too, and then connect from one to another, as some networks forget a silent peer.

Then see that a sandbox ends without its driver. In a checkout of Pumpkin, `cargo xtask live provider <configuration>` does this, and all but the idle companions:

```sh
id=$(./pumpkin run "$(./pumpkin examples --path probe)" --config my-cloud.toml --arg lasts=true)
./pumpkin ls --runs .pumpkin/runs "$id" # Until it says that the agent works.
kill -KILL "$(cat ".pumpkin/runs/$id/driver.pid")"
sleep 300
./pumpkin reap --runs .pumpkin/runs
```

`reap` prints what your delete still found. If the machine still ran, your program leaves machines behind that somebody pays for.

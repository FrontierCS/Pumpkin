# Administering a controller

Install a controller, manage member access and check that a member reaches it.

For setup and upgrades, follow the instructions for your host in the [AWS](examples/aws/controller/README.md) or [containerd](../deploy/containerd/README.md) deployment guide.

## Installing

Run `pumpkin-admin install` as root on the controller host, once the deployment has put `/etc/pumpkin/controller.toml` there:

```toml
settings = ["cat", "/etc/pumpkin/conf/settings.toml"]
members = ["cat", "/etc/pumpkin/conf/members"]
```

These commands print the controller's settings and its members' list. They run as root, and that of the settings as `pumpkin` too, with no variable but `PATH`. Add `own_machine = true` if the controller has the machine to itself and may [stop it](#the-controllers-own-commands).

The settings are a [configuration](configuration.md) without `[upstreams]`, which each job brings. At their top stand the `envelope` version, `drain` while the controller takes no new job, and `release`, a `pumpkinversion` line, if it updates itself.

Each nonblank line of the members' list holds `<member> <key>`. The key is the ed25519 public key that `ssh` uses on that member's machine, such as `~/.ssh/id_ed25519.pub`. To check individual `<member>.pub` files before assembling the list, run `pumpkin-admin check-members <dir>`.

The installer copies the members' keys first. If a line is invalid or a key appears twice, it rejects the whole list and leaves the installation unchanged. It then sets up the `pumpkin` user, `pumpkin-admin`, systemd units and SSH access for members. Repeating the installation prints only what changed.

## Checking a deployment

From the directory containing a member's launcher, run `./pumpkin ls --controller <name>` with the name from the [client configuration](configuration.md#examples). This checks whether the member can reach the controller and list jobs. On AWS, [check more](examples/aws/controller/README.md#checking-a-deployment).

## The controller's own commands

The installer sets up a systemd timer for each command that the controller runs by itself. A member's `pumpkin ls` names those that fail:

- `pumpkin-admin members` refreshes the members' keys. Run it yourself, as root, to refresh them immediately.
- `pumpkin-admin release`, with `own_machine`, updates the controller to the release that its settings pin.
- `pumpkin-admin idle`, with `own_machine`, powers it off after 30 minutes without a job, a login other than a member's, or a member's request that works on a run. `ls`, `show` and an open page of `view` don't count.

As root, run `pumpkin-admin active --wait` to list the active jobs and wait for them to finish, after draining the controller as its deployment guide says.

# Administering a controller

Install a controller, manage member access and check that a member reaches it.

For setup and upgrades, follow the instructions for your host in the [AWS](../deploy/aws/README.md) or [containerd](../deploy/containerd/README.md) deployment guide.

## Installing

Run `pumpkin-admin install <target> --settings <source>` as root on the controller host. The settings identify the members' list.

| Target       | `--settings`                                         | `members` in `[deployment]`       |
| ------------ | ---------------------------------------------------- | --------------------------------- |
| `ec2`        | ARN of the settings parameter in AWS Systems Manager | ARN of the members parameter      |
| `containerd` | Absolute path to the settings file                   | Absolute path to the members file |

Each nonblank line of the members' list holds `<member> <key>`. The key is the line from that member's `~/.config/pumpkin/ssh/key.pub`. To check individual `<member>.pub` files before assembling the list, run `pumpkin-admin check-members <dir>`.

The installer copies the members' keys first. If a line is invalid or a key appears twice, it rejects the whole list and leaves the installation unchanged. It then sets up the `pumpkin` user, `pumpkin-admin`, `/etc/pumpkin/controller.toml`, systemd units and SSH access for members. Repeating the installation prints only what changed.

## Checking a deployment

From the directory containing a member's launcher, run `./pumpkin ls --controller <name>` with the name from the [client configuration](configuration.md#examples). This checks whether the member can reach the controller and list jobs. On AWS, [check more](../deploy/aws/README.md#checking-a-deployment).

On AWS, `ls` can start a stopped controller.

## The controller's own commands

The installer sets up a systemd timer to refresh members' keys. Run `pumpkin-admin members` to refresh them immediately.

As root, run `pumpkin-admin active --wait` to list the active jobs and wait for them to finish, after draining the controller as its deployment guide says.

### EC2 timers

A timer runs `pumpkin-admin idle` periodically. It powers off the controller after 30 minutes without observing any jobs or SSH sessions. `pumpkin-admin release` updates it to the release pinned in the deployment settings.

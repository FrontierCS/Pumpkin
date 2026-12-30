# Containerd deployment

This page is for the administrator running a team's Pumpkin [controller](../../docs/glossary.md#controller) in one privileged container on a dedicated Linux x86-64 host. Members use the same `pumpkin` commands as on an [EC2 controller](../../docs/examples/aws/controller/README.md), but jobs run on the controller's own containerd and BuildKit daemons without any cloud service.

## Trust

Dedicate the host to the team and keep other workloads off it. Root inside the privileged controller container has root on the host, and every member's jobs run as `pumpkin` with access to the inner containerd socket, so any member or sandbox escape can reach the host.

## Set up

Install containerd (1.7+), BuildKit (0.12+), and `nerdctl` (2.0+, for Compose `additional_contexts` and `cgroup: private`) on a Linux x86-64 host with cgroup v2. Size the host for concurrent builds and runs (each run reserves whole cores).

Clone Pumpkin at the release tag (`git clone --branch <tag> https://github.com/FrontierCS/Pumpkin.git`) and run all Compose commands from `deploy/containerd`:

1. **Pin the release and SSH address.** Create `.env` with the release's `pumpkinversion` line and a reachable host IP (omitting `PUMPKIN_PORT` binds port 2222 on all interfaces; container port rules can bypass host firewalls such as ufw):

   ```dotenv
   PUMPKIN_RELEASE="<url> <sha256>"
   PUMPKIN_PORT=192.0.2.10:2222
   ```

2. **Configure jobs.** Copy the [example settings](settings.toml) with `install --directory --mode=0755 conf` and `install --mode=0644 settings.toml conf/settings.toml`. Compose mounts `conf/` read-only at `/etc/pumpkin/conf`.

3. **Create the member list.** Run `touch conf/members`. An empty file admits nobody; each line is `<member> <ssh-ed25519 public key>` (see [Members](#members)).

Start the controller:

```sh
nerdctl compose up --detach --build
```

The build verifies `PUMPKIN_RELEASE`'s SHA-256. The container runs `pumpkin-install` at each start, before SSH opens. If that fails, inspect `nerdctl compose exec controller journalctl --unit=pumpkin-install`, fix `conf/`, and run `nerdctl compose restart`.

Members add the controller to `~/.config/pumpkin/pumpkin.toml` and run commands from a task repository pinning this or a compatible later release:

```toml
[controllers.lab]
address = "ssh://pumpkin@lab.example.org:2222"
```

## Members

1. The member sends the administrator their ed25519 public key, such as `~/.ssh/id_ed25519.pub`. `ssh-keygen -t ed25519` makes one.
2. The administrator adds `<member> <key>` to `conf/members` and shares the fingerprint of the controller's host key:

   ```sh
   nerdctl compose exec controller ssh-keygen -l -f /etc/ssh/keys/ssh_host_ed25519_key.pub
   ```

3. After a minute, the member connects once, and accepts the host key if its fingerprint is that one:

   ```sh
   ssh ssh://pumpkin@lab.example.org:2222 true
   ```

Removing a line from `conf/members` revokes new connections within a minute. If a member is no longer trusted, rebuild the host (they had root-equivalent access) and have members rotate upstream keys used while they were admitted.

## Upgrade

1. Set `drain = {}` (or `drain = { reason = "upgrading host" }`) at the top level of `conf/settings.toml` (immediately after `envelope`). New jobs are refused while active ones finish; check progress with `./pumpkin ls --controller lab`.
2. Once idle, check out the new tag and update `PUMPKIN_RELEASE` in `.env`. If the tag's `settings.toml` has another `envelope` major than `conf/settings.toml`, rewrite `conf/settings.toml` in its form, keeping your values. Then rebuild without cache so Ubuntu security updates are pulled in: `nerdctl compose build --no-cache && nerdctl compose up --detach`. If replacement interrupted a job, run `./pumpkin reap --controller lab` with the build that started it.
3. Members update their launcher and pin, and their `[controllers.lab]` if its form in [Set up](#set-up) changed. If they come from a release before December 29, 2026, which made a key of its own, list the key that their `ssh` uses, as in [Members](#members). After `./pumpkin ls --controller lab` reaches the new controller, remove `drain`.

To pick up Ubuntu security updates between releases, repeat these steps on the current tag.

### Versions

The settings carry an `envelope` version, `M.m`. The [example settings](settings.toml) are of `4.0`. A job accepts settings of its own major version. A job's `~pumpkin/jobs/<id>/release` names its build, and its `envelope` file names the versions it accepts, such as `^4.0` for 4.0 or any later 4.x.

## Volumes and backups

The container (`pumpkin-controller-1`) runs systemd with its own inner containerd and BuildKit daemons. Compose pins the project name to `pumpkin`, so the volumes that `compose.yaml` names persist across upgrades from any checkout's `deploy/containerd`.

Back up `pumpkin_home` (run records) and `pumpkin_host-key` (pinned SSH host key) after draining and running `nerdctl compose stop`.

## Teardown

Drain active jobs as in [Upgrade](#upgrade). `nerdctl compose down` removes the container and preserves volumes; `nerdctl compose down --volumes` permanently deletes run records, images, and the SSH host key.

# Containerd deployment

This page is for the administrator running a team's Pumpkin [controller](../../docs/glossary.md#controller) in one privileged container on a dedicated Linux x86-64 host. Members use the same `pumpkin` commands as on an [EC2 controller](../aws/README.md), but jobs run on the controller's own containerd and BuildKit daemons without any cloud service.

## Trust

Dedicate the host to the team and keep other workloads off it. Root inside the privileged controller container has root on the host, and every member's jobs run as `pumpkin` with access to the inner containerd socket, so any member or sandbox escape can reach the host.

## Set up

Install containerd (1.7+), BuildKit (0.12+), and `nerdctl` (2.0+, for Compose `additional_contexts` and `cgroup: private`) on a Linux x86-64 host with cgroup v2. Size the host for concurrent builds and runs (each run reserves whole cores).

Clone Pumpkin at the release tag (`git clone --branch <tag> https://github.com/FrontierCS/Pumpkin.git`) and run all Compose commands from `deploy/containerd`:

1. **Pin the release and SSH address.** Create `.env` with the release's `pumpkinversion` line and a reachable host IP (omitting `PUMPKIN_PORT` binds port 2222 on all interfaces; container port rules can bypass host firewalls such as ufw):

   ```dotenv
   PUMPKIN_RELEASE="<tag> <commit> <sha256>"
   PUMPKIN_PORT=192.0.2.10:2222
   ```

2. **Configure jobs.** Copy the [example settings](settings.toml) with `install --directory --mode=0755 conf` and `install --mode=0644 settings.toml conf/settings.toml`. Compose mounts `conf/` read-only at `/etc/pumpkin/conf`. Set `[deployment] name` to 1–16 lowercase letters, digits, or hyphens, starting with a letter and ending with a letter or digit.

3. **Create the member list.** Run `touch conf/members`. An empty file admits nobody; each line is `<member> <ssh-ed25519 public key>` (see [Members](#members)).

Start the controller:

```sh
nerdctl compose up --detach --build
```

The build verifies `PUMPKIN_RELEASE`'s SHA-256 and runs `pumpkin-install` at each start before SSH opens. On failure, inspect `nerdctl compose exec controller journalctl --unit=pumpkin-install`, fix `conf/`, and run `nerdctl compose restart`.

Members add the controller to `~/.config/pumpkin/pumpkin.toml` (without `[controllers.<name>.modal]`, which requires EC2) and run commands from a task repository pinning this or a compatible later release:

<!-- include: deploy/containerd/client.toml -->

<!-- prettier-ignore -->
```toml
[controllers.lab]
address = "lab.example.org:2222"
```

<!-- endinclude -->

## Members

1. The member runs `./pumpkin ls --controller lab` from their task repository; the refusal prints their public key, which they send to the administrator.
2. The administrator adds `<member> <key>` to `conf/members` and shares the controller's SSH host key fingerprint:

   ```sh
   nerdctl compose exec controller ssh-keygen -l -f /etc/ssh/keys/ssh_host_ed25519_key.pub
   ```

3. After a minute, the member retries and verifies the pinned fingerprint (keeping brackets and quotes):

   ```sh
   ssh-keygen -l -F '[lab.example.org]:2222' -f ~/.config/pumpkin/ssh/known_hosts
   ```

Removing a line from `conf/members` revokes new connections within a minute. If a member is no longer trusted, rebuild the host (they had root-equivalent access) and have members rotate upstream keys used while they were admitted.

## Upgrade

1. Set `drain = {}` (or `drain = { reason = "upgrading host" }`) at the top level of `conf/settings.toml` (immediately after `envelope`). New jobs are refused while active ones finish; check progress with `./pumpkin ls --controller lab`.
2. Once idle, check out the new tag and update `PUMPKIN_RELEASE` in `.env`. If the tag's `settings.toml` has another `envelope` major than `conf/settings.toml`, rewrite `conf/settings.toml` in its form, keeping your values. For 3.0, move `[containerd]`'s keys into `[providers.local.containerd]`. Then rebuild without cache so Ubuntu security updates are pulled in: `nerdctl compose build --no-cache && nerdctl compose up --detach`. If replacement interrupted a job, run `./pumpkin reap --controller lab` with the build that started it.
3. After `./pumpkin ls --controller lab` reaches the new controller, remove `drain`.

To pick up Ubuntu security updates between releases, repeat these steps on the current tag.

### Versions

The settings carry an `envelope` version, `M.m`. The [example settings](settings.toml) are of `3.0`. A job accepts settings of its own major version. A job's `~pumpkin/jobs/<id>/release` names its build, and its `envelope` file names the versions it accepts, such as `^3.0` for 3.0 or any later 3.x.

## Volumes and backups

The container (`pumpkin-controller-1`) runs systemd with its own inner containerd and BuildKit daemons. Compose pins the project name to `pumpkin`, so these volumes persist across upgrades from any checkout's `deploy/containerd`:

<!-- include: deploy/containerd/compose.yaml#controller-volumes -->

<!-- prettier-ignore -->
```yaml
- containerd:/var/lib/containerd
- buildkit:/var/lib/buildkit
- home:/home
- host-key:/etc/ssh/keys
```

<!-- endinclude -->

Back up `pumpkin_home` (run records) and `pumpkin_host-key` (pinned SSH host key) after draining and running `nerdctl compose stop`.

## Teardown

Drain active jobs as in [Upgrade](#upgrade). `nerdctl compose down` removes the container and preserves volumes; `nerdctl compose down --volumes` permanently deletes run records, images, and the SSH host key.

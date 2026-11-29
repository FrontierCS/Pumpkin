# Docker deployment

This page is for the administrator who runs a team's Pumpkin [controller](../../docs/glossary.md#controller) in one privileged container on a dedicated Linux x86-64 host. Members use the same `pumpkin run`, `wait`, `ls`, `cancel`, `view`, and `reap` commands as on an [EC2 controller](../aws/README.md). Jobs use only the Docker provider on the controller's own engine, so they need no cloud service.

## Trust

Dedicate a machine or VM to the team and keep other workloads off it. Root inside the privileged controller container has root access to the host. Every member's jobs run as the `pumpkin` user, whose `docker` group grants that access, so any member can reach the whole host. A sandbox escape on the inner engine can too, whereas on EC2 the equivalent escape reaches only the sandbox's own instance.

## Set up

Install Docker Engine with the Compose and Buildx plugins on a host with cgroup v2. The controller gives one build slot to each two CPUs, and each run reserves whole cores for its sandboxes. A job refuses to build above 85% disk use. So size the host for the builds and runs you want at once. The EC2 controller's default is 16 vCPUs with a 1,000 GiB data volume.

Clone Pumpkin at the tag of the release to deploy, for example with `git clone --branch <tag> https://github.com/FrontierCS/Pumpkin.git`. From the checkout root, run `cd deploy/docker`. Run all Compose commands on this host from that directory.

1. **Pin the release and choose an SSH address.** Omitting `PUMPKIN_PORT` publishes SSH at port 2222 on every host address. Replace the three fields in `PUMPKIN_RELEASE` with the complete line of that release's `pumpkinversion` asset. Create `.env` with the settings below, using an IP address on the host that members can reach:

   ```dotenv
   PUMPKIN_RELEASE="<tag> <commit> <sha256>"
   PUMPKIN_PORT=192.0.2.10:2222
   ```

   Choose the binding carefully on a publicly addressed host, because Docker's port publishing rules take effect ahead of host firewalls such as ufw. See the [Docker port reference](https://github.com/docker/cli/blob/7287ab389066e1e8eefa94e240d013fd93d37ea0/docs/reference/commandline/run.md#L349-L352) and [GitLab's example binding](https://gitlab.com/gitlab-org/omnibus-gitlab/-/blob/9b9a2e883910b2f996fd23f4845435e0cdc71550/doc/docker/README.md#L339-L353).

2. **Configure jobs.** Run `install --directory --mode=0755 conf` and `install --mode=0644 settings.toml conf/settings.toml` to copy the [example settings](settings.toml). Compose mounts `conf/` read-only at `/etc/pumpkin/conf`, so the example's members list, `/etc/pumpkin/conf/members`, is `conf/members` on the host. Under `[deployment]`, set the controller's name: 1–16 lowercase letters, digits, or hyphens, starting with a letter and ending with a letter or digit.

3. **List the member keys.** Run `touch conf/members`. An empty file admits nobody. For each machine, enter the member's name, a space, and their full `ssh-ed25519` public key on one line. A member's first connection prints the key, as described under [Members](#members).

Start the controller from this directory:

```sh
docker compose up --detach --build
```

The build verifies the pinned release's SHA-256. At each start, `pumpkin-admin install docker` sets up the `pumpkin` user, lingering, SSH settings, member keys, and boot cleanup before SSH accepts connections. Read its log with `docker compose exec controller journalctl --unit=pumpkin-install`. If installation fails, correct `conf/` and run `docker compose restart`.

Each member adds the controller's address to `~/.config/pumpkin/pumpkin.toml`, replacing `lab.example.org:2222` with the host and published port. Client commands run from a task repository whose `.pumpkinversion` pins this release or a compatible later one. See `./pumpkin help config` for the configuration reference. They add no `[controllers.<name>.modal]` table, because Modal needs an EC2 controller:

<!-- include: deploy/docker/client.toml -->

<!-- prettier-ignore -->
```toml
[controllers.lab]
address = "lab.example.org:2222"
```

<!-- endinclude -->

## Members

1. The member runs `./pumpkin ls --controller lab` from their task repository, substituting their configured controller name. An unregistered key is refused, as expected, with the public key printed. The member gives that key to the administrator.
2. The administrator adds the key to `conf/members` under the member's name and gives the member the SSH host key fingerprint from the controller:

   ```sh
   docker compose exec controller ssh-keygen -l -f /etc/ssh/keys/ssh_host_ed25519_key.pub
   ```

3. After a minute, the member retries the command. They compare the fingerprint with the one their client pinned, substituting the host and port from their configuration and keeping the brackets and quotes:

   ```sh
   ssh-keygen -l -F '[lab.example.org]:2222' -f ~/.config/pumpkin/ssh/known_hosts
   ```

To revoke a key, the administrator removes its line, and the controller refuses new connections with that key within a minute. If a member is no longer trusted, rebuild the host, since they had root access to it.

## Upgrade

1. Set `draining = true` at the top level of `conf/settings.toml`, on the line after `envelope`, since a key after a table header belongs to that table. The controller refuses new jobs and lets active jobs finish. Follow them from a member's task repository with `./pumpkin ls --controller lab`, using the configured name.
2. Once all jobs finish, check out the new release tag and update `PUMPKIN_RELEASE` in `.env`. Replacing the container loses any job still active, and the next boot reaps its sandboxes. Run `docker compose build --no-cache && docker compose up --detach`.
3. Once a member's `./pumpkin ls --controller lab` reaches the replacement, set `draining = false` to accept jobs again.

The controller uses Ubuntu 24.04 and the Docker packages pinned in `deploy/controller/install.sh`. Other packages come from a snapshot of Ubuntu's archive with the security updates available at build time. A cached package layer keeps its old packages, so the procedure above builds with `--no-cache`. To pick up security fixes between releases, follow it at the current release. See [Docker's build guide](https://github.com/docker/docs/blob/8ee67d493eb4901b1d27b8d4c1a901f467a071cd/content/manuals/build/building/best-practices.md?plain=1#L107-L118).

## Volumes and backups

The container, `pumpkin-controller-1`, runs systemd and its own Docker engine, apart from the host's. Its `/run`, `/run/lock`, and `/tmp` are tmpfs mounts, emptied at each restart.

Compose keeps the engine's stores, members' homes and run records, and the SSH host key at these mounts when it replaces the container:

<!-- include: deploy/docker/compose.yaml#controller-volumes -->

<!-- prettier-ignore -->
```yaml
- docker:/var/lib/docker
- containerd:/var/lib/containerd
- home:/home
- host-key:/etc/ssh/keys
```

<!-- endinclude -->

`compose.yaml` names the project `pumpkin`, so the volumes are `pumpkin_docker`, `pumpkin_containerd`, `pumpkin_home`, and `pumpkin_host-key`, whichever checkout runs Compose. So a Compose command in the `deploy/docker` directory of any Pumpkin checkout on the host acts on the live controller.

The home volume holds the run records, and the host-key volume the SSH host key that every member's client has pinned. Back both up after draining and running `docker compose stop`, as in [Docker's volume backup instructions](https://docs.docker.com/engine/storage/volumes/#back-up-restore-or-migrate-data-volumes).

## Teardown

Drain and wait for active jobs as in [Upgrade](#upgrade). `docker compose down` removes the controller and keeps its volumes. `docker compose down --volumes`, from any checkout, also deletes the run records, images, and SSH host key, and cannot be undone, so back up any volumes you need first.

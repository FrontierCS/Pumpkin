# The Docker provider

This guide is for whoever runs Pumpkin's sandboxes in Docker, on this machine or on another that `ssh` reaches.

It needs Docker 25.0.5 or newer on both sides, on Linux x86-64 with cgroup v2, and a registry that BuildKit pushes to and the daemon pulls from. For a daemon on this machine, one on `localhost` will do:

```sh
docker run --detach --restart always --publish 127.0.0.1:5000:5000 registry:2
docker info --format '{{.ID}}'
```

The second command prints the ID for `daemon` below, by which Pumpkin never looks for its sandboxes on another daemon.

```toml
[buildkit]
host = "unix:///run/buildkit/buildkitd.sock"

[registries.here]
address = "localhost:5000"

[providers.box.program]
program = "pumpkin-docker"
images = { registry = "here", repository = "pumpkin/roles" }
settings = { daemon = "<the daemon's ID>" }

[providers.box.program.classes.small]
cpu_millis = 4000
memory_bytes = 4294967296
startup_seconds = 60
```

Docker pulls the images itself. So if the registry needs a login, name its helper in `~/.docker/config.json` too: `{ "credHelpers": { "<address>": "<credential_helper>" } }`.

For another daemon, add `host`, as `docker --host` takes it, such as `"ssh://box"`. Set `ServerAliveInterval 30` for it in `~/.ssh/config` here, and `ClientAliveInterval 30` in its `sshd_config`. Otherwise, if one machine dies, a run waits for its sandboxes until its deadline, or they stay until their hard end. Name what `docker` or `ssh` needs of your environment, such as `SSH_AUTH_SOCK`, in the provider's `environment`.

- **An escape** from a sandbox reaches the daemon's machine.
- **CPU and memory:** nothing sets aside what a class offers, and `main` and each [companion](../../../docs/glossary.md#companion) may each use all that the role asks for. Each sees all of the machine's CPUs, so two tasks that pin themselves to the first share it.
- **Disk:** nothing limits what a sandbox writes, so one can fill the daemon's disk for all. The images stay too, until you remove them with `docker rmi`.
- **Networks:** each sandbox with companions takes one, and Docker has room for some 30. For more, give the daemon a free range in its `/etc/docker/daemon.json`, and restart it:

  ```json
  { "default-address-pools": [{ "base": "10.200.0.0/16", "size": 26 }] }
  ```

- **Proxies:** no container gets those of `~/.docker/config.json` or its image. Set them in the role's `env`.

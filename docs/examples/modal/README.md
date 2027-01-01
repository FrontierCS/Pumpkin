# Sandboxes on Modal

For whoever runs Pumpkin's drivers and wants sandboxes on [Modal](https://modal.com), such as for its GPUs. `pumpkin-modal` is a [provider's program](../../provider-programs.md) in one file. Copy it and change it.

It starts with `python3` 3.9 or newer, and gets Modal's SDK by [`uv`](https://docs.astral.sh/uv/) from PyPI, once on each machine. On the driver's machine, a sandbox takes two seconds of CPU, 40 MB while it starts and again while it ends, and 1 MB while it runs.

Those 40 MB are the SDK's, so one process carries all sessions of a run. The first session starts it, and it ends with the last. Each session keeps a shell of its own, which waits for its end. If the process dies, the run loses the sandboxes that it has then, each with that reason, and the next one starts another.

## Setting it up

1. On the driver's machine, log in to your workspace with `uvx modal token new`, which writes `~/.modal.toml`. Make an environment for the sandboxes with `uvx modal environment create pumpkin`.
2. If the registry needs a login, give Modal one in a [secret](https://modal.com/docs/guide/existing-images#load-images-from-private-registries) of that environment. For ECR, it can name a role that [Modal assumes](https://modal.com/docs/guide/oidc-integration), as that of the [controller on AWS](../aws/controller/images.tf), and then holds no key:

```sh
uvx modal secret create --env=pumpkin pumpkin-registry AWS_ROLE_ARN=arn:aws:iam::123456789012:role/modal-pull AWS_REGION=us-west-1
```

3. Write `pumpkin.toml`:

```toml
[buildkit]
host = "unix:///run/buildkit/buildkitd.sock"

[registries.aws]
address = "123456789012.dkr.ecr.us-west-1.amazonaws.com"
credential_helper = "ecr-login"

[providers.modal.program]
program = "/opt/pumpkin/pumpkin-modal"
images = { registry = "aws", repository = "pumpkin/roles" }
settings = { environment = "pumpkin", secret = "pumpkin-registry" }
files = { config = "~/.modal.toml" }

[providers.modal.program.classes.small]
cpu_millis = 2000
memory_bytes = 4294967296
startup_seconds = 600

[providers.modal.program.classes.t4]
cpu_millis = 4000
memory_bytes = 17179869184
startup_seconds = 1800
gpu = { model = "Tesla T4", count = 1 }
settings = { gpu = "T4" }
```

The provider's `settings`:

- `environment`: the environment's name.
- `secret`: the name of the secret, if the registry needs one.
- `profile`: the login's name in the file, if not the active one.

And a class's:

- `gpu`: what to ask [Modal](https://modal.com/docs/guide/gpu) for, such as `"A100-80GB:2"` for two. The `gpu` beside `settings` is what a role finds.
- `region`: [where](https://modal.com/docs/guide/region-selection), such as `"us-west"`. Modal charges more for a choice. Without one, a sandbox may be far from the driver, and each transfer slower.

`startup_seconds` includes the import of an image that Modal hasn't seen, and the wait for a GPU, which the SDK gives up after 21 minutes.

On [a controller](../../controller.md), put the same tables under `[controllers.<name>.providers.modal.program]`, with a registry of the controller's. Each member brings a login of their own, and any other member's job can read it while theirs runs. So give a file of its own to a login that reaches no more than it has to.

## What keeps a sandbox in

Modal runs each container in [gVisor](https://modal.com/docs/guide/sandboxes), as root, and lets a sandbox with companions look up public names. So the program puts a static BusyBox into each image, by which a container starts: it deletes every route but those to the sandbox's others, and then drops to the role's user. Alone, a sandbox has no network at all.

- **The role's user can end its own sandbox.** gVisor lets it kill the first process of a container.
- **Modal's own variables and files,** such as `MODAL_TASK_ID` and `/__modal`, are there to read. They hold no login.
- **Whoever has the login** can do all that it allows in the workspace, beyond the one environment.

## How a sandbox ends

- **Its session ends,** or its driver does: at once.
- **The driver's machine falls silent:** within three minutes.
- **Its time is over.** Modal runs none for longer than 24 hours, and the program refuses a run that may last longer.
- **Modal moves or loses its machine.** The run then has the reason that Modal gave.

Each delete asks Modal for the sandbox by its ID. `~/.cache/pumpkin-modal` has the environment that each was made in, so that a delete with another login fails.

## Keeping it current

To take a newer SDK, change its version in the program's first lines, and delete those of the others. `uv tree --script pumpkin-modal` then shows which to name in their place. Companions are still an experiment of Modal's, so try them again.

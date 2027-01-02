# Configuration

Configure providers, controllers and model upstreams in `pumpkin.toml`.

`./pumpkin` reads the `pumpkin.toml` beside it, or else your own, `~/.config/pumpkin/pumpkin.toml`. `--config` names another. It reads one file, and merges nothing. Where a path in it isn't absolute, it begins with `~/` or is relative to the file's directory.

A configuration takes one of three forms, and each may add `[upstreams.<name>]`:

- For local runs, `[buildkit]` with one provider, of kind `containerd`, alone, and `[registries.<name>]` only for private base images. To use local and remote providers on one machine, keep a file for each and choose with `--config`.
- For remote providers, `[buildkit]` with `[registries.<name>]` and providers of kind `program`.
- For a controller's runs, `[controllers.<name>]`.

## Examples

The [example containerd configuration](examples/containerd.toml) runs workflows on local containerd and BuildKit.

A machine whose runs go to a cloud, by [a program for it](provider-programs.md):

```toml
[buildkit]
host = "unix:///run/buildkit/buildkitd.sock"

[registries.team]
address = "registry.example"
credential_helper = "example-login"

[providers.cloud.program]
program = "https://example.org/pumpkin-cloud-1.2 7e12e5df4bae12cb21581ba157ced20e1986a0508dd10d0e8a4ab9a4cf94e85c"
images = { registry = "team", repository = "pumpkin/roles" }
settings = { zone = "b" }

[providers.cloud.program.classes.cpu]
cpu_millis = 8000
memory_bytes = 14000000000
startup_seconds = 600
cpu_features = ["avx2"]
settings = { size = "large" }

[upstreams.gateway]
url = "https://gateway.example/v1"
key_file = "gateway-key"

[[upstreams.gateway.models]]
name = "model-a"
upstream_name = "provider/model-a"
usd_per_mtok = { input = 1.25, cached = 0.125, cache_write = 1.5625, output = 10 }
```

A team whose runs go to its controllers, and place roles on a provider of its own there. It commits the file beside `./pumpkin`, and the provider's program with it. A member then needs only the files that it names, and no key of an upstream that none of their runs uses:

```toml
[controllers.lab]
address = "ssh://pumpkin@lab.example.org:2222"

[controllers.lab.providers.gpus.program]
program = "./providers/pumpkin-cloud"
images = { registry = "team", repository = "pumpkin/roles" } # A registry of the controller's.
settings = { project = "lab" }
files = { login = "~/.config/cloud/login" }

[controllers.lab.providers.gpus.program.classes.a100]
cpu_millis = 8000
memory_bytes = 68719476736
startup_seconds = 1800
gpu = { model = "NVIDIA A100-SXM4-80GB", count = 1 }
settings = { machine = "a100-80" }

[controllers.desk] # Stops itself when idle.
address = "ssh://pumpkin@192.168.1.10"
start = ["wakeonlan", "01:23:45:67:89:ab"]

[upstreams.gateway]
url = "https://gateway.example/v1"
key_file = "~/.config/lab/gateway-key"
models = [{ name = "model-a", upstream_name = "provider/model-a" }]
```

The controller's administrator gives you its `address`, and its `start` if it has one. `ssh <address> true` must connect without a question, as `pumpkin` never asks one: accept the controller's host key once, and keep a key that has a passphrase in `ssh-agent`. Pumpkin runs the programs that a configuration names, so take none from a stranger.

## Keys

A key's path joins the names of the tables that hold it with `.`, and `[]` stands for each entry of a list. A required key is required in its table.

<!-- prettier-ignore -->
| Key | Required | Meaning |
| --- | --- | --- |
| `buildkit` |  | A standalone BuildKit daemon, reached through `buildctl`, that builds every provider's images. |
| `buildkit.host` | yes | The daemon's address: `unix://<absolute-path>`, such as `unix:///run/buildkit/buildkitd.sock`, or `tcp://<host>:<port>`. |
| `controllers` |  | The person's controllers, by a name that the person chooses. |
| `controllers.<name>.address` | yes | The address of its sshd. `ssh://[user@]host[:port]`, as `ssh` takes it. Your `ssh` configuration applies, so the host may be one that it names. |
| `controllers.<name>.providers` |  | The person's own providers, by name, which their runs there may place roles on too. Each is a table `program` with the keys of `providers.<name>.program`. Its `images` are in one of the controller's `registries`. A controller that runs its roles on containerd takes none. |
| `controllers.<name>.start` |  | The command that starts its machine, if that is off at times. While the address doesn't answer, every command but `ls` and `show` runs it again and again, so it has to succeed, and change nothing, while the machine runs or still stops. It gets no terminal, and is killed after a minute. A command's program and arguments. The program is not empty, and nothing holds a NUL byte. |
| `providers` |  | The providers that the machine's runs may place roles on, by name, each under the key of its kind. |
| `providers.<name>.containerd` |  | Either: Sandboxes on the machine's containerd daemon. Its one class, `container`, offers the machine's online CPUs and its memory, the CPU flags that /proc/cpuinfo lists for every CPU, no CPU model, and no GPU. |
| `providers.<name>.containerd.namespace` |  | The containerd namespace, which BuildKit's containerd worker shares. Defaults to `pumpkin`. |
| `providers.<name>.containerd.socket` |  | The absolute path of the daemon's Unix socket. Defaults to `/run/containerd/containerd.sock`. |
| `providers.<name>.program` |  | Or: Sandboxes that a program makes. |
| `providers.<name>.program.program` | yes | The program, which is one file: its path, such as `./my-cloud`, the name of one that Pumpkin holds, or `https://<address> <SHA-256>`. Each run keeps the copy that it began with. |
| `providers.<name>.program.images` | yes | Where the images of the sandboxes are. |
| `providers.<name>.program.images.registry` | yes | The `[registries.<name>]` that holds them, which the provider's platform pulls them from. A name made of a-z, 0-9, `_` and `-`, starting with a letter. |
| `providers.<name>.program.images.repository` | yes | The repository of role images, such as `pumpkin/roles`. An OCI repository name. |
| `providers.<name>.program.classes` | yes | The classes of sandbox that the provider offers roles, by name. |
| `providers.<name>.program.classes.<name>.cpu_millis` | yes | The most CPU that a role placed in the class may need, in thousandths of a CPU. |
| `providers.<name>.program.classes.<name>.memory_bytes` | yes | The most memory that a role placed in the class may need, in bytes. |
| `providers.<name>.program.classes.<name>.startup_seconds` | yes | How long a sandbox's start may take, with the first pull of its image. In whole seconds. |
| `providers.<name>.program.classes.<name>.cpu_features` |  | Its CPU's flags. Without it, the class states none. A CPU's flag, as `/proc/cpuinfo` names it, such as `avx512f`: lowercase ASCII letters, digits and `_`, at least one. |
| `providers.<name>.program.classes.<name>.cpu_model` |  | Its CPU's model, if it always has that one. The class then takes only roles that need it. A CPU's model, as `/proc/cpuinfo` names it in `model name`, such as `AMD EPYC 7R13 Processor`: not empty, and with no control character. |
| `providers.<name>.program.classes.<name>.gpu` |  | The GPUs of each sandbox. The class then takes only roles that need them. The program knows what to ask its platform for by the class's `settings`. |
| `providers.<name>.program.classes.<name>.gpu.count` | yes | How many of them each sandbox has. |
| `providers.<name>.program.classes.<name>.gpu.model` | yes | What each of them is, the same for all. A GPU's model, as `nvidia-smi` names the device, such as `NVIDIA H100 80GB HBM3`: not empty, and with no control character. |
| `providers.<name>.program.classes.<name>.settings` |  | What the program is told for a sandbox of the class, over the provider's own settings. |
| `providers.<name>.program.classes.<name>.usd_per_hour` |  | What a sandbox costs. With it, `ls` and a run's summary price the class's sandboxes. A price in US dollars an hour, to the millionth of a dollar, such as `0.3672`: what an operator says a sandbox costs, which a run's record keeps beside the time it ran. |
| `providers.<name>.program.companions` |  | Whether it can start a runner's companions. Without it, none is placed there that has some, and the program is never asked for more than one container. Defaults to `false`. |
| `providers.<name>.program.environment` |  | The variables of this machine's environment that it gets, beside HOME and PATH. |
| `providers.<name>.program.files` |  | The paths of the files that it reads, such as one with a login, each by the setting that tells it the path. |
| `providers.<name>.program.settings` |  | What it is told with each call, as its guide says. Any user of the machine can read them, so put a secret into one of its `files`. |
| `registries` |  | The OCI registries that remote providers' images are pushed to, and those that a build has to log in to for a base image, by name. |
| `registries.<name>.address` | yes | Where its images are pushed and pulled, over HTTPS, or HTTP to one on this machine. An OCI registry's `host` or `host:port`, with no scheme or path, such as `ghcr.io`. Hostnames are lowercase and IPv6 literals are canonicalized. |
| `registries.<name>.cache` |  | A repository for shared build-context images. An OCI repository name. |
| `registries.<name>.credential_helper` |  | The credential helper that gives its logins. The suffix of a Docker credential helper, `docker-credential-<name>` on `PATH`, such as `pass`. |
| `upstreams` |  | The upstreams that a workflow's model route may reach, by name. Each entry of a route reaches the one upstream that serves every model it allows. |
| `upstreams.<name>.url` | yes | The base URL of its API: the URL of the API's endpoint without the endpoint's own path, such as `https://api.anthropic.com/v1` for Anthropic's Messages API. It is https, or http to a loopback IP address, such as 127.0.0.1 but not localhost. It has no query or fragment, and loses a trailing `/`. |
| `upstreams.<name>.key_file` | yes | The path of the file that holds its key. The route sends the key in the header that its API takes for it. A controller's job is sent the keys alone that its run uses. |
| `upstreams.<name>.models` | yes | The models it serves. No model is listed twice, under one upstream or two. |
| `upstreams.<name>.models[].name` | yes | The name that a route allows. The name of a model the model provider serves: one word. |
| `upstreams.<name>.models[].upstream_name` | yes | The name that the upstream takes for it. The name of a model the model provider serves: one word. |
| `upstreams.<name>.models[].usd_per_mtok` |  | What the model's tokens cost. A model without it has no cost, nor has one whose responses report a kind of token that its prices lack. Each kind's price, in US dollars a million tokens. |
| `upstreams.<name>.models[].usd_per_mtok.input` | yes | The input that the upstream neither read from its cache nor wrote to it. |
| `upstreams.<name>.models[].usd_per_mtok.output` | yes | The output, reasoning included. |
| `upstreams.<name>.models[].usd_per_mtok.cache_write` |  | The input that the upstream wrote to its cache. |
| `upstreams.<name>.models[].usd_per_mtok.cached` |  | The input that the upstream read from its cache. |
| `upstreams.<name>.idle_read_timeout_seconds` |  | The longest a single upstream read may wait, in seconds. The request deadline still applies. Defaults to `300`, 5 minutes. |

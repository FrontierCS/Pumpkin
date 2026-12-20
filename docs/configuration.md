# Configuration

This page is for the operator. It gives the keys of the [machine's configuration](running.md#the-machines-configuration), with examples.

A configuration takes one of three forms, and each may add `[upstreams.<name>]`:

- For local runs, `[buildkit]` with one provider, of kind `containerd`, alone, and no `[registries]`.
- For remote providers, `[buildkit]` with `[registries.<name>]`, providers of kinds `ec2` and `modal`, and `[gateway]` for `ec2`. BuildKit exports each provider's images to the registry that its `images` names, for its sandboxes to pull.
- For a controller's runs, `[controllers.<name>]`.

## Examples

The [example containerd configuration](examples/containerd.toml) runs workflows on local containerd and BuildKit.

A machine whose runs go to EC2 and Modal:

```toml
[buildkit]
host = "unix:///run/buildkit/buildkitd.sock"

[registries.aws]
address = "123456789012.dkr.ecr.us-west-1.amazonaws.com"
credential_helper = "ecr-login"

[providers.aws.ec2]
region = "us-west-1"

[providers.aws.ec2.images]
registry = "aws"
roles = "pumpkin/roles"
sandboxd = "pumpkin/sandboxd"

[providers.aws.ec2.timer]
group = "pumpkin"
role_arn = "arn:aws:iam::123456789012:role/pumpkin-timer"

[providers.aws.ec2.classes.cpu]
template = "lt-0123456789abcdef0"
version = 1
vcpus = 8
memory_mib = 16384
cpu_features = ["avx2"]

[providers.gpus.modal]
profile = "pumpkin"
dials_from = "203.0.113.7"

[providers.gpus.modal.images]
registry = "aws"
repository = "pumpkin/roles"
secret = "pumpkin-registry"

[providers.gpus.modal.classes.a100]
gpu = "A100-80GB"
gpu_model = "NVIDIA A100-SXM4-80GB"
cpu_millis = 8000
memory_bytes = 68719476736
startup_seconds = 1800

[gateway]
private = "172.31.0.10:7433"

[upstreams.gateway]
url = "https://gateway.example/v1"
key_file = "gateway-key"

[[upstreams.gateway.models]]
name = "model-a"
upstream_name = "provider/model-a"
usd_per_mtok = { input = 1.25, cached = 0.125, cache_write = 1.5625, output = 10 }
```

A machine whose runs go to the person's controllers, one with Modal:

```toml
[controllers.alice]
region = "us-west-1"

[controllers.alice.modal]
profile = "pumpkin"

[controllers.alice.modal.classes.a100]
gpu = "A100-80GB"
gpu_model = "NVIDIA A100-SXM4-80GB"
cpu_millis = 8000
memory_bytes = 68719476736
startup_seconds = 1800

[controllers.lab]
address = "lab.example.org:2222"
```

## Keys

A key's path joins the names of the tables that hold it with `.`, and `[]` stands for each entry of a list. A required key is required in its table.

<!-- snapshot: configuration-keys -->

<!-- prettier-ignore -->
| Key | Required | Meaning |
| --- | --- | --- |
| `buildkit` |  | A standalone BuildKit daemon, reached through `buildctl`, that builds every provider's images. |
| `buildkit.host` | yes | The daemon's address: `unix://<absolute-path>`, such as `unix:///run/buildkit/buildkitd.sock`, or `tcp://<host>:<port>`. |
| `registries` |  | The OCI registries of remote providers' images, by name. Each `<name>`: A name: at most 64 characters of a-z, 0-9, `_` and `-`, starting with a letter. |
| `registries.<name>.address` | yes | Where its images are pushed and pulled. An OCI registry's `host` or `host:port`, with no scheme or path, such as `ghcr.io` or an ECR endpoint. Hostnames are lowercase and IPv6 literals are canonicalized. |
| `registries.<name>.credential_helper` |  | The credential helper that gives its logins. The suffix of a Docker credential helper, `docker-credential-<name>` on `PATH`, such as `ecr-login` or `gcr`. |
| `registries.<name>.cache` |  | A repository for shared build-context images. An OCI repository name. |
| `providers` |  | The providers that the machine's runs may place roles on, by name, each under the key of its kind. Each `<name>`: A name: at most 64 characters of a-z, 0-9, `_` and `-`, starting with a letter. |
| `providers.<name>.containerd` |  | Either: Sandboxes on the machine's containerd daemon. Its one class, `container`, offers the machine's online CPUs and its memory, the CPU flags that /proc/cpuinfo lists for every CPU, no CPU model, and no GPU. |
| `providers.<name>.containerd.socket` |  | The absolute path of the daemon's Unix socket. Defaults to `/run/containerd/containerd.sock`. |
| `providers.<name>.containerd.namespace` |  | The containerd namespace, which BuildKit's containerd worker shares. Defaults to `pumpkin`. |
| `providers.<name>.ec2` |  | Or: Sandboxes on EC2 instances of their own, in the envelope that its settings name, which dial the private address of `[gateway]`. The provider runs AWS CLI v2 as `aws` from `PATH`, with the credentials that `aws` finds, such as the instance's role. |
| `providers.<name>.ec2.region` | yes | The envelope's AWS region, which every call names. An AWS region, such as `us-west-1`. |
| `providers.<name>.ec2.classes` | yes | The classes of sandbox that the provider offers roles, by name. Each `<name>`: A name: at most 64 characters of a-z, 0-9, `_` and `-`, starting with a letter. |
| `providers.<name>.ec2.classes.<name>.template` | yes | The launch template of the class's instances. |
| `providers.<name>.ec2.classes.<name>.version` | yes | The launch template's version. |
| `providers.<name>.ec2.classes.<name>.vcpus` | yes | The instance's CPU count, all of which the class offers. |
| `providers.<name>.ec2.classes.<name>.memory_mib` | yes | The instance's memory in MiB, of which the class keeps some for the instance. |
| `providers.<name>.ec2.classes.<name>.cpu_features` |  | Its CPU's flags. Without it, the class states no flag. A CPU's flag, as `/proc/cpuinfo` names it, such as `avx512f`: lowercase ASCII letters, digits and `_`, at least one. |
| `providers.<name>.ec2.classes.<name>.cpu_model` |  | Its CPU's model. A class that states a model is offered only to roles that need it. Without it, the class states no model. A CPU's model, as `/proc/cpuinfo` names it in `model name`, such as `AMD EPYC 7R13 Processor`: not empty, and with no control character. |
| `providers.<name>.ec2.classes.<name>.usd_per_hour` |  | What an instance costs. With it, `ls` and a run's summary price the class's sandboxes. A price in US dollars an hour, to the millionth of a dollar, such as `0.3672`, at most 1000000: what an operator says a sandbox costs, which a run's record keeps beside the time it ran. |
| `providers.<name>.ec2.classes.<name>.startup_seconds` |  | How long an instance's start may take, its images' pulls included. A leased runner has as long again to be frozen and collected once its lease ends. How many seconds a sandbox's start may take, at most a day. Defaults to 29 minutes. |
| `providers.<name>.ec2.images` | yes | Where the envelope's images are. |
| `providers.<name>.ec2.images.registry` | yes | The `[registries.<name>]` that holds them. A name: at most 64 characters of a-z, 0-9, `_` and `-`, starting with a letter. |
| `providers.<name>.ec2.images.roles` | yes | The repository of role images, such as `pumpkin/roles`. An OCI repository name. |
| `providers.<name>.ec2.images.sandboxd` | yes | The repository of `sandboxd` images, such as `pumpkin/sandboxd`. An OCI repository name. |
| `providers.<name>.ec2.timer` | yes | The sandboxes' timer, which terminates each instance at its run's hard end. |
| `providers.<name>.ec2.timer.group` | yes | The `EventBridge` Scheduler group that holds its schedules. |
| `providers.<name>.ec2.timer.role_arn` | yes | The ARN of the role that its schedules terminate instances with. The ARN of an IAM role, such as `arn:aws:iam::123456789012:role/pumpkin-timer`. |
| `providers.<name>.modal` |  | Or: Sandboxes in a Modal workspace, each behind Modal's TLS tunnel. The provider runs pumpkin-modal.py with `uv` from `PATH`. |
| `providers.<name>.modal.profile` | yes | The profile of Modal's configuration file whose token reaches the workspace. |
| `providers.<name>.modal.config` |  | The absolute path of Modal's configuration file. Absent, Modal reads its own, ~/.modal.toml. |
| `providers.<name>.modal.images` | yes | Where Modal imports images from. |
| `providers.<name>.modal.images.registry` | yes | The `[registries.<name>]` that holds them. A name: at most 64 characters of a-z, 0-9, `_` and `-`, starting with a letter. |
| `providers.<name>.modal.images.repository` | yes | The repository of role images in that registry, such as `pumpkin/roles`. An OCI repository name. |
| `providers.<name>.modal.images.secret` |  | The Modal secret for a private registry. |
| `providers.<name>.modal.dials_from` | yes | This machine's public IPv4 address, from which alone the sandboxes' tunnels take connections. |
| `providers.<name>.modal.classes` | yes | The classes of sandbox that the provider offers roles, by name. Each `<name>`: A name: at most 64 characters of a-z, 0-9, `_` and `-`, starting with a letter. |
| `providers.<name>.modal.classes.<name>.gpu` |  | The GPU, as Modal names it, such as `H100!`, or `A100-80GB:2` for two. A class with a GPU is offered only to roles that need its GPUs. |
| `providers.<name>.modal.classes.<name>.gpu_model` |  | The GPU's model, given with `gpu`. A GPU's model, as `nvidia-smi` names the device, such as `NVIDIA H100 80GB HBM3`: not empty, and with no control character. |
| `providers.<name>.modal.classes.<name>.cpu_millis` | yes | The most CPU that a role placed in the class may need, in thousandths of a CPU. |
| `providers.<name>.modal.classes.<name>.memory_bytes` | yes | The most memory that a role placed in the class may need, in bytes. |
| `providers.<name>.modal.classes.<name>.startup_seconds` | yes | How long a sandbox's start may take. A leased runner has as long again to be frozen and collected once its lease ends. How many seconds a sandbox's start may take, at most a day. |
| `providers.<name>.modal.classes.<name>.usd_per_hour` |  | What a sandbox costs. With it, `ls` and a run's summary price the class's sandboxes. A price in US dollars an hour, to the millionth of a dollar, such as `0.3672`, at most 1000000: what an operator says a sandbox costs, which a run's record keeps beside the time it ran. |
| `gateway` |  | Where the gateway meets the sandboxes that dial it over a network. |
| `gateway.private` |  | This machine's address on the envelope's network, with a port that the envelope's security group allows, which EC2 sandboxes dial. A run that places a role on EC2 needs it. It is written `ip:port`, without a host name. An IP address and a port, `ip:port`, which a run's gateway binds and its sandboxes dial. It is any address but an unspecified one, such as `0.0.0.0`, or its IPv4-mapped form, which a listener binds but no sandbox can dial. Port 0 has the kernel pick one as the gateway binds, which suits the loopback, or a network that admits the kernel's ephemeral range. |
| `upstreams` |  | The upstreams that a workflow's model route may reach, by name. Each entry of a route reaches the one upstream that serves every model it allows. Each `<name>`: A name: at most 64 characters of a-z, 0-9, `_` and `-`, starting with a letter. Defaults to none. |
| `upstreams.<name>.url` | yes | The base URL of its API: the URL of the API's endpoint without the endpoint's own path, such as `https://api.anthropic.com/v1` for Anthropic's Messages API. It is https, or http to a loopback IP address, such as 127.0.0.1 but not localhost. It has no query or fragment, and loses a trailing `/`. |
| `upstreams.<name>.key_file` | yes | The file that holds its key, below this file's directory unless the path is absolute. The route sends the key in the header that its API takes for it. |
| `upstreams.<name>.idle_read_timeout_seconds` |  | The longest a single upstream read may wait, in seconds. The request deadline still applies. Defaults to 5 minutes. |
| `upstreams.<name>.models` | yes | The models it serves. No model is listed twice, under one upstream or two. |
| `upstreams.<name>.models[].name` | yes | The name that a route allows. The name of a model the model provider serves: one word. |
| `upstreams.<name>.models[].upstream_name` | yes | The name that the upstream takes for it. The name of a model the model provider serves: one word. |
| `upstreams.<name>.models[].usd_per_mtok` |  | What the model's tokens cost. A model without it has no cost, nor has one whose responses report a kind of token that its prices lack. Each kind's price, in US dollars a million tokens, at most 1000000. |
| `upstreams.<name>.models[].usd_per_mtok.input` | yes | The input that the upstream neither read from its cache nor wrote to it. |
| `upstreams.<name>.models[].usd_per_mtok.cached` |  | The input that the upstream read from its cache. |
| `upstreams.<name>.models[].usd_per_mtok.cache_write` |  | The input that the upstream wrote to its cache. |
| `upstreams.<name>.models[].usd_per_mtok.output` | yes | The output, reasoning included. |
| `controllers` |  | The person's controllers, which deploy/aws or deploy/containerd makes, by name. Each `<name>`: A controller's name, as a client's `[controllers.<name>]` names it. It is the `name` of its settings' `[deployment]`: at most 16 characters of a-z, 0-9 and `-`, starting with a letter, so that it is never a run's id, and ending with no `-`. A controller of the person's: one that deploy/aws made, by its `region`, or one elsewhere, by its `address`. |
| `controllers.<name>.region` |  | The AWS region that deploy/aws was applied in. The client finds the controller there by its tag with AWS CLI v2, starts it if it is stopped, and reaches it at the address that `ssh_interface` names. An AWS region, such as `us-west-1`. |
| `controllers.<name>.address` |  | Instead of `region`, the address of the sshd of a controller elsewhere, such as the port that deploy/containerd publishes. The client never starts it. A host, by its name or its IP address, and a port: `host:port`. |
| `controllers.<name>.ssh_interface` |  | With `region`: which address the client reaches the controller's sshd at, as each command reads it from EC2. |
| `controllers.<name>.ssh_interface = "private_ip"` |  | Either, the default: Its private address, which a machine in the controller's VPC reaches, or one behind a VPN that translates its addresses into the VPC's. |
| `controllers.<name>.ssh_interface = "public_ip"` |  | Or: The public IPv4 address that EC2 gives it at each start, which a machine reaches from an address that deploy/aws's `ssh_from` lists. |
| `controllers.<name>.modal` |  | With `region`: the Modal provider that the controller's runs may place roles on, whose other settings the controller gives. Only deploy/aws gives a controller Modal providers. |
| `controllers.<name>.modal.profile` | yes | The profile in Modal's configuration file, ~/.modal.toml, whose section each run is sent if the file has it. Its workspace is one that deploy/aws's `modal_workspaces` lists. |
| `controllers.<name>.modal.classes` | yes | As a Modal provider's `classes`. Each `<name>`: A name: at most 64 characters of a-z, 0-9, `_` and `-`, starting with a letter. |
| `controllers.<name>.modal.classes.<name>.gpu` |  | The GPU, as Modal names it, such as `H100!`, or `A100-80GB:2` for two. A class with a GPU is offered only to roles that need its GPUs. |
| `controllers.<name>.modal.classes.<name>.gpu_model` |  | The GPU's model, given with `gpu`. A GPU's model, as `nvidia-smi` names the device, such as `NVIDIA H100 80GB HBM3`: not empty, and with no control character. |
| `controllers.<name>.modal.classes.<name>.cpu_millis` | yes | The most CPU that a role placed in the class may need, in thousandths of a CPU. |
| `controllers.<name>.modal.classes.<name>.memory_bytes` | yes | The most memory that a role placed in the class may need, in bytes. |
| `controllers.<name>.modal.classes.<name>.startup_seconds` | yes | How long a sandbox's start may take. A leased runner has as long again to be frozen and collected once its lease ends. How many seconds a sandbox's start may take, at most a day. |
| `controllers.<name>.modal.classes.<name>.usd_per_hour` |  | What a sandbox costs. With it, `ls` and a run's summary price the class's sandboxes. A price in US dollars an hour, to the millionth of a dollar, such as `0.3672`, at most 1000000: what an operator says a sandbox costs, which a run's record keeps beside the time it ran. |

<!-- endsnapshot -->

# Providers and the controller

A provider creates the sandboxes that run a workflow's roles. Pumpkin's providers are Docker, EC2, and Modal. A [controller](glossary.md#controller) is a team's shared machine that runs its members' runs. This page is for the operator choosing providers or sending runs to a controller. It says what each provider isolates, how long a sandbox can last, and what a controller receives.

The driver runs on the operator's machine or a controller. Local Docker runs use a Docker engine (`[docker]`) with a single `docker` provider; remote providers (`ec2`, `modal`) require a standalone BuildKit daemon (`[buildkit]`), which exports images directly to the configured OCI registry for EC2 instances to pull and Modal to import. Each sandbox carries its run's tag, so cleanup finds a run's sandboxes even when runs share a provider.

| Provider | A sandbox is                       | Its network reaches        | GPUs | Assets | Companions | If the driver dies, it ends |
| -------- | ---------------------------------- | -------------------------- | ---- | ------ | ---------- | --------------------------- |
| Docker   | a container on the driver's engine | loopback only              | no   | yes    | no         | when the driver exits       |
| EC2      | a container on its own instance    | the gateway only           | no   | no     | no         | by the hard end             |
| Modal    | a Modal sandbox                    | its own containers and DNS | yes  | yes    | yes        | by the hard end             |

## Placing a run

Pumpkin chooses the smallest fitting class for each role. It compares offered memory first, then CPU. Provider name and class name break ties in lexical order.

- A class must offer at least the requested CPU and memory and have every requested CPU flag. The sandbox receives the role's limits even in a larger class.
- The stated CPU model, GPU model, and GPU count must match the role's request, including when the role requests none.
- The class must support every companion and each asset's mount path. On Modal, the companion limit depends on the role's CPU and memory limits.

If Pumpkin selects EC2 for any role, `[gateway] private` is required. Omitting it fails the run even if a larger Modal class also fits.

`pumpkin check` uses the providers in the machine's configuration without contacting them. For example, it can reject a Docker runner with companions. Before building, `run` checks Docker's actual capacity and CPU flags and whether roles that run together fit on the host's cores. Controller jobs check placement before building.

## The Docker provider

The Docker provider runs confined containers on the driver's engine, with only loopback networking. The containers share the machine's kernel, so code that escapes one reaches the machine and its keys. Its one class, `container`, offers the machine's CPUs and memory, and no GPU. It mounts assets read-only from `.pumpkin/assets/` on the driver's machine.

It must be the configuration's only provider, paired with `[docker]` (and no `[registries]`), so that where a role is placed never depends on the machine's memory. A Docker provider beside an EC2 or Modal one is refused, and remote providers require `[buildkit]`. To use both, keep a configuration file for each and choose one with `--config`.

Each run reserves whole cores, which other Pumpkin runs on the engine cannot use until it ends. If too few cores remain, retry when another run finishes. Use rootless Docker: `pumpkin run` warns about a root engine, because its `docker` group is root-equivalent.

## The EC2 provider

Each sandbox runs in a container on its own EC2 instance, launched from its class's template in the [AWS deployment](../deploy/aws/README.md). Images go to the configured registry, and each instance pulls with that registry's Docker credential helper. In `deploy/aws`, that is private ECR with `ecr-login` and the sandbox IAM role, so no login is stored.

The instance firewall lets the container reach only the gateway, not the instance or its metadata. The gateway admits each sandbox once, by its instance's AWS-signed identity, so user data holds no secret. Pumpkin carries AWS's signing certificate for each region it supports. It refuses any other and says how a Pumpkin developer adds one.

## The Modal provider

Pumpkin creates each role's Modal sandbox with the gVisor runtime, in a Modal workspace. Modal imports images from the configured registry, using a Modal secret for private registries. In `deploy/aws`, that secret holds an AWS OIDC role and region, so the operator's AWS credentials never reach Modal. The driver reaches each sandbox through a Modal TLS tunnel. The tunnel takes connections only from the driver machine's public IPv4 address, the provider's `dials_from`. Modal classes support assets at paths outside `/__modal`. For each asset, a Modal sandbox fetches the files, checks their sizes and SHA-256 digests, and saves them as an image. Each publishing machine makes this image for itself and reuses it while Modal keeps it.

A Modal sandbox can send data out through DNS. Its containers can reach one another and Modal's resolver, which answers public names, so any container's code can encode data in DNS queries.

Modal runs a runner's [companions](glossary.md#companion) as additional containers without GPUs. Give such a sandbox room to spare: one sized just to fit its companions can miss its class's `startup_seconds` deadline for [meeting the gateway](glossary.md#meeting). See [Modal's guide to multi-container sandboxes](https://modal.com/docs/guide/sandbox-sidecars).

Each container has its own files, processes, address, and loopback. Containers reach one another by name, `main` or a companion's `name`, and a service sees every caller at one address. So start each service with a secret before agent code runs, bind it to `0.0.0.0`, and poll until it answers. Leave port 7434 free for `sandboxd`, and 7435 in `main` of a runner with companions.

The containers share sandbox memory, so exhausting it can end one companion or the whole sandbox. Code in `main` can also end the [relay](glossary.md#relay) carrying a companion's session, which fails the [lease](glossary.md#lease).

## How long a sandbox can last

A run's [hard end](glossary.md#hard-end) is the latest time any of its sandboxes may exist, so it bounds what they cost. Counted from the run's start, after its images are published, it is the sum of:

- twice the longest `startup_seconds` among the classes of its agents and work targets;
- the workflow's `deadline_seconds`;
- the longest `finalize_grace_seconds` among its agents;
- the final call's `timeout_seconds` and its class's `startup_seconds`.

EC2 and Modal end each sandbox by the hard end even if the driver dies. At the hard end, an EC2 instance powers itself off, which terminates it. An EventBridge Scheduler schedule terminates it within two minutes after. Modal ends each sandbox at a timeout that Pumpkin sets to the hard end. The Docker provider sets no timer. A container ends when its driver exits, so a hung driver keeps it running.

## The controller

A controller runs `pumpkin controller` and admits only the SSH keys on its members list. Each job records the [member](glossary.md#member) who submitted it, and `cancel` stops only the member's own runs unless given `--any-member`.

The two kinds of controller differ in settings and reach:

- An [EC2 controller](../deploy/aws/README.md) reads its jobs' settings from an SSM parameter. Clients find and start it through EC2, and reach it from its VPC or from address blocks the deployment admits. It stops itself after about 30 minutes with no jobs or SSH sessions.
- A [Docker controller](../deploy/docker/README.md) reads the administrator's settings file and runs jobs only on its container's own Docker engine. Clients reach it at its configured address, and it stays up when idle.

Members are not isolated from one another. Every member's job runs as the controller's one Unix user, `pumpkin`, whose container engine access is root-equivalent. The members list and `cancel`'s default prevent accidents, not a hostile member.

### Submitting a job

With one controller configured, `pumpkin run` selects it. With several, pass `--controller NAME` to `run` and to later commands, using the name from `[controllers.<name>]`.

The client uploads the repository files under the paths the task uses, including files ignored by Git. It also uploads its Pumpkin installation and helper programs if the controller lacks that build. The controller builds the images and runs the driver in a separate systemd unit for each job.

With each job, the client sends these credentials and settings, and nothing else of its configuration:

- its `[upstreams]` tables and each upstream's key file;
- its `[controllers.<name>.modal]` table, if it has one, and with it all of Modal's configuration file, `~/.modal.toml`, including every profile's token.

The controller writes them to the job's directory under `/run/user/<uid>/pumpkin/`, which is in memory and readable only by the `pumpkin` user. The job's unit deletes the directory when it ends. Until then, any member's job could read them, because every job runs as `pumpkin`. `cancel` and `reap` send the same Modal file, which the controller keeps in memory for that request only.

An AWS controller relies on BuildKit's garbage collection to manage its build cache; a Docker controller prunes unused local images under disk pressure. The controller keeps a run's record until its member copies it, which `wait` and `cancel` do. A prune removes it no sooner than 14 days after the last copy.

### Following controller runs

Use `wait`, `ls`, `cancel`, `view`, and `reap` as for local runs, but without `--runs`, which would keep them on this machine's records. `wait` copies a completed run's record to `.pumpkin/runs/<name>/`, where it can be read offline. `view --runs .pumpkin/runs/<name>` serves the copies in a browser.

`ls` reports controller uptime (host uptime on Docker), jobs, disk usage, and boot failures, and lists remote runs alongside local copies. A job shows as `building` before its run starts, and `cancel` can stop it then. A job that ends before its run starts appears as `unstarted`.

`view` starts a stopped EC2 controller. While the controller is unreachable, the page says so, keeps retrying, and offers a "Start it" button for a stopped EC2 controller.

At boot, each Pumpkin build on the controller reaps its own lost runs and appends its output to `~/boot.log`. These reaps lack the clients' Modal configuration files, so they cannot delete a lost run's Modal sandboxes. Run `pumpkin reap` from a client to delete them, or let Modal end them at the run's hard end.

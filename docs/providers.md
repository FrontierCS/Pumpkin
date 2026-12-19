# Providers and the controller

A provider creates the sandboxes that run a workflow's roles. Pumpkin's providers are containerd, EC2, and Modal. A [controller](glossary.md#controller) is a team's shared machine that runs its members' runs. This page is for the operator choosing providers or sending runs to a controller. It says what each provider isolates, how long a sandbox can last, and what a controller receives.

The driver runs on the operator's machine or a controller. BuildKit (`[buildkit]`) builds images for every provider: local runs export and unpack into the containerd provider's daemon, while remote providers (`ec2`, `modal`) export directly to the configured OCI registry. Both `buildctl` and its daemon must be BuildKit 0.11 or newer, the first release with the source policies that each build passes. Each sandbox carries its run's tag, so cleanup finds a run's sandboxes even when runs share a provider.

| Provider   | A sandbox is                    | Its network reaches                 | GPUs | Assets | Companions | If the driver dies, it ends |
| ---------- | ------------------------------- | ----------------------------------- | ---- | ------ | ---------- | --------------------------- |
| Containerd | a local containerd container    | loopback only                       | no   | yes    | no         | when the driver exits       |
| EC2        | a container on its own instance | the gateway only                    | no   | no     | no         | by the hard end             |
| Modal      | a Modal sandbox                 | its containers; DNS from companions | yes  | yes    | yes        | by the hard end             |

Containerd and EC2 containers run on their host's kernel, and Modal sandboxes under gVisor. [`sandboxd`](glossary.md#sandboxd) is not a boundary inside its container, because it runs as the container's user.

## Placing a run

Pumpkin chooses the smallest fitting class for each role. It compares offered memory first, then CPU. Provider name and class name break ties in lexical order.

- A class must offer at least the requested CPU and memory and have every requested CPU flag. The sandbox receives the role's limits even in a larger class.
- The provider must support the requested limits. For example, [Modal's CPU-only sandboxes](https://modal.com/docs/guide/resources) support 0.125 to 64 CPUs and 128 MiB to 336 GiB of memory.
- The stated CPU model, GPU model, and GPU count must match the role's request, including when the role requests none.
- The class must support every companion and each asset's mount path. On Modal, the companion limit depends on the role's CPU and memory limits.

If Pumpkin selects EC2 for any role, `[gateway] private` is required. Omitting it fails the run even if a larger Modal class also fits.

`pumpkin check` uses the providers in the machine's configuration without contacting them. For example, it can reject a containerd runner with companions. Before building, `run` checks host capacity, CPU flags, and whether roles that run together fit on the host's cores. Controller jobs check placement before building.

## The containerd provider

The containerd provider runs confined containers on local `containerd` with loopback-only networking. Its table, `[providers.<name>.containerd]`, may name the daemon's `socket` and `namespace`. Containers share the host kernel, so an escape reaches the machine and its keys. Its single class, `container`, offers the host's CPUs and memory with no GPU, and mounts assets read-only from `.pumpkin/containerd/assets/`.

It must be the only provider in the configuration, paired with `[buildkit]` (no `[registries]`), so placement never depends on host memory. To use local and remote providers on one machine, keep separate config files and choose with `--config`.

Each run reserves whole cores until it ends; if too few remain, retry when another run finishes. BuildKit must enable `[worker.containerd]` with the same namespace (`pumpkin` by default).

## The EC2 provider

Each sandbox runs in a container on its own EC2 instance, launched from its class's template in the [AWS deployment](../deploy/aws/README.md). Images go to the configured registry, and each instance pulls into its local containerd using that registry's `docker-credential-<name>` helper. In `deploy/aws`, that is private ECR with `ecr-login` and the sandbox IAM role, so no login is stored.

The instance firewall lets the container reach only the gateway, not the instance or its metadata. The gateway admits each sandbox once, by its instance's AWS-signed identity, so user data holds no secret. Pumpkin carries AWS's signing certificate for each region it supports. It refuses any other and says how a Pumpkin developer adds one.

## The Modal provider

Pumpkin creates each role's Modal sandbox with the gVisor runtime, in a Modal workspace. Modal imports images from the configured registry, using a Modal secret for private registries. In `deploy/aws`, that secret holds an AWS OIDC role and region, so the operator's AWS credentials never reach Modal. Pumpkin uses Modal's SDK 1.7.0, which builds no images in a workspace or environment pinned to an [image builder version](https://modal.com/docs/guide/images#image-builder-updates) of 2024.10 or earlier, so choose a later version in Modal's settings. The driver reaches each sandbox through a Modal TLS tunnel. The tunnel takes connections only from the driver machine's public IPv4 address, the provider's `dials_from`. Modal classes support assets at paths outside `/__modal`. For each asset, a Modal sandbox fetches the files, checks their sizes and SHA-256 digests, and saves them as an image. Each publishing machine makes this image for itself and reuses it while Modal keeps it.

Modal runs a runner's [companions](glossary.md#companion) as additional containers without GPUs. Give such a sandbox room to spare: one sized just to fit its companions can miss its class's `startup_seconds` deadline for [meeting the gateway](glossary.md#meeting). See [Modal's guide to multi-container sandboxes](https://modal.com/docs/guide/sandbox-sidecars).

Each container has its own files, processes, address, and loopback. Containers reach one another by name, `main` or a companion's `name`, and a service sees every caller at one address. So start each service with a secret before agent code runs, bind it to `0.0.0.0`, and poll until it answers. Leave port 7434 free for `sandboxd`, and 7435 in `main` of a runner with companions.

Pumpkin blocks external connections and [public DNS lookups](https://modal.com/docs/guide/outbound-policies#dns-lookups) from `main`. Companions block external connections, but [Modal's resolver still answers their lookups of public names](https://modal.com/docs/guide/sandbox-sidecars#outbound-access-control). The [holder](glossary.md#holder) of a [lease](glossary.md#lease) can run commands in any container of the leased runner, so it can send data out through DNS from a companion even though `main` can't resolve public names.

The containers share sandbox memory, so exhausting it can end one companion or the whole sandbox. Code in `main` can also end the [relay](glossary.md#relay) carrying a companion's session, which fails the [lease](glossary.md#lease).

## How long a sandbox can last

A run's [hard end](glossary.md#hard-end) is the latest time any of its sandboxes may exist, so it bounds what they cost. Counted from the run's start, after its images are published, it is the sum of:

- twice the longest `startup_seconds` among the classes of its agents and work targets;
- the workflow's `deadline_seconds`;
- the longest `finalize_grace_seconds` among its agents;
- the final call's `timeout_seconds` and its class's `startup_seconds`.

`pumpkin check` refuses a workflow whose deadline, longest finalize grace and final timeout add up to over 30 days, and a provider refuses a class whose `startup_seconds` is over a day, so a hard end always fits the providers' timers.

EC2 and Modal end each sandbox by the hard end even if the driver dies. At the hard end, an EC2 instance powers itself off, which terminates it. An EventBridge Scheduler schedule terminates it within two minutes after. Modal ends each sandbox at a timeout that Pumpkin sets to the hard end. The containerd provider sets no timer. A container ends when its driver exits, so a hung driver keeps it running.

## The controller

A controller runs `pumpkin controller` and admits only the SSH keys on its members list. Each job records the [member](glossary.md#member) who submitted it, and `cancel` stops only the member's own runs unless given `--any-member`.

The two kinds of controller differ in settings and reach:

- An [EC2 controller](../deploy/aws/README.md) reads its jobs' settings from an SSM parameter. Clients find and start it through EC2, and reach it from its VPC or from address blocks the deployment admits. It stops itself after about 30 minutes with no jobs or SSH sessions.
- A [containerd controller](../deploy/containerd/README.md) reads the administrator's settings file and runs jobs on its own containerd and BuildKit daemons. Clients reach it at its configured address, and it stays up when idle.

Members are not isolated from one another. Every member's job runs as the controller's one Unix user, `pumpkin`, whose container engine access is root-equivalent. The members list and `cancel`'s default prevent accidents, not a hostile member.

### Submitting a job

With one controller configured, `pumpkin run` selects it. With several, pass `--controller NAME` to `run` and to later commands, using the name from `[controllers.<name>]`.

The client uploads the repository files under the paths the task uses, including files ignored by Git. It also uploads its Pumpkin installation if the controller lacks that build. The controller builds the images and runs the driver in a separate systemd unit for each job.

With each job, the client sends these credentials and settings, and nothing else of its configuration:

- its `[upstreams]` tables and each upstream's key file;
- its `[controllers.<name>.modal]` table, if it has one, and with it the section of Modal's configuration file, `~/.modal.toml`, of the profile that the table names.

The controller writes them to the job's directory under `/run/user/<uid>/pumpkin/`, which is in memory and readable only by the `pumpkin` user. The job's unit deletes the directory when it ends. Until then, any member's job could read them, because every job runs as `pumpkin`. `cancel` and `reap` send the same section of the Modal file, which the controller keeps in memory for that request only.

An AWS controller relies on BuildKit's garbage collection to manage its build cache; a containerd controller prunes unused local containerd images under disk pressure. The controller keeps a run's record until its member copies it, which `wait` and `cancel` do. A prune removes it no sooner than 14 days after the last copy, and only if no reap has changed its outcome or reap receipts since. It also waits until every sandbox named in its v1 record has a confirmed deletion.

### Following controller runs

Use `wait`, `ls`, `cancel`, `view`, and `reap` as for local runs, but without `--runs`, which would keep them on this machine's records, and with the `--config` that `run` used, if any. `wait` copies a completed run's record to `.pumpkin/runs/<name>/`, where it can be read offline. `view --runs .pumpkin/runs/<name>` serves the copies in a browser.

`ls` reports controller uptime (host uptime in a containerd controller), jobs and disk usage, and lists remote runs alongside local copies. A job shows as `building` before its run starts, and `cancel` can stop it then. A job that ends before its run starts appears as `unstarted`.

`view` starts a stopped EC2 controller. While the controller is unreachable, the page says so, keeps retrying, and offers a "Start it" button for a stopped EC2 controller.

A run that is live when the controller restarts is lost, and `ls` lists it as `lost` and gives the command that reaps it. Its sandboxes stay until a reap, or on EC2 and Modal until the run's [hard end](#how-long-a-sandbox-can-last): run `pumpkin reap` from a client with the build and provider configuration that started the run. The reap lists runs that need another build. If a provider can't confirm a deletion, remove what is left as [Stopping runs and cleaning up](running.md#stopping-runs-and-cleaning-up) says.

A job of release 2026-12-12 or earlier prunes only once `pumpkin-boot.service` has ended, so on a host without that unit it prunes no records or installations; a job of a later build prunes them.

The prune keeps a record whose copy a build of release 2026-12-12 or earlier noted until its member copies it again, with `pumpkin wait <id>`, because that note doesn't say which outcome and reap receipts the copy held.

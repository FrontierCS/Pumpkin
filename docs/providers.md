# Providers and the controller

A provider creates the sandboxes that run a workflow's roles. Pumpkin's providers are containerd, EC2, and Modal. A [controller](glossary.md#controller) is a team's shared machine that runs its members' runs. This page is for the operator choosing providers or sending runs to a controller. It says what each provider isolates, how long a sandbox can last, and what a controller receives.

The driver runs on the operator's machine or a controller. BuildKit exports local images to containerd and remote images to an OCI registry. The driver uses the run tag and each sandbox's own name or ID to recover after a lost reply.

| Provider   | A sandbox is                    | Its network reaches        | GPUs | Assets | Companions | Protection if the driver dies      |
| ---------- | ------------------------------- | -------------------------- | ---- | ------ | ---------- | ---------------------------------- |
| Containerd | a local containerd container    | loopback only              | no   | yes    | no         | session closure                    |
| EC2        | a container on its own instance | the gateway only           | no   | yes    | no         | shutdown and scheduled termination |
| Modal      | a Modal sandbox                 | peers, DNS from companions | yes  | yes    | yes        | sandbox timeout                    |

## Placing a run

Pumpkin chooses the smallest fitting class for each role. It compares offered memory first, then CPU. Provider name and class name break ties in lexical order.

- A class must offer at least the requested CPU and memory and have every requested CPU flag. The sandbox receives the role's limits even in a larger class.
- The provider must support the requested limits. For example, [Modal's CPU-only sandboxes](https://modal.com/docs/guide/resources) support 0.125 to 64 CPUs and 128 MiB to 336 GiB of memory.
- The stated CPU model, GPU model, and GPU count must match the role's request, including when the role requests none.
- The class must support every companion and each asset's mount path. On Modal, the companion limit depends on the role's CPU and memory limits.

If Pumpkin selects EC2 for any role, `[gateway] private` is required. Omitting it fails the run even if a larger Modal class also fits.

`pumpkin check` uses the providers in the machine's configuration without contacting them. For example, it can reject a containerd runner with companions. Before building, `run` checks host capacity, CPU flags, and whether roles that run together fit on the host's cores. Controller jobs check placement before building.

## The containerd provider

The containerd provider runs confined containers on local `containerd` (`[containerd]`) with loopback-only networking. Containers share the host kernel, so an escape reaches the machine and its keys. Its single class, `container`, offers the host's CPUs and memory with no GPU, and mounts assets read-only from `.pumpkin/assets/`.

It must be the only provider in the configuration, paired with `[buildkit]` and `[containerd]` (no `[registries]`), so placement never depends on host memory. To use local and remote providers on one machine, keep separate config files and choose with `--config`.

With `[containerd.trusted]`, a role marked `trusted` instead shares the host's network and reads the secret files it names. Run `pumpkin help config` for the keys.

Each container dials a Unix socket that the driver exposes to that sandbox alone. Each run reserves whole cores until it ends. If too few remain, retry when another run finishes. BuildKit must enable `[worker.containerd]` with the same namespace (`pumpkin` by default).

## The EC2 provider

Each sandbox runs in a container on its own EC2 instance, launched from its class's template in the [AWS deployment](../deploy/aws/README.md). Images go to the configured registry, and each instance pulls into its local containerd using that registry's `docker-credential-<name>` helper. In `deploy/aws`, that is private ECR with `ecr-login` and the sandbox IAM role, so no login is stored.

For a new asset, the driver downloads the files over HTTPS, checks each size and SHA-256, and publishes an image in the roles repository. Other runs can reuse it by the asset digest. Anyone with pull access to that repository can read these assets, including the deployment's authorized Modal workspaces. The instance pulls the image by manifest digest and verifies the files and paths before mounting them read-only. Allow space on the instance for both the image and its unpacked files. EC2 reserves `/tmp` itself and the mounts at `/etc/hosts` and `/etc/resolv.conf`.

The firewall lets the container reach only the gateway. The gateway checks the AWS-signed identity document against the instance, account, region and peer address. Pumpkin carries a signing certificate for each supported region.

If the launch reply is lost, Pumpkin looks up the client token derived from the run tag and sandbox name. It checks the run tag on the returned instance and never repeats the launch to find its ID. A missing instance can still appear later. Pumpkin removes a shutdown schedule only after EC2 confirms termination. If EC2 has stopped listing an old instance, a reap may no longer be able to confirm that it ended.

## The Modal provider

Pumpkin creates each role's Modal sandbox with the gVisor runtime, in a Modal workspace. Modal imports images from the configured registry, using a Modal secret for private registries. In `deploy/aws`, that secret holds an AWS OIDC role and region, so the operator's AWS credentials never reach Modal. The driver reaches each sandbox through a Modal TLS tunnel and presents a registration grant. The tunnel takes connections only from the driver machine's public IPv4 address, the provider's `dials_from`. Modal classes support assets at paths outside `/__modal`. Each publishing machine caches its own image of each asset.

On a cache miss, a temporary Modal sandbox with Internet access fetches the files, checks their sizes and SHA-256 digests, and saves them as an image. It has 4 CPUs, 4 GiB of memory and a timeout of 2 hours and 12 minutes. Pumpkin records its ID before fetching and confirms its release before caching the image or starting any role.

[Modal retains directory snapshots for 30 days](https://modal.com/docs/guide/sandbox-snapshots#snapshot-retention), even if a driver dies before recording the image ID. Once 29 days have passed since the fetch began, the next run fetches a new image. This leaves time for a day-long sandbox, though a long delay before a role starts can still let the image expire. Pumpkin reuses older snapshots made without an expiry while Modal keeps them.

Pumpkin records the sandbox ID before waiting for tunnels, mounting assets or starting companions. If the launch reply is lost, Pumpkin looks up the sandbox by its run and sandbox name tags. If Modal cannot find a recorded ID, Pumpkin leaves cleanup pending because a failed lookup cannot confirm release.

Pumpkin blocks external connections and [public DNS lookups](https://modal.com/docs/guide/outbound-policies#dns-lookups) from `main`. Companions have a separate network policy that blocks external connections but can allow public DNS lookups. Treat a sandbox with companions as able to send data out through DNS.

Modal runs a runner's [companions](glossary.md#companion) as additional containers without GPUs. The driver reaches each through a relay in `main`, with a separate TLS connection and registration grant. Every container must connect before the lease's startup deadline. Allow enough CPU and memory for them all to start. See [Modal's guide to multi-container sandboxes](https://modal.com/docs/guide/sandbox-sidecars).

Each container has its own files, processes, address, and loopback. Containers reach one another by name, `main` or a companion's `name`, and a service sees every caller at one address. So start each service with a secret before agent code runs, bind it to `0.0.0.0`, and poll until it answers. Leave port 7434 free for `sandboxd`, and 7435 in `main` of a runner with companions.

The containers share sandbox memory, so exhausting it can end one companion or the whole sandbox. Code in `main` can also end the [relay](glossary.md#relay) carrying a companion's session, which fails the [lease](glossary.md#lease).

## How long a sandbox can last

The run clock starts after image and asset publication. To calculate the [hard end](glossary.md#hard-end), add the following durations.

- Twice the longest `startup_seconds` among agents and work targets, for startup and teardown.
- The workflow's `deadline_seconds` and the longest agent `finalize_grace_seconds`.
- The final call's `timeout_seconds` and its class's `startup_seconds`.

The driver abandons an unfinished run at the hard end. Cleanup can take longer. Containerd sets no timer. A connected container loses its session when the driver exits. An EC2 instance is configured to power off at its deadline. The driver requests a backup termination schedule once it has the instance ID. A crash can precede that request.

Pumpkin requires 1 to 86,400 whole seconds left before the sandbox's hard end to start a Modal launch. The helper checks again when it calls the SDK and requests the remaining whole seconds as the timeout. The SDK and service can take time to launch the sandbox, so that timeout can expire after the hard end.

The driver starts the final call only after it confirms release of the work sandboxes. A crash can leave a recorded launch without a reply, even if the driver never sent the request. An empty list alone cannot establish that nothing started. If cleanup is uncertain, check the run tag and the recorded names and IDs. Run `pumpkin reap` to request cleanup and check any unresolved launches with the provider.

## The controller

A controller runs `pumpkin controller` and admits only the SSH keys on its members list. Each job records the [member](glossary.md#member) who submitted it, and `cancel` stops only the member's own runs unless given `--any-member`.

The two kinds of controller differ in settings and reach:

- An [EC2 controller](../deploy/aws/README.md) reads its jobs' settings from an SSM parameter. Clients find and start it through EC2, and reach it from its VPC or from address blocks the deployment admits. It stops itself after about 30 minutes with no jobs or SSH sessions.
- A [containerd controller](../deploy/containerd/README.md) reads the administrator's settings file and runs jobs on its own containerd and BuildKit daemons. Clients reach it at its configured address, and it stays up when idle.

Members are not isolated from one another. Every member's job runs as the controller's one Unix user, `pumpkin`, whose container engine access is root-equivalent. The members list and `cancel`'s default prevent accidents, not a hostile member.

### Submitting a job

With one controller configured, `pumpkin run` selects it. With several, pass `--controller NAME` to `run` and to later commands, using the name from `[controllers.<name>]`.

The client uploads the repository files under the paths the task uses, including files ignored by Git. It also uploads its Pumpkin installation and helper programs if the controller lacks that build. The controller builds the images and runs the driver in a separate systemd unit for each job.

With each job, the client sends these credentials and settings, and nothing else of its configuration:

- its `[upstreams]` tables and each upstream's key file;
- its `[controllers.<name>.modal]` table, if it has one, and with it all of Modal's configuration file, `~/.modal.toml`, including every profile's token.

The controller writes them to the job's directory under `/run/user/<uid>/pumpkin/`, which is in memory and readable only by the `pumpkin` user. The job's unit deletes the directory when it ends. Until then, any member's job could read them, because every job runs as `pumpkin`. `cancel` and `reap` send the same Modal file, which the controller keeps in memory for that request only.

An AWS controller relies on BuildKit's garbage collection to manage its build cache; a containerd controller prunes unused local containerd images under disk pressure. The controller keeps a run's record until its member copies it, which `wait` and `cancel` do. A prune removes it no sooner than 14 days after the last copy, once every sandbox named in its record has a confirmed deletion.

### Following controller runs

Use `wait`, `ls`, `cancel`, `view`, and `reap` as for local runs, but without `--runs`, which would keep them on this machine's records. `wait` copies a completed run's record to `.pumpkin/runs/<name>/`, where it can be read offline. `view --runs .pumpkin/runs/<name>` serves the copies in a browser.

`wait` refreshes a copy while cleanup is pending. Once the copy shows that cleanup finished, `wait` can reuse it offline. If a later `reap` finds more sandboxes, use `ls --controller <name> <run-id>` to check the controller's record. To fetch a new copy, run `wait` from a workspace that has no copy of that run.

`ls` reports controller uptime (host uptime in a containerd controller), jobs and disk usage, and lists remote runs alongside local copies. A job shows as `building` before its run starts, and `cancel` can stop it then. A job that ends before its run starts appears as `unstarted`.

`view` starts a stopped EC2 controller. While the controller is unreachable, the page says so, keeps retrying, and offers a "Start it" button for a stopped EC2 controller.

Restarting the controller leaves lost runs for the operator. Run `pumpkin reap` from a client with the build and provider configuration that started the run. It lists runs that need another build. If a provider cannot confirm deletion, check the run tag and remove remaining sandboxes through the provider.

If the connection breaks during `cancel` or `reap`, the controller may have started cleanup. The client reports the interruption and leaves the decision to repeat the command to you. Check `pumpkin ls` for the current state.

Upgrade the controller before its clients. Older controllers still ask each installed build to clean up at boot. This build leaves its runs untouched even on those controllers. Jobs from older builds can skip record and installation pruning until a newer build runs a job.

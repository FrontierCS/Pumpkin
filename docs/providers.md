# Providers and the controller

Compare sandbox features, isolation and lifetimes, and submit work to a controller.

A provider creates a sandbox for each instance of a role. Choose [providers](configuration.md#keys) on the machine or [controller](glossary.md#controller) that runs the workflow. All providers use BuildKit to build images. Both `buildctl` and its daemon must be BuildKit 0.11 or newer.

A provider can support a feature that only some of its [classes](#placing-a-run) offer.

<!-- prettier-ignore -->
| Provider | GPUs | Assets | Companions |
| --- | --- | --- | --- |
| Containerd | no | yes | no |
| EC2 | no | no | no |
| Modal | yes | yes | yes |

## Sandbox isolation

| Provider                               | Where a role runs                                        | Outbound network access                                   | If the driver dies                                                     |
| -------------------------------------- | -------------------------------------------------------- | --------------------------------------------------------- | ---------------------------------------------------------------------- |
| [Containerd](#the-containerd-provider) | Local container sharing the host kernel                  | Loopback only                                             | Containers stop when the driver exits                                  |
| [EC2](#the-ec2-provider)               | Container sharing the kernel of a dedicated EC2 instance | Driver gateway only                                       | Shutdown is scheduled for the [hard end](#how-long-a-sandbox-can-last) |
| [Modal](#the-modal-provider)           | Sandbox with the gVisor runtime                          | Other containers in the sandbox, plus DNS from companions | Sandbox expires by the [hard end](#how-long-a-sandbox-can-last)        |

[`sandboxd`](glossary.md#sandboxd) runs as the container's user. It provides no isolation between processes inside that container.

## Placing a run

Pumpkin chooses the smallest fitting class for each role.

- A class must offer at least the requested CPU and memory and have every requested CPU flag. The sandbox receives the role's limits even in a larger class.
- The stated CPU model, GPU model, and GPU count must match the role's request, including when the role requests none.
- The class must support every companion and each asset's mount path.

`pumpkin check` uses the providers in the machine's configuration without contacting them.

## The containerd provider

A container escape reaches the host and its keys. The driver fetches each asset's files, checks each one's size and SHA-256, and shares them across runs in the same workspace.

Each run reserves whole cores until it ends. The provider sets no timer, so a hung driver keeps its containers running.

### Setting up the daemons

Install containerd and `runc`, such as Ubuntu's `containerd` package, and `buildkitd` and `buildctl` from a [BuildKit release](https://github.com/moby/buildkit/releases). Have BuildKit build in containerd, in the namespace that the [configuration](configuration.md) names, with this `/etc/buildkit/buildkitd.toml`:

```toml
[worker.oci]
enabled = false

[worker.containerd]
enabled = true
namespace = "pumpkin"
```

To run `pumpkin` as yourself, not as root, give the number of a group that you are in as `gid` under `[grpc]`, in `/etc/containerd/config.toml` and in `buildkitd.toml`. `getent group <group>` prints it. The group's members can then do all that root can. Then stop both daemons, remove `/run/buildkit`, which would keep its old owner, and start them.

## The EC2 provider

Each sandbox runs in a container on its own EC2 instance, launched from its class's template in the [AWS deployment](examples/aws/controller/README.md). Images go to the configured registry, and each instance pulls into its local containerd using that registry's `docker-credential-<name>` helper. In the AWS deployment, that is private ECR with `ecr-login` and the sandbox IAM role, so no login is stored.

The instance firewall lets the container reach only the gateway, not the instance or its metadata.

## The Modal provider

Pumpkin creates each role's Modal sandbox in a Modal workspace. In the [AWS deployment](examples/aws/controller/README.md), the registry's Modal secret holds an AWS OIDC role and region, so the operator's AWS credentials never reach Modal. Pumpkin builds no images in a workspace or environment pinned to an [image builder version](https://modal.com/docs/guide/images#image-builder-updates) of 2024.10 or earlier, so choose a later version in Modal's settings. For each asset, a Modal sandbox fetches the files, checks each one's size and SHA-256, and saves them as an image, which each publishing machine makes for itself and reuses while Modal keeps it.

Modal runs a runner's [companions](glossary.md#companion) as additional containers without GPUs. Give such a sandbox room to spare: one sized just to fit its companions can miss its class's `startup_seconds` deadline for [meeting the gateway](glossary.md#meeting). See [Modal's guide to multi-container sandboxes](https://modal.com/docs/guide/sandbox-sidecars).

Each container has its own files, processes, address, and loopback. Containers reach one another by name, `main` or a companion's `name`, and a service sees every caller at one address. So start each service with a secret before agent code runs, bind it to `0.0.0.0`, and poll until it answers. Leave port 7434 free for `sandboxd`, and 7435 in `main` of a runner with companions.

Pumpkin blocks external connections and [public DNS lookups](https://modal.com/docs/guide/outbound-policies#dns-lookups) from `main`. Companions block external connections, but [Modal's resolver still answers their lookups of public names](https://modal.com/docs/guide/sandbox-sidecars#outbound-access-control). The [holder](glossary.md#holder) of a [lease](glossary.md#lease) can run commands in any container of the leased runner, so it can send data out through DNS from a companion even though `main` can't resolve public names.

The containers share sandbox memory, so exhausting it can end one companion or the whole sandbox. Code in `main` can also end the [relay](glossary.md#relay) carrying a companion's session, which fails the [lease](glossary.md#lease).

## How long a sandbox can last

A run's [hard end](glossary.md#hard-end) sets the deadline for stopping its remote sandboxes. Shutdown can take longer. Counted from the run's start, after its images are published, it is the sum of:

- twice the longest `startup_seconds` among the classes of its agents and work targets;
- the workflow's `deadline_seconds`;
- the longest `finalize_grace_seconds` among its agents;
- the final call's `timeout_seconds` and its class's `startup_seconds`.

If the driver's machine sleeps, the hard end comes that much later. A sandbox created before the sleep keeps its earlier end, so it can end while the run still needs it.

## The controller

A controller runs `pumpkin controller` and admits only the SSH keys on its members list. Each job records the [member](glossary.md#member) who submitted it.

The two kinds of controller differ in settings and reach:

- An [EC2 controller](examples/aws/controller/README.md) reads its jobs' settings from an SSM parameter. It stops itself when idle. Clients reach it from its VPC or from address blocks the deployment admits.
- A [containerd controller](../deploy/containerd/README.md) reads the administrator's settings file and runs jobs on its own containerd and BuildKit daemons. Clients reach it at its configured address, and it stays up when idle.

Members are not isolated from one another. Every member's job runs as the controller's one Unix user, `pumpkin`, whose container engine access is root-equivalent. The members list prevents accidents, not a hostile member.

### Submitting a job

You can [submit a bundled example](running.md#running-an-example-on-a-controller) or run a task from any [task root](glossary.md#task-root). The client sends `PUMPKIN.star`, the entry file, the files it loads and each declared image's [build inputs](language.md#build-inputs). The controller stores the arguments for repeating the run, including the absolute entry path and any explicit configuration path on your machine. Other members can read those paths.

The client runs `ssh` from `PATH`, with your configuration and keys. If the controller doesn't answer, every command but `ls` and `show` runs its [`start`](configuration.md#keys), and those two read only the runs copied to this machine. The client also uploads its Pumpkin installation if the controller lacks that build. The controller admits a key once the administrator lists it under the member's name in the members' list. The controller builds the images and runs the driver in a separate systemd unit for each job, with the deployment's settings.

With each job, the client sends these credentials and settings, and nothing else of its configuration:

- its `[upstreams]` tables and each upstream's key file;
- its `[controllers.<name>.modal]` table, if it has one, and with it the section of Modal's configuration file, `~/.modal.toml`, of the profile that the table names.

The controller writes them to a directory of the job that is in memory and readable only by the `pumpkin` user. The job's unit deletes the directory when it ends. Until then, any member's job could read them, because every job runs as `pumpkin`. `cancel` and `reap` send the same section of the Modal file, which the controller keeps in memory for that request only.

The controller keeps a run's record until its member copies it, which `wait` and `cancel` do. A prune removes it no sooner than 14 days after the last copy, and only if no reap has changed its outcome or reap receipts since. It also waits until every sandbox named in its record has a confirmed deletion.

### Following controller runs

Use `wait`, `ls`, `show`, `cancel`, `view`, and `reap` as for local runs, but without `--runs`, and with the `--config` that `run` used, if any. The copies are in `.pumpkin/runs/<name>/`, where `<name>` is the controller's name, and `view --runs .pumpkin/runs/<name>` serves them. `wait` or `show` with the full ID of a copied run reads the copy without connecting, unless the run was lost or left a sandbox.

For `ls`, `show` and `view`, the client sends the controller the path to the local launcher or executable and any explicit configuration path. The controller uses them to print commands you can run on your machine.

`ls` lists remote runs alongside local copies. `cancel` can stop a job before its run starts.

A run that is live when the controller restarts is lost, and `ls` lists it as `lost`. Its sandboxes stay until a reap, or on EC2 and Modal until the run's [hard end](#how-long-a-sandbox-can-last): run `pumpkin reap` from a client with the build and provider configuration that started the run. The reap lists runs that need another build. If a provider can't confirm a deletion, remove what is left as [Stopping runs and cleaning up](running.md#stopping-runs-and-cleaning-up) says.

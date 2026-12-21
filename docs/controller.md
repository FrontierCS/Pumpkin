# Administering a controller

Install a controller, manage member access and check the deployment.

For setup and upgrades, follow the instructions for your host in the [AWS](../deploy/aws/README.md) or [containerd](../deploy/containerd/README.md) deployment guide.

## Installing

Run `pumpkin-admin install <target> --settings <source>` as root on the controller host. The settings identify the members' list.

| Target       | `--settings`                                         | `members` in `[deployment]`       |
| ------------ | ---------------------------------------------------- | --------------------------------- |
| `ec2`        | ARN of the settings parameter in AWS Systems Manager | ARN of the members parameter      |
| `containerd` | Absolute path to the settings file                   | Absolute path to the members file |

Each nonblank line of the members' list holds `<member> <key>`. The key is the line from that member's `~/.config/pumpkin/ssh/key.pub`. To check individual `<member>.pub` files before assembling the list, run `pumpkin-admin check-members <dir>`.

The installer copies the members' keys first. If a line is invalid or a key appears twice, it rejects the whole list and leaves the installation unchanged. It then sets up the `pumpkin` user, `pumpkin-admin`, `/etc/pumpkin/controller.toml`, systemd units and SSH access for members. Repeating the installation prints only what changed.

## Checking a deployment

From the directory containing a member's launcher, run `./pumpkin ls --controller <name>` with the name from the [client configuration](configuration.md#examples). This checks whether the member can reach the controller and list jobs.

### AWS

On AWS, `ls` can start a stopped controller.

The AWS-only command `pumpkin-admin check --settings <arn>` uses read-only calls to inspect the deployment. Give it the ARN of the controller's settings parameter. It checks the configured resources and asks IAM to simulate the [policies](#policies) of the roles it finds.

The command reports each problem and how to fix it. It also lists checks it skipped. For example, it skips the public IPv4 address check when the instance is stopped and skips policy statements with missing placeholder values. Skipped checks alone don't cause a failing exit status. If there's nothing to report, the command prints nothing.

### Containerd

If installation fails before the controller opens SSH, inspect the installation log from the Compose directory:

```sh
nerdctl compose exec controller journalctl --unit=pumpkin-install
```

Follow the [containerd setup instructions](../deploy/containerd/README.md#set-up) to correct the configuration and restart the controller.

## The controller's own commands

The installer sets up a systemd timer to refresh members' keys. Run `pumpkin-admin members` to refresh them immediately.

If the deployment guide calls for draining the controller, enable draining first to prevent new jobs from starting. Then run `pumpkin-admin active --wait` as root to wait for active jobs to finish.

### EC2 timers

A timer runs `pumpkin-admin idle` periodically. It powers off the controller after 30 minutes without observing any jobs or SSH sessions. `pumpkin-admin release` updates it to the release pinned in the deployment settings.

## Policies

For an AWS deployment, `pumpkin-admin policy <principal>` prints the IAM policy for the calls this build makes as that principal. Terraform's `templatefile` fills in deployment-specific values. A placeholder such as `${name}` takes a string and `${jsonencode(name)}` takes a list.

<!-- snapshot: policy-principals -->

<!-- prettier-ignore -->
| Principal | Who needs the policy |
| --- | --- |
| `controller` | The controller and the providers its jobs use. |
| `timer` | The EC2 timer that terminates sandbox instances. |
| `sandbox` | EC2 sandbox instances that pull their images. |
| `modal-pull` | The role Modal assumes to import sandbox images. |
| `client` | A machine configured with `[controllers.<name>.aws]`. |
| `check` | `pumpkin-admin check` when it reads the deployment. |

<!-- endsnapshot -->

<!-- snapshot: policy-placeholders -->

<!-- prettier-ignore -->
| Placeholder | Policies | Meaning |
| --- | --- | --- |
| `${account}` | `controller`, `timer` | The ID of the deployment's account. |
| `${cache_repository_arn}` | `controller` | The ARN of the controller's build cache repository. |
| `${controller_instance_arn}` | `client` | The ARN of the controller's instance. |
| `${controller_profile_arn}` | `check` | The ARN of the controller's instance profile. |
| `${controller_role_arn}` | `check` | The ARN of the controller's role. |
| `${jsonencode(instance_types)}` | `controller` | The instance types of the envelope's launch templates, the only ones a create launches. |
| `${jsonencode(launch_template_arns)}` | `controller` | The ARNs of the envelope's launch templates, the only ones a create launches from. |
| `${members_parameter_arn}` | `controller`, `check` | The ARN of the SSM parameter of the controller's members. |
| `${modal_pull_role_arn}` | `check` | The ARN of the role that Modal assumes to import images. |
| `${modal_repository_arn}` | `controller`, `modal-pull` | The ARN of the repository that Modal imports images from. |
| `${partition}` | `controller`, `timer` | The AWS partition, such as `aws`. |
| `${region}` | `controller`, `timer` | The AWS region of the deployment. |
| `${roles_repository_arn}` | `controller`, `sandbox` | The ARN of the roles' images' repository. |
| `${sandbox_profile_arn}` | `controller`, `timer`, `check` | The ARN of the sandbox instances' instance profile. |
| `${sandbox_role_arn}` | `controller`, `check` | The ARN of the role of the sandbox instances' profile. |
| `${sandboxd_repository_arn}` | `controller`, `sandbox` | The ARN of the repository of the images of `sandboxd`. |
| `${settings_parameter_arn}` | `controller`, `check` | The ARN of the SSM parameter of the controller's settings. |
| `${timer_group}` | `controller` | The name of the timer's schedule group. |
| `${timer_role_arn}` | `controller`, `check` | The ARN of the timer's role. |

<!-- endsnapshot -->

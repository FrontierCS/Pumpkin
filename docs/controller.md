# Administering a controller

Install a controller, check its deployment and inspect IAM policies.

The [AWS](../deploy/aws/README.md) and [containerd](../deploy/containerd/README.md) deployments say how to make and change a controller.

## Installing

`pumpkin-admin install` brings the controller host to its release: the `pumpkin` user, `pumpkin-admin` itself, `/etc/pumpkin/controller.toml`, the host file, which names the settings that `--settings` gives, the controller's systemd units, and sshd's member-only configuration. It copies the members' keys first, and changes nothing else if that copy fails. It writes a file only where it differs, reloads only what changed, and says each change, so a second run says nothing.

Use `pumpkin-admin check-members <dir>` to check a directory of `<member>.pub` files before installing the keys. It reports the location of each invalid name or key.

The settings name the members' list in `[deployment] members`: an SSM parameter's ARN, or a file's absolute path. Each line of the list, but a blank one, is `<member> <key>`, the key being the line of the member's `~/.config/pumpkin/ssh/key.pub`. A list with any other line, or with a key twice, is refused whole.

## Checking a deployment

`pumpkin-admin check` reads the deployment settings and inspects the resources they name. It asks IAM to simulate the policies of the [roles](#policies) it finds for the controller, the EC2 timer, sandbox instances and Modal image imports. It reports each problem and how to fix it. It also reports any public IPv4 address it couldn't check and any policy statements it couldn't simulate. If it has nothing to report, it prints nothing.

## The controller's own commands

`pumpkin-admin install` sets up systemd timers for the recurring commands, so they seldom need running by hand. On EC2, `idle` powers off the controller after 30 minutes of inactivity. Before an upgrade, `active --wait` waits for the jobs to end, as [the AWS deployment](../deploy/aws/README.md) says.

## Policies

`pumpkin-admin policy` prints a principal's policy as IAM's JSON: each statement that this build's calls need as that principal, and nothing else. Each value that only a deployment knows is a placeholder that Terraform's `templatefile` fills, `${name}` with a string and `${jsonencode(name)}` with a list.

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

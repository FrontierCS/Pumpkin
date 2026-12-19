# Administering a controller

This page is for a controller's administrator. It says what `pumpkin-admin`'s commands do beyond the lines that `pumpkin-admin --help` gives them. The [AWS](../deploy/aws/README.md) and [containerd](../deploy/containerd/README.md) deployments say how to make and change a controller.

## Installing

`pumpkin-admin install` brings the controller host to its release: the `pumpkin` user, `pumpkin-admin` itself, `/etc/pumpkin/controller.toml`, the host file, which names the settings that `--settings` gives, the controller's systemd units, and sshd's member-only configuration. It copies the members' keys first, and changes nothing else if that copy fails. It writes a file only where it differs, reloads only what changed, and says each change, so a second run says nothing. On `containerd`, it copies itself to `/usr/local/sbin/pumpkin-admin`, outside the release, so that copy's help names `docs/` pages without a location.

The settings name the members' list in `[deployment] members`: an SSM parameter's ARN, or a file's absolute path. Each line of the list, but a blank one, is `<member> <key>`, the key being the line of the member's `~/.config/pumpkin/ssh/key.pub`. A member's name is 1 to 32 of a-z, 0-9 and `-`, starting with a letter. A list with any other line, or with a key twice, is refused whole.

## Checking a deployment

`pumpkin-admin check` reads the settings, what they name, and the controller's instance, and asks IAM's policy simulator about the policies of the `controller`, `timer`, `sandbox` and `modal-pull` principals. It can't see what only a running controller shows, and it says so. It says each problem on a line of its own, with the resource, what is wrong and what to fix, and nothing when there is none.

## The controller's own commands

`pumpkin-admin install` sets up systemd timers that run `members` and, on `ec2`, `release` and `idle`, so that they seldom need running by hand. `active` prints each active job's id, member, state, release and envelope. Before an upgrade, `active --wait` waits for the jobs to end, as [the AWS deployment](../deploy/aws/README.md) says.

## Policies

`pumpkin-admin policy` prints a principal's policy as IAM's JSON: each statement that this build's calls need as that principal, and nothing else. Each value that only a deployment knows is a placeholder that Terraform's `templatefile` fills, `${name}` with a string and `${jsonencode(name)}` with a list.

- `controller`: the controller's role, which its jobs' providers use.
- `timer`: the role of the EC2 timer, which terminates instances.
- `sandbox`: the EC2 provider's instances' role, which pulls their images.
- `modal-pull`: the role that Modal assumes to import the roles' images.
- `client`: what a machine whose configuration names `[controllers.<name>]` needs.
- `check`: what `pumpkin-admin check` needs to read the deployment.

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

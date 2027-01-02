# Sandboxes on EC2

For whoever runs Pumpkin's drivers on AWS and wants each sandbox on an EC2 instance of its own. `pumpkin-ec2` is a [provider's program](../../../provider-programs.md) in one file, and the Terraform module beside it makes what that needs. Copy both into a repository of your own, and change them.

It starts with `python3` 3.9 or newer, and gets boto3 by [`uv`](https://docs.astral.sh/uv/) from PyPI, once on each machine. On the driver's machine, a sandbox takes three seconds of CPU, 8 MB while it starts and again while it ends, beside 1.5 GB for all together, and 2 MB while it runs.

## Setting it up

1. Run the driver on a machine in the VPC of the sandboxes' instances, with `ssh`, `ssh-keygen`, `python3`, `uv`, BuildKit and `docker-credential-ecr-login`.
2. See that the account's [quota of vCPUs](https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/ec2-on-demand-instances.html#ec2-on-demand-instances-limits) in the region holds all sandboxes that run at once. A new account has 5 at most. A sandbox waits for room until its start's time is up.
3. If the account's default key for EBS is one of your own, let the driver's role [use it](https://docs.aws.amazon.com/ebs/latest/userguide/ebs-encryption-requirements.html#ebs-encryption-permissions). Otherwise EC2 ends each instance as it boots.
4. Have each machine that runs the driver get the program: by a path there, or by an address where a plain `curl` finds it, such as at a commit of your repository.
5. Call the module from a Terraform root of your own. On [the controller](../controller/README.md) beside it, do as the [team's root](../team/sandboxes.tf) does. On another machine:

```hcl
provider "aws" {
  region = "us-west-1"
}

resource "aws_ecr_repository" "roles" {
  name         = "pumpkin/roles"
  force_delete = true # With its images, or `terraform destroy` would fail.
}

# An image also holds its role's assets, and is billed for as long as it is kept.
resource "aws_ecr_lifecycle_policy" "roles" {
  repository = aws_ecr_repository.roles.name
  policy = jsonencode({
    rules = [{
      rulePriority = 1
      selection    = { tagStatus = "any", countType = "sinceImagePulled", countUnit = "days", countNumber = 3 }
      action       = { type = "expire" }
    }]
  })
}

module "sandboxes" {
  source    = "./sandboxes"
  name      = "pumpkin"
  subnet_id = "subnet-0123456789abcdef0"
  program   = "/opt/pumpkin/pumpkin-ec2"
  classes   = { compute = { instance_type = "c6a.2xlarge" } }
  driver = {
    role_name         = "driver"
    role_arn          = "arn:aws:iam::123456789012:role/driver"
    security_group_id = "sg-0123456789abcdef0"
    repository_arn    = aws_ecr_repository.roles.arn
  }
}

output "settings" {
  value = module.sandboxes.settings
}
```

6. Put what `terraform output -raw settings` prints into `pumpkin.toml`, after these tables:

```toml
[buildkit]
host = "unix:///run/buildkit/buildkitd.sock"

[registries.aws]
address = "123456789012.dkr.ecr.us-west-1.amazonaws.com"
credential_helper = "ecr-login"
```

The program acts as [boto3 finds credentials](https://docs.aws.amazon.com/boto3/latest/guide/credentials.html): by the default profile of `~/.aws`, or else as the role of the instance that it runs on. To use another profile, add `profile = "<name>"` to the provider's settings. Run `pumpkin` with `AWS_PROFILE` set to the same one, which `docker-credential-ecr-login` goes by, or ECR may refuse the push with a 403. Nothing checks that the instances have the `cpu_features`, which are flags of `/proc/cpuinfo`.

## What keeps a sandbox in

A sandbox's containers run in Docker, as [the Docker provider](../../../../src/providers/docker/README.md) runs them, on the instance's kernel. An escape reaches that instance, which has no role, no login to the registry, and no way to another sandbox's, but reaches HTTPS addresses.

It could also take the role of Systems Manager's [Default Host Management](https://docs.aws.amazon.com/systems-manager/latest/userguide/fleet-manager-default-host-management-configuration.html), if the account has that on. So give the role no more rights than AWS does, or leave it off in the sandboxes' region.

## How a sandbox ends

- **Its session ends,** or its driver does: at once, and the instance ends itself. A delete waits until AWS says that it has, which takes some 20 seconds.
- **The driver's machine falls silent:** within three minutes.
- **Its time is over:** at the [hard end](../../../providers.md#how-long-a-sandbox-can-last). Soon after, a timer in EventBridge Scheduler ends the instance from outside. No message says when the timer may not, so that the instance runs on if nothing else ends it.
- **No container has started:** an hour after the instance's boot.

To look at a running sandbox, run `ssh -F ~/.cache/pumpkin-ec2/<sandbox>/ssh_config machine docker ps`. To read an instance's console, run `aws ec2 get-console-output --latest --instance-id <id>` before it ends.

## Keeping it current

**Run `terraform apply` each month, and after each [bulletin](https://alas.aws.amazon.com/alas2023.html) on a container escape,** and put the output into `pumpkin.toml` again, as the controller beside it does by itself. An instance boots AWS's image for Cloud9 and never updates itself, so only an apply brings your sandboxes a fixed kernel and Docker. And once AWS has deleted the last apply's image, nothing launches. A run that goes on keeps the image that it began with.

Once `terraform plan` warns that AWS makes no new image, give the module one of your own as `sandbox_image_id`, with cloud-init, Linux 6.12 or later, and Docker as new as [the Docker provider](../../../../src/providers/docker/README.md) needs. An instance turns off the agent of Systems Manager only as the service `amazon-ssm-agent`.

**Let every run end before you change a class's `instance_type` or remove a class.** Neither the driver nor a timer may end the instances of a removed class.

**To take a newer boto3,** change its version in the program's first lines and delete those of the others. `uv tree --script pumpkin-ec2` then shows which to name in their place.

## Taking it down

Let every run end, and [reap](../../../running.md#stopping-runs-and-cleaning-up) what one left behind, as AWS deletes no security group that an instance has. Then run `terraform destroy`. The images go too, so no recorded run can use them again.

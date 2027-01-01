# A controller on AWS

This Terraform module makes one team's Pumpkin [controller](../../../glossary.md#controller), and nothing for its sandboxes. An administrator with AWS administrator credentials follows this page to set up, change, and tear down the deployment. Every resource's name includes `pumpkin-<name>`, where `<name>` is the team's name, so teams can share an account.

## Trust

Admit only members who trust one another. Every member's jobs run as the controller's one Unix user, `pumpkin`, which has access to the controller's root BuildKit daemon. So any member can read or change other members' jobs and records, and the upstream keys of running jobs. The members list prevents accidents, not a hostile member.

## Cost

- The controller, an `m7i.4xlarge` by default, is billed while it runs. It [stops itself](../../../controller.md#the-controllers-own-commands) when idle, and starts again for a member's next command.
- Its volumes and its Elastic IP address are billed whether or not it runs.
- Not included: ECR storage, and the sandboxes.

## Set up

Setting up a team takes three steps: create the account's state bucket once, apply the team's Terraform root, and give each member the client configuration and policy that the root's outputs print.

### Once per account

The administrator does this once in each AWS account, from their own machine with the AWS CLI. Terraform keeps each team's state in this bucket, so no laptop can lose it. Set `state_region` to the bucket's region and `account` to the AWS account ID:

```sh
state_region=us-west-1
account=123456789012
bucket="pumpkin-tfstate-$account-$state_region"
if [ "$state_region" = us-east-1 ]; then
    aws s3api create-bucket --bucket "$bucket" --region "$state_region"
else
    aws s3api create-bucket --bucket "$bucket" --region "$state_region" \
        --create-bucket-configuration "LocationConstraint=$state_region"
fi
```

After creation succeeds, enable versioning, so that a bad state write can be undone:

```sh
aws s3api put-bucket-versioning --bucket "$bucket" --region "$state_region" \
    --versioning-configuration Status=Enabled
```

For teams using `modal_workspaces`, check `aws iam list-open-id-connect-providers` for `oidc.modal.com`. If the account lacks that OIDC provider, create it:

```sh
aws iam create-open-id-connect-provider --url https://oidc.modal.com --client-id-list oidc.modal.com
```

### Per team

The administrator needs Terraform 1.15.9 or later. Keep the team's root in its own directory or repository, including its AWS provider configuration, tags, backend, and Terraform lock file.

1. Copy the [team's root](../team/main.tf). Use the release URL shown beside `source` and substitute your tag. Set the provider region, team name, VPC, public subnet, and `modal_workspaces` (workspace IDs or `[]`). See [module inputs](variables.tf), and [Providers](#providers) for where the sandboxes run.
2. In `terraform.tfvars`, set `pumpkin_release` to the complete line of that release's `pumpkinversion` asset, as a string: `pumpkin_release = "<url> <sha256>"`. This pins the controller installation.
3. Replace the example `members` with each member's public keys, including yours. `members = {}` admits nobody.
4. Clients in the VPC reach port 22 at the controller's private address. Set `ssh_from` to external clients' address blocks, or `[]` for VPC-only access. External clients take the public address, which a comment in `client_config` gives.
5. Expose the [outputs](#what-the-outputs-feed) you need, following the root's `client_config` example.

In the team's root, set `team` to its configured name. For an existing deployment, follow the [cutover](#cutover) before applying. The commands use `bucket` and `state_region` from [Once per account](#once-per-account), so set those again in a new shell:

```sh
team=research
terraform init -backend-config="bucket=$bucket" \
    -backend-config="key=$team/terraform.tfstate" -backend-config="region=$state_region" &&
    terraform plan -out=pumpkin.tfplan
```

Review the plan, then run `terraform apply pumpkin.tfplan`. The controller then boots for some minutes, and refuses every key meanwhile. After ten, [its first boot failed](#versions).

### What the outputs feed

- `terraform output -raw client_config` prints the controller's tables for the [`pumpkin.toml`](../../../configuration.md#examples) that the team commits, beside its `[upstreams]`. The `start` needs AWS CLI v2 on the member's machine. With `modal_workspaces`, it holds the table of a provider on Modal too, whose program and classes the team adds.
- `terraform output -raw client_policy_arn` names the IAM policy a member's machine needs. Attach it through the team's root, or set `role` to the machine's IAM role name and run `aws iam attach-role-policy --role-name "$role" --policy-arn "$(terraform output -raw client_policy_arn)"`. For an IAM user, use `attach-user-policy` with `--user-name`. See [the client policy](policies/client.json.tftpl).
- `terraform output -raw modal_secret_command` prints the `modal secret create` command each Modal workspace runs once so Modal can pull role images from ECR. The secret names a role that Modal assumes, and holds no credentials of yours.

## Logging in to the controller

For a step that runs a command on the controller, log in as `ubuntu` by EC2 Instance Connect, from a machine that may reach port 22. If the controller is off, a member's `./pumpkin view` starts it. Set `team` and `region` to the deployment's, and `address` to the IP address in `client_config` that the machine reaches:

```sh
id=$(aws ec2 describe-instances --region "$region" \
    --filters "Name=tag:Name,Values=pumpkin-$team-controller" Name=instance-state-name,Values=running \
    --query 'Reservations[].Instances[].InstanceId' --output text)
aws ec2-instance-connect ssh --region "$region" --instance-id "$id" --os-user ubuntu \
    --connection-type direct --instance-ip "$address"
```

## Members

**Enroll a machine.**

1. The member sends the administrator the machine's ed25519 public key, such as `~/.ssh/id_ed25519.pub`. `ssh-keygen -t ed25519` makes one.
2. The administrator adds it under the member's name in `members` and applies. Names start with a lowercase letter and contain 1–32 lowercase letters, digits, or hyphens. On the controller, `ssh-keygen -l -f /etc/ssh/keys/ssh_host_ed25519_key.pub` prints the fingerprint of its host key, for the member.
3. Within a minute the controller loads the list. If it can't, it keeps the last one, and [`ls` says so](#checking-a-deployment).
4. The member configures the client with the [team outputs](#what-the-outputs-feed), and runs `./pumpkin view` from a task repository pinned to the release. It starts the controller if that is off, stops at the unknown host key, and names the `ssh` command that shows it. The member runs that, accepts the key if its fingerprint is that one, and runs `./pumpkin view` again.

**Revoke a key.** The administrator removes its line and applies. Within a minute the controller refuses new logins with that key. Open connections stay open, but an idle `serve` connection closes after a minute. One behind a visible list of runs in `view` is never idle.

If a former member may be hostile, replace the controller and its data volumes, because they had root access. Follow the [cutover](#cutover) with `-replace=module.pumpkin.aws_instance.controller`, `-replace=module.pumpkin.aws_ebs_volume.controller`, and `-replace=module.pumpkin.aws_ebs_volume.engine`. This deletes the run records, SSH host key, BuildKit's cache, and build staging. Also have members rotate the upstream keys and Modal tokens that their jobs sent while that member was admitted. A run sent before a member replaces an upstream key or a Modal token keeps using the old one until it ends.

**Review logins.** On the controller, `sudo journalctl --unit=ssh --grep 'Accepted publickey for pumpkin'` shows each login's key fingerprint. `ssh-keygen -l -f /etc/ssh/pumpkin/members` lists each member's fingerprints. For each unlisted key, `sshd` logs `AuthorizedKeysCommand path is not absolute`. The message is harmless.

## Checking a deployment

- **After each apply,** wait a minute and run `./pumpkin ls` as a member. If the controller is off, `./pumpkin view` starts it. `ls` names each unit that fails on the controller. While `pumpkin-members.service` fails, whoever you took off the list still gets in. While `pumpkin-release.service` fails, the controller stays on its old release. On the controller, `sudo journalctl --unit=<unit>` gives the reason.
- **For the controller's rights,** run the [hello example](../../hello/task.star).
- **For changes by hand,** run `terraform plan`. It shows no policy that somebody attached beside [the module's](policies).

## Changing a deployment

### Versions

Take the module's `ref` and `pumpkin_release` from one release. Members' task repositories pin that release or a compatible later one.

For a routine release update within the same envelope major version, update the module's `ref` and `pumpkin_release` together and apply. Terraform updates the settings parameter without replacing the controller instance. Within a minute, `pumpkin-release.timer` downloads and verifies the release under `/opt/pumpkin/releases/<sha256>`, runs the new release's `pumpkin-admin install`, and atomically swaps `/opt/pumpkin/current` while keeping some earlier releases for rollback. Running jobs continue on their pinned binaries until they finish.

Use a [cutover](#cutover) for a major envelope change, a host software change, a new `controller_build_parallelism`, `controller_buildkit_*` or `controller_instance_type` value, or a replacement of the controller's instance or volumes. To pick up a newer Ubuntu image at the same release, add `-replace=module.pumpkin.aws_instance.controller` to the cutover plan. Its records volume keeps run records and the host key, and its engine volume keeps BuildKit's cache and build staging.

`terraform apply` doesn't say when the first boot fails: the controller refuses every key, and powers off 30 minutes later. Read `/var/log/cloud-init-output.log` on the controller, fix the cause, then replace the instance as above.

The settings carry an `envelope` version, `M.m`. This module writes `4.0`. A job accepts settings of its own major version. Otherwise it explains how to proceed. A job's `~pumpkin/jobs/<id>/release` names its build, and its `envelope` file names the versions it accepts, such as `^4.0` for 4.0 or any later 4.x.

### Providers

`settings` in the team's module call gives the tables of the controller's providers, by [programs](../../../providers.md#a-provider-as-a-program), as they stand in `pumpkin.toml`. The next job uses a change. For [sandboxes on EC2](../sandboxes/README.md), the root passes on what that module gives. Another program's could be:

```hcl
settings = <<-EOT
  [providers.lab.program]
  program = "https://example.org/pumpkin-lab-1.2 7e12e5df4bae12cb21581ba157ced20e1986a0508dd10d0e8a4ab9a4cf94e85c"
  images = { registry = "aws", repository = "pumpkin-research/roles" }

  [providers.lab.program.classes.large]
  cpu_millis = 64000
  memory_bytes = 256000000000
  startup_seconds = 600
EOT
```

A mistake there stops each new job of the team, and Terraform doesn't look for one. So first put the text into a file after `[buildkit]` and `[registries.aws]`, as this [example](../../../configuration.md#examples) has its own, and run `./pumpkin check --config <file> <task>`.

`[registries.aws]` is the team's ECR, whose `pumpkin-<name>/roles` the controller may push to. A program runs as `pumpkin`, whose files any member's job can read, with `uv`, Python and AWS CLI v2 on its `PATH`, and has the rights of the controller's role. The output `driver` names that role, for a policy that gives it more.

### Cutover

A cutover drains the controller first, so that no active job meets the change. [Versions](#versions) says which changes need one. If CI applies the team's root, use a separate merged pull request for each apply, and run any `-replace` outside them. The administrator does each step unless it names the members.

1. **Drain.** Set `drain = {}` (or `drain = { reason = "upgrading host" }`) in the team's module call and apply. The controller refuses new jobs and lets active jobs finish, showing the drain status and reason in `pumpkin ls` and job refusals.
2. **Wait for active jobs.** Run `sudo pumpkin-admin active --wait` on the controller to list active jobs (their ID, member, state, release, and envelope) and wait until none remain. Ctrl-C detaches without stopping running jobs. A job whose run has started ends by the run's hard end. A job still building goes on to its build and its run.
3. **Copy records.** Before the records volume is replaced, each member copies the records they keep. In a task repository, they set `run_id` to each run's ID and run `./pumpkin wait "$run_id"`. Check each copy in `.pumpkin/runs/<name>/<id>/`.
4. **Plan the change.** For a release, update the module's `ref` and `pumpkin_release` together, then run `terraform init -upgrade`. Run `terraform plan -out=pumpkin.tfplan`. Terraform ignores changes to the instance's first-boot script, so add `-replace=module.pumpkin.aws_instance.controller` for a major envelope change, a host software change, a new `controller_build_parallelism` or `controller_buildkit_*` value, or a replaced volume. Check the plan.
5. **Apply.** While drained, run `terraform apply pumpkin.tfplan`. A new records volume brings a new SSH host key. Members confirm it with the administrator before running the `ssh-keygen -R` command that `ssh` prints.
6. **Update members.** For a release, members [update the launcher and pin](../../../running.md#installing) in each task repository. If `client_config` changed, they replace their `[controllers.<name>]` table.
7. **End the drain.** Once a member's `./pumpkin ls` reaches the controller, set `drain = null` (or remove `drain`) and apply.

### From a deployment by `deploy/aws`

Earlier releases have the module there, and it also makes what sandboxes on EC2 need. So take the calls of both modules from the [team's root](../team), and move `classes` and `root_volume_gib` to that of the [sandboxes](../sandboxes/README.md). If the apply says that a name is taken, such as a launch template's, apply again: Terraform hadn't deleted the old one yet.

Follow the [cutover](#cutover), and plan with `-replace=module.pumpkin.aws_instance.controller`. The commands here use `team` and `region`, as [above](#logging-in-to-the-controller). Before you apply:

- See that the region has room for one more Elastic IP address. If AWS refuses it, the old controller is already gone. These print how many the account has there, and how many it may have:

  ```sh
  aws ec2 describe-addresses --region "$region" --query 'length(Addresses)'
  aws service-quotas get-service-quota --region "$region" --service-code ec2 \
      --quota-code L-0263D0A3 --query Quota.Value
  ```

- Once no job is active, have each member who runs roles on Modal run `./pumpkin reap`. After the apply, their older build can't delete there what a lost run left, which is billed until the run's [hard end](../../../providers.md#how-long-a-sandbox-can-last).
- Pumpkin no longer makes a key of its own. So have each member send the public key that their `ssh` uses, and list it beside the old one, as in [Members](#members). After the apply they accept the host key once. Or they name the old key, `~/.config/pumpkin/ssh/key`, as `IdentityFile` in their `ssh` configuration.
- Wait until this prints no instance. The apply deletes the sandboxes' security group, and fails while an instance has it:

  ```sh
  aws ec2 describe-network-interfaces --region "$region" \
      --filters "Name=group-name,Values=pumpkin-$team-sandbox" \
      --query 'NetworkInterfaces[].Attachment.InstanceId' --output text
  ```

- Have members leave the controller alone until they have the new release. Any command of the older one, even `ls`, starts the controller while the apply takes it down.

After you apply, delete what Image Builder made, as the images of machines stay billed. The first command prints the ID of each image, for the second:

```sh
aws ec2 describe-images --region "$region" --owners self \
    --filters "Name=name,Values=pumpkin-$team *" --query 'Images[].ImageId' --output text
aws ec2 deregister-image --region "$region" --delete-associated-snapshots --image-id "$image"
aws logs delete-log-group --region "$region" --log-group-name "/aws/imagebuilder/pumpkin-$team"
```

Members need AWS CLI v2, which the `start` in `client_config` runs. What `client_config` prints replaces their `[controllers.<name>]` tables, `[controllers.<name>.aws.modal]` included. To reap a run that the drain left behind, use the build that ran it, with the new address, as `<ip>:22`, in a table named `[controllers.<name>.ssh]`. It logs in with the old key, so leave that listed until then.

## Teardown

Teardown cannot be undone. `terraform destroy` deletes the controller and its data volumes, with the SSH host key and every run record that no member copied. It deletes the team's ECR repositories with their images, so no record's images can be pulled again. The account keeps its state bucket and Modal OIDC provider.

1. Drain, wait for active jobs, and copy the records to keep, as in [cutover](#cutover) steps 1 to 3. Then have each member run `./pumpkin reap`, as `terraform destroy` waits for every sandbox that a lost run left. Copy any images you still need.
2. Detach the [client policy](#what-the-outputs-feed) from each role and user that has it. Otherwise `terraform destroy` stops at it, and the controller stays on and billed. In the team's root, these print who has it, and detach it from a role:

   ```sh
   policy=$(terraform output -raw client_policy_arn)
   aws iam list-entities-for-policy --policy-arn "$policy"
   aws iam detach-role-policy --role-name "$role" --policy-arn "$policy"
   ```

3. In the team's initialized Terraform root, run `terraform destroy`, review the plan, and confirm.

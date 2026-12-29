# AWS deployment

This Terraform module deploys one team's Pumpkin [controller](../../docs/glossary.md#controller) and EC2 sandboxes. An administrator with AWS administrator credentials follows this page to set up, change, and tear down the deployment. Every resource's name includes `pumpkin-<name>`, where `<name>` is the team's name, so teams can share an account.

## Trust

Admit only members who trust one another. Every member's jobs run as the controller's one Unix user, `pumpkin`, which has access to the controller's root BuildKit daemon. So any member can read or change other members' jobs and records, and the upstream keys of running jobs. The members list prevents accidents, not a hostile member. A sandbox escape reaches the sandbox's own EC2 instance and that instance's role, which can pull every image in the team's repositories.

## Cost

- The controller, an `m7i.4xlarge` by default, is billed while it runs. The [idle timer](../../docs/controller.md#ec2-timers) stops it after a period without jobs or SSH sessions.
- Its volumes are billed whether or not it runs.
- A class without `usd_per_hour` is left out of the costs in `ls` and run summaries. To count a class's sandboxes, give it its price.
- Not included: sandbox instances (shutdown scheduled for the run's [hard end](../../docs/providers.md#how-long-a-sandbox-can-last)), ECR storage, AMI snapshots, and Modal.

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

1. Copy the [minimal team root](examples/team/main.tf). Use the release URL shown beside `source` and substitute your tag. Set the provider region, team name, VPC, public subnet, and `modal_workspaces` (workspace IDs or `[]`). Replace the example `classes` with the classes of EC2 sandbox your tasks need, under names of your choosing. See [module inputs](variables.tf).
2. In `terraform.tfvars`, set `pumpkin_release` to the complete line of that release's `pumpkinversion` asset, as a string: `pumpkin_release = "<url> <sha256>"`. This pins the controller installation.
3. Replace the example `members` with each member's public keys, including yours. `members = {}` admits nobody. A machine makes its key, `~/.config/pumpkin/ssh/key.pub`, on its first command that names a controller, before it looks the controller up. So members can send their keys before the first apply.
4. Clients in the VPC reach port 22 at the controller's private address. Set `ssh_from` to external clients' address blocks, or `[]` for VPC-only access. External clients set `ssh_interface = "public_ip"` in `[controllers.<name>.aws]`.
5. Expose the [outputs](#what-the-outputs-feed) you need, following the root's `client_config` example.

In the team's root, set `team` to its configured name. For an existing deployment, follow the [cutover](#cutover) before applying. The commands use `bucket` and `state_region` from [Once per account](#once-per-account), so set those again in a new shell:

```sh
team=research
terraform init -backend-config="bucket=$bucket" \
    -backend-config="key=$team/terraform.tfstate" -backend-config="region=$state_region" &&
    terraform plan -out=pumpkin.tfplan
```

Review the plan, then run `terraform apply pumpkin.tfplan`. The first apply waits while Image Builder bakes the sandbox AMI.

### What the outputs feed

- `terraform output -raw client_config` prints the `[controllers.<name>.aws]` table for each member's configuration. Members add `[upstreams]` and, for Modal runs, `[controllers.<name>.aws.modal]`, as [Configuration](../../docs/configuration.md) explains.
- `terraform output -raw client_policy_arn` names the IAM policy a member's machine needs. Attach it through the team's root, or set `role` to the machine's IAM role name and run `aws iam attach-role-policy --role-name "$role" --policy-arn "$(terraform output -raw client_policy_arn)"`. For an IAM user, use `attach-user-policy` with `--user-name`. See [the client policy](policies/client.json.tftpl).
- `terraform output -raw modal_secret_command` prints the `modal secret create` command each Modal workspace runs once so Modal can pull role images from ECR.

## Members

**Enroll a machine.**

1. The member configures the client with the [team outputs](#what-the-outputs-feed). They run `./pumpkin ls` from a task repository pinned to the release. The first connection generates a key, is refused as expected, and prints `~/.config/pumpkin/ssh/key.pub`. They send that line to the administrator.
2. The administrator adds it under the member's name in `members` and applies. Names start with a lowercase letter and contain 1–32 lowercase letters, digits, or hyphens. Each machine needs its own `ssh-ed25519` key.
3. Within a minute the controller loads the list. If it is invalid, the controller keeps its last valid list. On the controller, `sudo journalctl --unit=pumpkin-members.service` gives the reason.
4. The member retries `./pumpkin ls`.

**Revoke a key.** The administrator removes its line and applies. Within a minute the controller refuses new logins with that key. Open connections stay open, but an idle `serve` connection closes after a minute.

If a former member may be hostile, replace the controller and its data volumes, because they had root access. Follow the [cutover](#cutover) with `-replace=module.pumpkin.aws_instance.controller`, `-replace=module.pumpkin.aws_ebs_volume.controller`, and `-replace=module.pumpkin.aws_ebs_volume.engine`. This deletes the run records, SSH host key, BuildKit's cache, and build staging. Also have members rotate the upstream keys and Modal tokens that their jobs sent while that member was admitted. A run sent before a member replaces an upstream key or a Modal token keeps using the old one until it ends.

**Review logins.** On the controller, `sudo journalctl --unit=ssh --grep 'Accepted publickey for pumpkin'` shows each login's key fingerprint. `ssh-keygen -l -f /etc/ssh/pumpkin/members` lists each member's fingerprints. For each unlisted key, `sshd` logs `AuthorizedKeysCommand path is not absolute`. The message is harmless.

## Checking a deployment

- **What somebody changed by hand:** `terraform plan` shows it in what the module made, such as [each role's policy](policies). It doesn't show a policy that somebody attached beside that.
- **Whether the rights suffice:** run the [hello example](../../docs/examples/hello/task.star) on an EC2 class. If IAM refuses a call, for example by a policy of your organization, the run fails with AWS's message, which names the role, the action and the resource. Of ECR, it says only that the registry refused access.
- **What shows only when it is needed:** whether Modal may pull the images, whether the controller may read the console of an instance that doesn't start, and whether the timer may end an instance. The timer does so only when neither the run's driver nor the instance itself has, and no message says that it was refused.

## Changing a deployment

### Versions

Take the module's `ref` and `pumpkin_release` from one release. Members' task repositories pin that release or a compatible later one.

For a routine release update within the same envelope major version, update the module's `ref` and `pumpkin_release` together and apply. Terraform updates the settings parameter without replacing the controller instance. Within a minute, `pumpkin-release.timer` downloads and verifies the release under `/opt/pumpkin/releases/<sha256>`, runs the new release's `pumpkin-admin install`, and atomically swaps `/opt/pumpkin/current` while keeping some earlier releases for rollback. Running jobs continue on their pinned binaries until they finish.

Use a [cutover](#cutover) for a major envelope change, a host software change, a new `controller_build_parallelism` or `controller_buildkit_*` value, an instance-type change, or an instance or volume replacement. To pick up a newer Ubuntu image at the same release, add `-replace=module.pumpkin.aws_instance.controller` to the cutover plan. Its records volume keeps run records and the host key, and its engine volume keeps BuildKit's cache and build staging.

If the first boot fails, the controller powers off 30 minutes later. Read `/var/log/cloud-init-output.log` on the controller, fix the cause, then replace the instance as above.

The settings carry an `envelope` version, `M.m`. This module writes `2.0`. A job accepts settings of its own major version. Otherwise it explains how to proceed. A job's `~pumpkin/jobs/<id>/release` names its build, and its `envelope` file names the versions it accepts, such as `^2.0` for 2.0 or any later 2.x.

### Changes

Changing an EC2 class or its AMI creates a launch template version for later jobs. A replaced AMI and its snapshots stay billable until you deregister it as in [Teardown](#teardown). The controller's IAM policy allows only the current instance types, so [drain](#cutover) before changing a class's instance type. To change a Modal class or profile, edit `[controllers.<name>.aws.modal]` on the client. The next job uses it.

### Cutover

A cutover drains the controller first, so that no active job meets the change. [Versions](#versions) says which changes need one. If CI applies the team's root, use a separate merged pull request for each apply, and run any `-replace` outside them. The administrator does each step unless it names the members.

1. **Drain.** Set `drain = {}` (or `drain = { reason = "upgrading host" }`) in the team's module call and apply. The controller refuses new jobs and lets active jobs finish, showing the drain status and reason in `pumpkin ls` and job refusals.
2. **Wait for active jobs.** Run `sudo pumpkin-admin active --wait` on the controller to list active jobs (their ID, member, state, release, and envelope) and wait until none remain. Ctrl-C detaches without stopping running jobs. A job whose run has started ends by the run's hard end. A job still building goes on to its build and its run.
3. **Copy records.** Before the records volume is replaced, each member copies the records they keep. In a task repository, they set `run_id` to each run's ID and run `./pumpkin wait "$run_id"`. Check each copy in `.pumpkin/runs/<name>/<id>/`.
4. **Plan the change.** For a release, update the module's `ref` and `pumpkin_release` together, run `terraform init -upgrade`, then `terraform plan -out=pumpkin.tfplan`. Terraform ignores changes to the instance's first-boot script, so add `-replace=module.pumpkin.aws_instance.controller` for a major envelope change, a host software change, a new `controller_build_parallelism` or `controller_buildkit_*` value, or a replaced volume. Check the plan.
5. **Apply and verify.** While drained, run `terraform apply pumpkin.tfplan`. A new records volume brings a new SSH host key. Members confirm it with the administrator before running the `ssh-keygen -R` command in the client's refusal. Once a member's `./pumpkin ls` reaches the controller, set `drain = null` (or remove `drain`) and apply.
6. **Update members.** For a release, members [update the launcher and pin](../../docs/running.md#installing) in each task repository.

## Teardown

Teardown cannot be undone. `terraform destroy` deletes the controller and its data volumes, with the SSH host key and every run record that no member copied. It deletes the team's ECR repositories with their images, so no record's images can be pulled again. Image Builder's AMIs and their snapshots survive and stay billable until the last step. The account keeps its state bucket and Modal OIDC provider.

1. Drain, wait for active jobs, and copy the records to keep, as in [cutover](#cutover) steps 1 to 3. Copy any images you still need.
2. Set `region` to the provider region in the team's root. List the AMIs that the account owns there. Record the IDs of those built by the team's image recipe, `pumpkin-<team>`:

   ```sh
   aws ec2 describe-images --region "$region" --owners self --include-disabled \
       --query 'Images[].{ID:ImageId,Name:Name,Created:CreationDate}' --output table
   ```

3. In the team's initialized Terraform root, run `terraform destroy`, review the plan, and confirm.
4. For each recorded AMI, set `ami` to its ID and delete it with its snapshots: `aws ec2 deregister-image --region "$region" --image-id "$ami" --delete-associated-snapshots`.

# AWS deployment

This Terraform module deploys one team's Pumpkin [controller](../../docs/glossary.md#controller) and EC2 sandboxes. An administrator with AWS administrator credentials follows this page to set up, change, and tear down the deployment. Every resource name starts with `pumpkin-<name>`, where `<name>` is the team's name, so teams can share an account.

## Trust

Admit only members who trust one another. Every member's jobs run as the controller's one Unix user, `pumpkin`, whose `docker` group gives root access. So any member can read or change other members' jobs and records, and the upstream keys of running jobs. The members list and `cancel`'s default prevent accidents, not a hostile member. A sandbox escape reaches only the sandbox's own EC2 instance.

## Cost

These are estimates, made in November 2026, for the defaults in `variables.tf`. AWS prices change.

- The controller, an `m7i.4xlarge`, costs about $0.94 per hour while it runs in us-west-1, and less in us-east-1 and us-west-2. It stops after about 30 minutes with no jobs or SSH sessions.
- Its volumes cost about $110 per month at us-east-1 rates, and more elsewhere, whether or not it runs.
- The default `classes` give no `usd_per_hour`, so the costs that `ls` and run summaries report leave EC2 sandboxes out. To count them, set `classes` with a price for each class, which replaces the whole default.
- Not included: sandbox instances, each ended by its run's [hard end](../../docs/providers.md#how-long-a-sandbox-can-last), ECR storage, AMI snapshots, and Modal.

## Once per account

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

## Per team

The administrator needs Terraform 1.15.9 or later. Keep the team's root in its own directory or repository, including its AWS provider configuration, tags, backend, and Terraform lock file.

1. Copy the [minimal team root](examples/team/main.tf). Use the release URL shown beside `source` and substitute your tag. Set the provider region, team name, VPC, public subnet, and `modal_workspaces` (workspace IDs or `[]`). See [module inputs](variables.tf).
2. In `terraform.tfvars`, set `pumpkin_release` to the complete line of that release's `pumpkinversion` asset, as a string: `pumpkin_release = "<tag> <commit> <sha256>"`. This pins the controller installation.
3. Replace the example `members` with each member's public keys, including yours. `members = {}` admits nobody. A machine makes its key, `~/.config/pumpkin/ssh/key.pub`, at its first command that names a controller, before it looks the controller up, so members can send their keys before the first apply.
4. Clients in the VPC reach port 22 at the controller's private address. Set `ssh_from` to external clients' address blocks, or `[]` for VPC-only access. External clients set `ssh_interface = "public_ip"` in `[controllers.<name>]`.
5. Expose the [outputs](#what-the-outputs-feed) you need, following the root's `client_config` example.

For an existing deployment, keep its backend key and follow the [migration](#moving-an-existing-root-into-the-module) or [cutover](#cutover) before applying. In the team's root, set `team` to its configured name. The commands use `bucket` and `state_region` from [Once per account](#once-per-account), so set those again in a new shell:

```sh
team=research
terraform init -backend-config="bucket=$bucket" \
    -backend-config="key=$team/terraform.tfstate" -backend-config="region=$state_region" &&
    terraform plan -out=pumpkin.tfplan
```

Review the plan, then run `terraform apply pumpkin.tfplan`. The first apply waits while Image Builder bakes the sandbox AMI.

### Moving an existing root into the module

If this module previously served as the root, run `terraform state list` in the old root and match its resources to `deploy/aws/*.tf`. In the new root, add a `moved` block for each resource changing address, as in [Terraform's refactoring example](https://github.com/hashicorp/web-unified-docs/blob/4ec2d604280fff09cfca1d2648fed5cb51f81f14/content/terraform/v1.16.x/docs/language/modules/develop/refactoring.mdx#L371-L409):

```hcl
moved {
  from = aws_instance.controller
  to   = module.pumpkin.aws_instance.controller
}
```

[Drain first](#cutover), because the migration can destroy the old `settings` and `members` policies before moving their permissions to `run`. Once it is applied, drop the `moved` blocks.

## What the outputs feed

- `terraform output -raw client_config` prints the `[controllers.<name>]` table for each member's `~/.config/pumpkin/pumpkin.toml`. Members add `[upstreams]` and, for Modal runs, `[controllers.<name>.modal]`, as `./pumpkin help config` explains.
- `terraform output -raw client_policy_arn` names the IAM policy a member's machine needs. Attach it through the team's root, or set `role` to the machine's IAM role name and run `aws iam attach-role-policy --role-name "$role" --policy-arn "$(terraform output -raw client_policy_arn)"`. For an IAM user, use `attach-user-policy` with `--user-name`. See [the client policy](policies/client.json.tftpl).
- `terraform output -raw contributor_policy_arn` names the [policy](policies/contributor.json.tftpl) for a contributor running `cargo xtask live`.

## Members

**Enroll a machine.**

1. The member configures the client with the [team outputs](#what-the-outputs-feed). From a task repository pinned to the release, they run `./pumpkin ls`, adding `--controller` and the team's name if they have several controllers. The first connection generates a key and is refused, as expected, printing `~/.config/pumpkin/ssh/key.pub`. They send that line to the administrator.
2. The administrator adds it under the member's name in `members` and applies. Names start with a lowercase letter and contain 1–32 lowercase letters, digits, or hyphens. Each machine needs its own `ssh-ed25519` key.
3. Within a minute the controller loads the list. If it is invalid, the controller keeps its last valid list, and `sudo journalctl --unit=pumpkin-members.service` there gives the reason.
4. The member retries `./pumpkin ls`.

**Revoke a key.** The administrator removes its line and applies. Within a minute the controller refuses new logins with that key. Open connections stay open, but an idle `serve` connection closes after a minute.

A former member who may be hostile had root access, so replace the controller and its data volume. Follow the [cutover](#cutover) with `-replace=module.pumpkin.aws_instance.controller` and `-replace=module.pumpkin.aws_ebs_volume.controller`. This deletes the volume's run records and SSH host key.

**Review logins.** On the controller, `sudo journalctl --unit=ssh --grep 'Accepted publickey for pumpkin'` shows each login's key fingerprint. `ssh-keygen -l -f /etc/ssh/pumpkin/members` lists each member's fingerprints. For each unlisted key, `sshd` logs `AuthorizedKeysCommand path is not absolute`. This is expected: `sshd` reads the list's `none` as a command path and refuses the key.

## Changes

Changing an EC2 class or its AMI creates a launch template version for later jobs. A replaced AMI and its snapshots stay billable until you deregister it as in [Teardown](#teardown). The controller's IAM policy allows only the current instance types, so [drain](#cutover) before changing a class's instance type. To change a Modal class or profile, edit `[controllers.<name>.modal]` on the client, and the next job uses it.

## Versions

Use one release tag for the module's `ref`, `pumpkin_release`, and the members' task repositories, because only the controller's settings and data volume carry across releases.

Changing `pumpkin_release` replaces the controller instance, so do it in a [cutover](#cutover). The new instance boots the current Ubuntu 24.04 image and installs the pinned release. Its data volume keeps the build cache, run records, and host key. To pick up a newer Ubuntu image at the same release, add `-replace=module.pumpkin.aws_instance.controller` to the cutover plan.

If the first boot fails, the controller powers off 30 minutes later. Read `/var/log/cloud-init-output.log` on the controller, fix the cause, then replace the instance as above.

The settings carry an `envelope` version, `M.m`, which this module writes as `1.1`. A job accepts settings of its own major version and explains how to proceed otherwise. A job's `~pumpkin/jobs/<id>/release` names its build, and its `envelope` file names the versions it accepts, such as `^1.1` for 1.1 or any later 1.x.

## Cutover

Drain before a release, a major envelope change, a host software change, or a controller replacement, so that no active job meets the change. If CI applies the team's root, use a separate merged pull request for each apply, and run any `-replace` outside them. The administrator performs each step unless it names the members.

1. **Drain.** Set `draining = true` in the team's module call and apply. The controller refuses new jobs and lets active jobs finish.
2. **Wait for active jobs.** On the controller, `sudo ls "/run/user/$(id --user pumpkin)/pumpkin"` lists each job whose unit still runs. A job whose run has started ends by the run's hard end. A job still waiting for a build slot or building goes on to its build and its run. To see a job's release, set `job` to a listed ID and run `sudo cat "/home/pumpkin/jobs/$job/release"`. Proceed once the list is empty.
3. **Copy records.** Before a root or data volume is lost, each member copies the records they keep. In a task repository, they set `run_id` to each run's ID and run `./pumpkin wait "$run_id"`. Check each copy in `.pumpkin/runs/<name>/<id>/`.
4. **Plan the change.** For a release, update the module's `ref` and `pumpkin_release` together, run `terraform init -upgrade`, then `terraform plan -out=pumpkin.tfplan`. Check the plan, and repeat the plan command with any replacement it needs:
   - Changing `terraform_data.pumpkin_release` replaces the controller instance. If the plan instead creates that resource on an existing deployment, the old instance stays, so add `-replace=module.pumpkin.aws_instance.controller`.
   - When migrating an existing controller to a separate data volume, the plan creates `module.pumpkin.aws_ebs_volume.controller` and shrinks the root volume to 30 GiB. EBS cannot shrink it in place, so use a new `pumpkin_release` or the replacement above.
5. **Apply and verify.** While drained, run `terraform apply pumpkin.tfplan`. A new data volume brings a new SSH host key, which members confirm with the administrator before running the `ssh-keygen -R` command in the client's refusal. Once a member's `./pumpkin ls` reaches the controller, set `draining = false` and apply.
6. **Update members.** For a release, members [update the launcher and pin](../../docs/running.md#installing) in each task repository.

## Teardown

Teardown cannot be undone. `terraform destroy` deletes the controller and its data volume, with the SSH host key and every run record that no member copied. It deletes the team's ECR repositories with their images, so no record's images can be pulled again. Image Builder's AMIs and their snapshots survive and stay billable until the last step. The account keeps its state bucket and Modal OIDC provider.

1. Drain, wait for active jobs, and copy the records to keep, as in [cutover](#cutover) steps 1 to 3. Copy any images you still need.
2. Set `region` to the provider region in the team's root. List the AMIs that the account owns there, and record the IDs of those that the team's image recipe, `pumpkin-<team>`, built:

   ```sh
   aws ec2 describe-images --region "$region" --owners self --include-disabled \
       --query 'Images[].{ID:ImageId,Name:Name,Created:CreationDate}' --output table
   ```

3. In the team's initialized Terraform root, run `terraform destroy`, review the plan, and confirm.
4. For each recorded AMI, set `ami` to its ID and delete it with its snapshots: `aws ec2 deregister-image --region "$region" --image-id "$ami" --delete-associated-snapshots`.

## For developers

[`job/settings.rs`](../../crates/pumpkin/src/job/settings.rs) gives the rules for when a change to these settings needs a minor or a major envelope version. A new provider kind, or a new key beside a kind in `[providers.<name>]`, needs a major, because older releases reject both.

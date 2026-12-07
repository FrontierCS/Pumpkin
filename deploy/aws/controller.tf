# The team's controller: it builds the images and runs the drivers. It stops itself when idle, so
# between runs it costs only its volumes.

resource "aws_iam_role" "controller" {
  name               = "${local.prefix}-controller"
  description        = "Pumpkin's controller: run sandboxes in the envelope, and push their images"
  assume_role_policy = local.ec2_assume_role_policy
}

resource "aws_iam_role_policy" "controller" {
  name = "run"
  role = aws_iam_role.controller.id
  policy = templatefile("${path.module}/policies/controller.json.tftpl", {
    partition               = data.aws_partition.current.partition
    region                  = local.region
    account                 = local.account
    launch_template_arns    = [for template in aws_launch_template.class : template.arn]
    instance_types          = sort(distinct([for template in aws_launch_template.class : template.instance_type]))
    members_parameter_arn   = aws_ssm_parameter.members.arn
    settings_parameter_arn  = aws_ssm_parameter.settings.arn
    modal_repository_arn    = aws_ecr_repository.images["roles"].arn
    roles_repository_arn    = aws_ecr_repository.images["roles"].arn
    sandboxd_repository_arn = aws_ecr_repository.images["sandboxd"].arn
    cache_repository_arn    = aws_ecr_repository.images["cache"].arn
    sandbox_profile_arn     = aws_iam_instance_profile.sandbox.arn
    sandbox_role_arn        = aws_iam_role.sandbox.arn
    timer_group             = aws_scheduler_schedule_group.timer.name
    timer_role_arn          = aws_iam_role.timer.arn
  })
}

resource "aws_iam_instance_profile" "controller" {
  name = "${local.prefix}-controller"
  role = aws_iam_role.controller.name
}

# TOML dotted keys. `jsonencode` writes valid TOML strings and arrays.
locals {
  registry_address = split("/", aws_ecr_repository.images["roles"].repository_url)[0]
  modal_secret     = "${local.prefix}-registry"
  modal_settings = flatten([for _ in aws_iam_role.modal_pull : [
    "",
    "[providers.modal.modal]",
    "images = { registry = \"aws\", repository = ${jsonencode(aws_ecr_repository.images["roles"].name)}, secret = ${jsonencode(local.modal_secret)} }",
  ]])
  ec2_settings = concat(
    [
      "region = ${jsonencode(local.region)}",
      "images = { registry = \"aws\", roles = ${jsonencode(aws_ecr_repository.images["roles"].name)}, sandboxd = ${jsonencode(aws_ecr_repository.images["sandboxd"].name)} }",
      "timer = { group = ${jsonencode(aws_scheduler_schedule_group.timer.name)}, role_arn = ${jsonencode(aws_iam_role.timer.arn)} }",
    ],
    [for class, template in aws_launch_template.class : join("", [
      "classes.${class} = { template = ${jsonencode(template.id)}, version = ${template.latest_version}",
      ", vcpus = ${data.aws_ec2_instance_type.class[class].default_vcpus}",
      ", memory_mib = ${data.aws_ec2_instance_type.class[class].memory_size}",
      ", cpu_features = ${jsonencode(sort(var.classes[class].cpu_features))}",
      var.classes[class].cpu_model == null ? "" : ", cpu_model = ${jsonencode(var.classes[class].cpu_model)}",
      var.classes[class].usd_per_hour == null ? "" : ", usd_per_hour = ${jsonencode(var.classes[class].usd_per_hour)}",
      " }",
    ])],
  )
}

# Each job reads these as it starts, so a change applies from the next job.
resource "aws_ssm_parameter" "settings" {
  name = "/${local.prefix}/settings"
  type = "String"
  tier = "Advanced"
  value = join("\n", concat(
    ["envelope = \"2.0\""],
    var.draining ? ["draining = true"] : [],
    [
      "",
      "[deployment]",
      "name = ${jsonencode(var.name)}",
      "members = ${jsonencode(aws_ssm_parameter.members.arn)}",
    ],
    [for role in aws_iam_role.modal_pull : "modal_pull_role = ${jsonencode(role.arn)}"],
    [
      "",
      "[buildkit]",
      "host = \"unix:///run/buildkit/buildkitd.sock\"",
      "",
      "[registries.aws]",
      "address = ${jsonencode(local.registry_address)}",
      "credential_helper = \"ecr-login\"",
      "cache = ${jsonencode(aws_ecr_repository.images["cache"].name)}",
      "",
      "[providers.aws.ec2]",
    ],
    local.ec2_settings,
    local.modal_settings,
    [""],
  ))
}

# `<member> <key>` lines, which the controller copies into `sshd`'s keys every minute. With no
# keys it is a blank line, as SSM refuses an empty value.
resource "aws_ssm_parameter" "members" {
  name  = "/${local.prefix}/members"
  type  = "String"
  tier  = "Advanced"
  value = coalesce(join("", flatten([for member, keys in var.members : [for key in keys : "${member} ${key}\n"]])), "\n")
}

# Ubuntu 24.04, as current when the controller is made. install.sh adds BuildKit and the packages that jobs run.
data "aws_ssm_parameter" "ubuntu" {
  name = "/aws/service/canonical/ubuntu/server/24.04/stable/current/amd64/hvm/ebs-gp3/ami-id"
}

# `replace_triggered_by` takes only resources, so this carries the release.
resource "terraform_data" "pumpkin_release" {
  input = var.pumpkin_release
}

# Rationale for controller.yaml's bootcmd (kept here to stay under EC2's 16 KiB user-data limit):
# - cloud-init bootcmd runs before sysinit.target (and sshd), so the host key is generated once on
#   /srv/pumpkin before sshd starts.
# - Terraform's AWS provider gives volume attachment 5 minutes, matching the udevadm timeout.
# - `mkfs.ext4` only guards against existing filesystems on a terminal, so `blkid --probe` exit 2
#   (no signature; since util-linux 2.39 also unreadable or ambiguous) decides alone.
# - fstab omits `nofail` so a boot missing a volume stops before buildkitd or sshd start on root.
locals {
  controller_user_data_values = {
    install_script          = base64gzip(file("${path.module}/../controller/install.sh"))
    aws_cli_version         = local.controller_versions.aws_cli
    aws_cli_sha256          = local.controller_versions.aws_cli_sha256
    uv_version              = local.controller_versions.uv
    uv_sha256               = local.controller_versions.uv_sha256
    pumpkin_release         = var.pumpkin_release
    settings_arn            = aws_ssm_parameter.settings.arn
    build_parallelism       = var.controller_build_parallelism
    buildkit_reserved_space = var.controller_buildkit_reserved_space
    buildkit_max_used_space = var.controller_buildkit_max_used_space
    buildkit_min_free_space = var.controller_buildkit_min_free_space
  }
  controller_user_data = templatefile("${path.module}/controller.yaml", merge(
    local.controller_user_data_values,
    { volume_id = aws_ebs_volume.controller.id, engine_volume_id = aws_ebs_volume.engine.id }
  ))
  # Placeholder volume IDs of real length so a plan can measure it.
  controller_user_data_measured = templatefile("${path.module}/controller.yaml", merge(
    local.controller_user_data_values,
    { volume_id = "vol-00000000000000000", engine_volume_id = "vol-00000000000000000" }
  ))
}

resource "aws_instance" "controller" {
  ami                    = data.aws_ssm_parameter.ubuntu.insecure_value
  instance_type          = var.controller_instance_type
  subnet_id              = var.subnet_id
  vpc_security_group_ids = [aws_security_group.controller.id]
  iam_instance_profile   = aws_iam_instance_profile.controller.name
  # Its way out to SSM, ECR and Modal, and the address Modal's tunnels admit.
  associate_public_ip_address = true
  # A member's command starts it again after it stops itself.
  instance_initiated_shutdown_behavior = "stop"
  user_data                            = local.controller_user_data

  # The first boot's install reads the settings and the members' keys.
  depends_on = [aws_iam_role_policy.controller]

  # One hop, so no build's container reaches the role.
  metadata_options {
    http_endpoint               = "enabled"
    http_tokens                 = "required"
    http_put_response_hop_limit = 1
  }

  # The OS and packages only: state lives on the data volumes.
  root_block_device {
    volume_size = 30
    volume_type = "gp3"
    encrypted   = true
  }

  # `pumpkin` finds the controller by this tag.
  tags = { Name = "${local.prefix}-controller", "pumpkin:controller" = var.name }

  # User data runs only at first boot, so a new release replaces the controller.
  lifecycle {
    # A stopped instance reads as having no public address, which would otherwise replace it.
    ignore_changes       = [ami, user_data, associate_public_ip_address]
    replace_triggered_by = [terraform_data.pumpkin_release]
    # EC2 takes 16 KiB of user data before base64 (at most 21,844 base64 characters), and refuses
    # the launch only after the old instance is gone.
    precondition {
      condition     = length(base64encode(local.controller_user_data_measured)) <= 21844
      error_message = "The controller's user data passes EC2's 16 KiB: shorten deploy/aws/controller.yaml or deploy/controller/."
    }
  }
}

data "aws_subnet" "controller" {
  id = var.subnet_id
}

# Pumpkin's home and SSH host key. Its zone is fixed, so a subnet in another zone fails the
# attachment instead of replacing the volume.
resource "aws_ebs_volume" "controller" {
  availability_zone = data.aws_subnet.controller.availability_zone
  type              = "gp3"
  size              = var.controller_volume_gib
  iops              = var.controller_volume_iops
  throughput        = var.controller_volume_throughput
  encrypted         = true
  tags              = { Name = "${local.prefix}-controller" }

  lifecycle {
    ignore_changes = [availability_zone]
  }
}

# BuildKit cache and build staging.
resource "aws_ebs_volume" "engine" {
  availability_zone = data.aws_subnet.controller.availability_zone
  type              = "gp3"
  size              = var.controller_engine_volume_gib
  iops              = var.controller_engine_volume_iops
  throughput        = var.controller_engine_volume_throughput
  encrypted         = true
  tags              = { Name = "${local.prefix}-controller-engine" }

  lifecycle {
    ignore_changes = [availability_zone]
  }
}

# Stopping first lets shutdown unmount the volumes cleanly.
resource "aws_volume_attachment" "controller" {
  device_name                    = "/dev/sdf"
  volume_id                      = aws_ebs_volume.controller.id
  instance_id                    = aws_instance.controller.id
  stop_instance_before_detaching = true
}

resource "aws_volume_attachment" "engine" {
  device_name                    = "/dev/sdg"
  volume_id                      = aws_ebs_volume.engine.id
  instance_id                    = aws_instance.controller.id
  stop_instance_before_detaching = true
}

# Pinned beside what install.sh pins.
locals {
  controller_versions = {
    aws_cli        = "2.38.1"
    aws_cli_sha256 = "b11ed416d91f4251da363a17706938eeaf0e520745754c104c0c1890dd8363c7"
    uv             = "0.13.5"
    uv_sha256      = "f68d291c75783122dad58ab77def0e13f3233f358731db5d6d7e8715603b928f"
  }
}

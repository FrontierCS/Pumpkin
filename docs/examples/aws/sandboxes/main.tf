terraform {
  required_providers {
    aws = {
      source  = "hashicorp/aws"
      version = "~> 6.0"
    }
  }
}

variable "name" {
  description = "What each resource's name begins with."
  type        = string
}

variable "subnet_id" {
  description = "The subnet of the instances, whose route to the Internet they pull images by."
  type        = string
}

variable "driver" {
  description = "What runs Pumpkin's drivers: the role that they act as, which gets the rights that they need, and the security group of their machine. And the ECR repository that they push the sandboxes' images to."
  type = object({
    role_name         = string
    role_arn          = string
    security_group_id = string
    repository_arn    = string
  })
}

variable "program" {
  description = "The `program` of the provider's table: `https://<address> <SHA-256>` of `pumpkin-ec2`, or its absolute path on the drivers' machine."
  type        = string
}

variable "sandbox_image_id" {
  description = "The image that the instances boot, in place of AWS's for Cloud9. The guide beside this module says what it has to have (Keeping it current)."
  type        = string
  default     = null
}

variable "root_volume_gib" {
  description = "Each instance's volume, in GiB, for its images and what its sandbox writes."
  type        = number
  default     = 100
}

variable "classes" {
  description = "The classes of sandbox, by name. `cpu_features` are the flags in `/proc/cpuinfo` that tasks may ask for. Raise the volume's throughput, in MiB/s, and its IOPS for images of many GB, as the volume bounds their pull."
  type = map(object({
    instance_type          = string
    cpu_features           = optional(set(string), [])
    cpu_model              = optional(string)
    usd_per_hour           = optional(number)
    root_volume_throughput = optional(number, 125)
    root_volume_iops       = optional(number, 3000)
    # Enough to pull tens of GiB of images. An instance waits an hour for its containers.
    startup_seconds = optional(number, 1740)
  }))

  validation {
    condition     = alltrue([for name in keys(var.classes) : can(regex("^[a-z][a-z0-9_-]{0,63}$", name))])
    error_message = "A class's name is not 1 to 64 of a-z, 0-9, `_` and `-`, starting with a letter: give one such as `compute_60`."
  }

  validation {
    condition     = alltrue([for class in values(var.classes) : class.startup_seconds <= 3600])
    error_message = "A class's `startup_seconds` is over 3600, after which an instance without a container ends: give at most that."
  }

  validation {
    condition     = alltrue([for class in values(var.classes) : class.root_volume_throughput >= 125 && class.root_volume_iops >= 3000 && class.root_volume_throughput * 4 <= class.root_volume_iops])
    error_message = "A class's root volume needs at least 125 MiB/s and 3000 IOPS, and at most 0.25 MiB/s per IOPS: for 1000 MiB/s, give at least 4000 IOPS."
  }
}

# AWS's image for Cloud9 has Docker, and a kernel as new as sandboxes need.
data "aws_ssm_parameter" "ami" {
  count = var.sandbox_image_id == null ? 1 : 0
  name  = "/aws/service/cloud9/amis/amazonlinux-2023-x86_64"
}

data "aws_ami" "docker" {
  # An image that AWS has deprecated still launches.
  include_deprecated = true
  filter {
    name   = "image-id"
    values = [var.sandbox_image_id == null ? nonsensitive(data.aws_ssm_parameter.ami[0].value) : var.sandbox_image_id]
  }
}

# Should AWS stop making the image, only the last one's age would tell.
check "image_is_new" {
  assert {
    condition     = timecmp(timeadd(data.aws_ami.docker.creation_date, "1440h"), plantimestamp()) > 0
    error_message = "The sandboxes' image is of ${data.aws_ami.docker.creation_date}, and no later fix for Linux or Docker reaches them: give a newer one as `sandbox_image_id`."
  }
}

data "aws_ec2_instance_type" "class" {
  for_each      = var.classes
  instance_type = each.value.instance_type
}

data "aws_subnet" "this" {
  id = var.subnet_id
}

data "aws_caller_identity" "this" {}

data "aws_region" "this" {}

data "aws_default_tags" "this" {}

resource "aws_security_group" "sandbox" {
  name        = "${var.name}-sandbox"
  description = "Pumpkin sandboxes: in by ssh from the driver; out to HTTPS"
  vpc_id      = data.aws_subnet.this.vpc_id
}

resource "aws_vpc_security_group_ingress_rule" "ssh" {
  security_group_id            = aws_security_group.sandbox.id
  description                  = "The sessions"
  ip_protocol                  = "tcp"
  from_port                    = 22
  to_port                      = 22
  referenced_security_group_id = var.driver.security_group_id
}

resource "aws_vpc_security_group_egress_rule" "https" {
  security_group_id = aws_security_group.sandbox.id
  description       = "Image pulls from ECR"
  ip_protocol       = "tcp"
  from_port         = 443
  to_port           = 443
  cidr_ipv4         = "0.0.0.0/0"
}

resource "aws_launch_template" "class" {
  for_each = var.classes

  name          = "${var.name}-${each.key}"
  image_id      = data.aws_ami.docker.id
  instance_type = each.value.instance_type

  network_interfaces {
    device_index                = 0
    subnet_id                   = var.subnet_id
    security_groups             = [aws_security_group.sandbox.id]
    associate_public_ip_address = true
    delete_on_termination       = true
  }

  block_device_mappings {
    device_name = data.aws_ami.docker.root_device_name

    ebs {
      volume_size           = var.root_volume_gib
      volume_type           = "gp3"
      throughput            = each.value.root_volume_throughput
      iops                  = each.value.root_volume_iops
      encrypted             = true
      delete_on_termination = true
    }
  }

  metadata_options {
    http_tokens                 = "required"
    http_put_response_hop_limit = 1
  }

  lifecycle {
    precondition {
      condition     = contains(data.aws_ec2_instance_type.class[each.key].supported_architectures, "x86_64")
      error_message = "Class ${each.key}'s instance type, ${each.value.instance_type}, is not an x86-64 one, which Pumpkin needs: give one such as `c6a.2xlarge`."
    }
  }

  # Terraform gives its default tags to the template alone.
  dynamic "tag_specifications" {
    for_each = length(data.aws_default_tags.this.tags) > 0 ? ["instance", "volume", "network-interface"] : []
    content {
      resource_type = tag_specifications.value
      tags          = data.aws_default_tags.this.tags
    }
  }
}

resource "aws_scheduler_schedule_group" "timers" {
  name = var.name
}

resource "aws_iam_role" "timer" {
  name        = "${var.name}-timer"
  description = "Pumpkin's timers: end a sandbox's instance at its hard end"
  # Only for this group's schedules, against the confused deputy problem.
  assume_role_policy = jsonencode({
    Version = "2012-10-17"
    Statement = [{
      Effect    = "Allow"
      Principal = { Service = "scheduler.amazonaws.com" }
      Action    = "sts:AssumeRole"
      Condition = {
        StringEquals = {
          "aws:SourceAccount" = data.aws_caller_identity.this.account_id
          "aws:SourceArn"     = aws_scheduler_schedule_group.timers.arn
        }
      }
    }]
  })
}

resource "aws_iam_role_policy" "timer" {
  name = "end-sandboxes"
  role = aws_iam_role.timer.id
  policy = templatefile("${path.module}/policies/timer.json.tftpl", {
    ec2                 = local.ec2
    launch_template_ids = local.launch_template_ids
  })
}

resource "aws_iam_role" "pull" {
  name        = "${var.name}-pull"
  description = "Pumpkin's sandboxes: pull their images"
  assume_role_policy = jsonencode({
    Version   = "2012-10-17"
    Statement = [{ Effect = "Allow", Principal = { AWS = var.driver.role_arn }, Action = "sts:AssumeRole" }]
  })
}

resource "aws_iam_role_policy" "pull" {
  name   = "pull"
  role   = aws_iam_role.pull.id
  policy = templatefile("${path.module}/policies/pull.json.tftpl", { repository_arn = var.driver.repository_arn })
}

resource "aws_iam_policy" "driver" {
  name        = "${var.name}-driver"
  description = "What runs Pumpkin's sandboxes: launch, reach and end them, and push their images"
  # A launch may override its template's instance type, so the policy holds that too. `IfExists`, as
  # of all that a launch makes or uses, only the instance has a type.
  policy = templatefile("${path.module}/policies/driver.json.tftpl", {
    ec2                  = local.ec2
    instance_types       = distinct([for class in var.classes : class.instance_type])
    launch_template_arns = [for template in aws_launch_template.class : template.arn]
    launch_template_ids  = local.launch_template_ids
    pull_role_arn        = aws_iam_role.pull.arn
    repository_arn       = var.driver.repository_arn
    timer_role_arn       = aws_iam_role.timer.arn
    timers               = replace(aws_scheduler_schedule_group.timers.arn, ":schedule-group/", ":schedule/")
  })
}

resource "aws_iam_role_policy_attachment" "driver" {
  role       = var.driver.role_name
  policy_arn = aws_iam_policy.driver.arn
}

locals {
  ec2                 = "arn:aws:ec2:${data.aws_region.this.region}:${data.aws_caller_identity.this.account_id}"
  launch_template_ids = [for template in aws_launch_template.class : template.id]

  # What Linux and Docker keep, in MiB, by the shares that GKE keeps of a node:
  # https://docs.cloud.google.com/kubernetes-engine/docs/concepts/plan-node-sizes#memory_reservations
  memory_shares = [
    { above = 0, up_to = 4096, percent = 25 },
    { above = 4096, up_to = 8192, percent = 20 },
    { above = 8192, up_to = 16384, percent = 10 },
    { above = 16384, up_to = 131072, percent = 6 },
    { above = 131072, up_to = 1000000000, percent = 2 },
  ]
  memory_kept = { for name, type in data.aws_ec2_instance_type.class : name => sum([
    for share in local.memory_shares :
    floor(max(0, min(type.memory_size, share.up_to) - share.above) * share.percent / 100)
  ]) }
}

output "settings" {
  description = "The provider's tables of `pumpkin.toml`, beside a `[registries.aws]` with the address of the repository."
  value = templatefile("${path.module}/provider.toml.tftpl", {
    program    = var.program
    repository = split(":repository/", var.driver.repository_arn)[1]
    timers     = aws_scheduler_schedule_group.timers.arn
    timer_role = aws_iam_role.timer.arn
    pull_role  = aws_iam_role.pull.arn
    classes = { for name, class in var.classes : name => merge(class, {
      cpu_millis   = data.aws_ec2_instance_type.class[name].default_vcpus * 1000
      memory_bytes = (data.aws_ec2_instance_type.class[name].memory_size - local.memory_kept[name]) * 1048576
      template     = aws_launch_template.class[name].id
      version      = aws_launch_template.class[name].latest_version
    }) }
  })
}

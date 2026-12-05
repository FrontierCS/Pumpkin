# The EC2 envelope that the `ec2` provider's module doc describes.

resource "aws_iam_role" "sandbox" {
  name               = "${local.prefix}-sandbox"
  description        = "Pumpkin sandbox instances: pull their images"
  assume_role_policy = local.ec2_assume_role_policy
}

resource "aws_iam_role_policy" "sandbox" {
  name = "pull"
  role = aws_iam_role.sandbox.id
  policy = templatefile("${path.module}/policies/sandbox.json.tftpl", {
    roles_repository_arn    = aws_ecr_repository.images["roles"].arn
    sandboxd_repository_arn = aws_ecr_repository.images["sandboxd"].arn
  })
}

resource "aws_iam_instance_profile" "sandbox" {
  name = "${local.prefix}-sandbox"
  role = aws_iam_role.sandbox.name
}

data "aws_ec2_instance_type" "class" {
  for_each = var.classes

  instance_type = each.value.instance_type
}

resource "aws_launch_template" "class" {
  for_each = var.classes

  name          = "${local.prefix}-${each.key}"
  description   = "Pumpkin sandboxes of class ${each.key}"
  image_id      = local.ami
  instance_type = each.value.instance_type

  iam_instance_profile {
    arn = aws_iam_instance_profile.sandbox.arn
  }

  # Pulls reach ECR through the internet gateway.
  network_interfaces {
    device_index                = 0
    subnet_id                   = var.subnet_id
    security_groups             = [aws_security_group.sandbox.id]
    associate_public_ip_address = true
    delete_on_termination       = true
  }

  block_device_mappings {
    device_name = data.aws_ami.al2023.root_device_name

    ebs {
      volume_size           = var.root_volume_gib
      volume_type           = "gp3"
      throughput            = each.value.root_volume_throughput
      iops                  = each.value.root_volume_iops
      encrypted             = true
      delete_on_termination = true
    }
  }

  # `sandboxd` is x86-64 only, and the serial console that `pumpkin` reads needs Nitro.
  lifecycle {
    precondition {
      condition = alltrue([
        contains(data.aws_ec2_instance_type.class[each.key].supported_architectures, "x86_64"),
        data.aws_ec2_instance_type.class[each.key].hypervisor == "nitro" || data.aws_ec2_instance_type.class[each.key].bare_metal,
      ])
      error_message = "Class ${each.key}'s instance type, ${each.value.instance_type}, is not an x86-64 one built on the Nitro System: give one such as `c6a.2xlarge`."
    }
  }
}

# One-shot schedules here terminate each instance at its run's hard end, from outside the guest.
resource "aws_scheduler_schedule_group" "timer" {
  name = local.prefix
}

resource "aws_iam_role" "timer" {
  name        = "${local.prefix}-timer"
  description = "Pumpkin's timer: terminate a sandbox instance at its run's hard end"
  # Only for this group's schedules, against the confused deputy problem.
  assume_role_policy = jsonencode({
    Version = "2012-10-17"
    Statement = [{
      Effect    = "Allow"
      Principal = { Service = "scheduler.amazonaws.com" }
      Action    = "sts:AssumeRole"
      Condition = {
        StringEquals = {
          "aws:SourceAccount" = local.account
          "aws:SourceArn"     = aws_scheduler_schedule_group.timer.arn
        }
      }
    }]
  })
}

resource "aws_iam_role_policy" "timer" {
  name = "terminate"
  role = aws_iam_role.timer.id
  policy = templatefile("${path.module}/policies/timer.json.tftpl", {
    partition           = data.aws_partition.current.partition
    region              = local.region
    account             = local.account
    sandbox_profile_arn = aws_iam_instance_profile.sandbox.arn
  })
}

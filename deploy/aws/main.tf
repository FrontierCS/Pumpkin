# One team's Pumpkin on AWS, called from the team's root (README.md).
#
# `policies/*.json.tftpl` are generated from the code's calls on AWS: after changing a call, run
# `cargo xtask update snapshots --package pumpkin policy`. Trust policies are written here.

data "aws_partition" "current" {}

data "aws_caller_identity" "current" {}

# The root's provider sets the region.
data "aws_region" "current" {}

locals {
  prefix  = "pumpkin-${var.name}"
  account = data.aws_caller_identity.current.account_id
  region  = data.aws_region.current.region
  arn     = "arn:${data.aws_partition.current.partition}"
  ec2     = "${local.arn}:ec2:${local.region}:${local.account}"

  ec2_assume_role_policy = jsonencode({
    Version   = "2012-10-17"
    Statement = [{ Effect = "Allow", Principal = { Service = "ec2.amazonaws.com" }, Action = "sts:AssumeRole" }]
  })
}

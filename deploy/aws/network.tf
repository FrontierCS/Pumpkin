# Sandboxes dial the controller's gateway on a per-run ephemeral port and pull from ECR over
# HTTPS. DNS, time and metadata are link-local, which security groups don't filter.

# Linux's default ephemeral range, which `pumpkin-admin install` requires of the host. A test writes
# the file from `aws-host`'s `GATEWAY_PORTS`.
locals {
  gateway_ports = jsondecode(file("${path.module}/gateway_ports.json"))
}

resource "aws_security_group" "sandbox" {
  name        = "${local.prefix}-sandbox"
  description = "Pumpkin sandboxes: no inbound; out to HTTPS and the gateway on the controller"
  vpc_id      = var.vpc_id
}

resource "aws_vpc_security_group_egress_rule" "sandbox_https" {
  security_group_id = aws_security_group.sandbox.id
  description       = "Image pulls from ECR"
  ip_protocol       = "tcp"
  from_port         = 443
  to_port           = 443
  cidr_ipv4         = "0.0.0.0/0"
}

resource "aws_vpc_security_group_egress_rule" "sandbox_gateway" {
  security_group_id            = aws_security_group.sandbox.id
  description                  = "Sessions to the gateway on the controller"
  ip_protocol                  = "tcp"
  from_port                    = local.gateway_ports.from
  to_port                      = local.gateway_ports.to
  referenced_security_group_id = aws_security_group.controller.id
}

# Don't change the description: that replaces the group and every rule in it.
resource "aws_security_group" "controller" {
  name        = "${local.prefix}-controller"
  description = "Pumpkin controller: in from its sandboxes alone; out to HTTPS"
  vpc_id      = var.vpc_id
}

resource "aws_vpc_security_group_ingress_rule" "controller_gateway" {
  security_group_id            = aws_security_group.controller.id
  description                  = "Sessions from the sandboxes"
  ip_protocol                  = "tcp"
  from_port                    = local.gateway_ports.from
  to_port                      = local.gateway_ports.to
  referenced_security_group_id = aws_security_group.sandbox.id
}

data "aws_vpc" "this" {
  id = var.vpc_id
}

locals {
  vpc_blocks = [for block in data.aws_vpc.this.cidr_block_associations : block.cidr_block if block.state == "associated"]
}

# `sshd` admits only `members`' keys for `pumpkin`, and EC2 Instance Connect keys for `ubuntu`.
# EC2 refuses apostrophes in rule descriptions, and a plan doesn't catch them.
resource "aws_vpc_security_group_ingress_rule" "controller_ssh" {
  for_each          = toset(local.vpc_blocks)
  security_group_id = aws_security_group.controller.id
  description       = "ssh from the VPC"
  ip_protocol       = "tcp"
  from_port         = 22
  to_port           = 22
  cidr_ipv4         = each.value
}

# Blocks the VPC rule covers are skipped: EC2 refuses duplicate rules.
resource "aws_vpc_security_group_ingress_rule" "controller_ssh_from" {
  for_each          = setsubtract(toset(var.ssh_from), local.vpc_blocks)
  security_group_id = aws_security_group.controller.id
  description       = "ssh from the blocks that ssh_from names"
  ip_protocol       = "tcp"
  from_port         = 22
  to_port           = 22
  cidr_ipv4         = each.value
}

# Builds fetch sources from wherever their tasks name, on any port.
resource "aws_vpc_security_group_egress_rule" "controller_out" {
  security_group_id = aws_security_group.controller.id
  description       = "SSM, ECR, EC2, Modal, model upstreams, and the sources builds fetch"
  ip_protocol       = "-1"
  cidr_ipv4         = "0.0.0.0/0"
}

# A deployment whose state names the rule `controller_https` updates it in place, so the controller
# never loses its way out.
moved {
  from = aws_vpc_security_group_egress_rule.controller_https
  to   = aws_vpc_security_group_egress_rule.controller_out
}

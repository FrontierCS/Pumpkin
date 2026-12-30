# A team's root, which makes its controller.

terraform {
  required_version = ">= 1.15.9"
  required_providers {
    aws = { source = "hashicorp/aws", version = "6.72.0" }
  }
  backend "s3" { use_lockfile = true }
}

locals {
  name      = "research"
  subnet_id = "subnet-…"
}

provider "aws" {
  region = "us-west-1"
  # Keeps teams' envelopes in one account apart.
  default_tags {
    tags = { "pumpkin:envelope" = local.name }
  }
}

module "pumpkin" {
  # In a team's root: "git::https://github.com/FrontierCS/Pumpkin.git//docs/examples/aws/controller?ref=<tag>".
  source = "../controller"

  name             = local.name
  vpc_id           = "vpc-…"
  subnet_id        = local.subnet_id
  modal_workspaces = ["ac-alice", "ac-bob"] # alice's and bob's workspaces, who run roles on Modal
  ssh_from         = ["203.0.113.7/32"]     # bob's machine, in another VPC, by its Elastic IP
  # Each key is a machine's ed25519 public key, such as `~/.ssh/id_ed25519.pub`.
  members = {
    alice = [
      "ssh-ed25519 not+a+key/put+the+one+of+alices+laptop+here+++++++++++++++++++++++++ alice-laptop",
      "ssh-ed25519 not+a+key/put+the+one+of+alices+desk+here+++++++++++++++++++++++++++ alice-desk",
    ]
    bob = ["ssh-ed25519 not+a+key/put+the+one+of+bobs+machine+here++++++++++++++++++++++++++ bob"]
  }
  pumpkin_release = var.pumpkin_release

  # Without sandboxes on EC2, leave out this line and `sandboxes.tf`.
  settings = module.sandboxes.settings
}

# No default, so that `terraform plan` asks for it, while `terraform validate` needs none.
variable "pumpkin_release" {
  type        = string
  description = "The `pumpkinversion` line of the release whose tag the module's `source` names."
}

output "client_config" {
  value = module.pumpkin.client_config
}

# A team's root that calls the module (README.md).

terraform {
  required_version = ">= 1.15.9"
  required_providers {
    aws = { source = "hashicorp/aws", version = "6.72.0" }
  }
  backend "s3" { use_lockfile = true }
}

locals {
  name = "research"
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
  subnet_id        = "subnet-…"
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

  # Named by the team. `usd_per_hour` adds the class to the costs that `ls` shows.
  classes = {
    compute = {
      instance_type = "c6a.2xlarge"
      cpu_features  = ["abm", "avx", "avx2", "bmi1", "bmi2", "cx16", "f16c", "fma", "lahf_lm", "movbe", "popcnt", "sse4_1", "sse4_2", "ssse3", "xsave"]
    }
    memory = {
      instance_type = "r6a.2xlarge"
      cpu_features  = ["abm", "avx", "avx2", "bmi1", "bmi2", "cx16", "f16c", "fma", "lahf_lm", "movbe", "popcnt", "sse4_1", "sse4_2", "ssse3", "xsave"]
    }
  }
}

# No default, so that `terraform plan` asks for it, while `terraform validate` needs none.
variable "pumpkin_release" {
  type        = string
  description = "The `pumpkinversion` line of the release whose tag the module's `source` names."
}

output "client_config" {
  value = module.pumpkin.client_config
}

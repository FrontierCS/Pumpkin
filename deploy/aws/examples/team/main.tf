# A team's root, which calls the module. The module's README.md says how to use it. `cargo xtask
# ci` validates this root against the module beside it, as the GitHub runner module validates its
# examples
# (https://github.com/github-aws-runners/terraform-aws-github-runner/blob/f975153d6749b2ea2ddebc8d8cf5911196a1973a/.github/workflows/terraform.yml#L281-L318).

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
  # Every resource names its team, so that teams' envelopes in one account stay apart.
  default_tags {
    tags = { "pumpkin:envelope" = local.name }
  }
}

module "pumpkin" {
  # A team's own root gives the module's source at a release's tag, as Vault's examples do
  # (https://github.com/hashicorp/terraform-aws-vault/blob/96afcb4ad7166182ef33398d54db5eaa9d1f79c3/examples/vault-cluster-private/main.tf#L18-L19):
  # "git::https://github.com/FrontierCS/Pumpkin.git//deploy/aws?ref=<tag>".
  source = "../.."

  name             = local.name
  vpc_id           = "vpc-…"
  subnet_id        = "subnet-…"
  modal_workspaces = ["ac-alice", "ac-bob"] # alice's and bob's workspaces, who run roles on Modal
  ssh_from         = ["203.0.113.7/32"]     # bob's machine, in another VPC, by its Elastic IP
  members = {
    alice = ["ssh-ed25519 AAAA… alice-laptop", "ssh-ed25519 AAAA… alice-desk"]
    bob   = ["ssh-ed25519 AAAA… bob"]
  }
  pumpkin_release = var.pumpkin_release

  # The team's classes of sandbox, under names of its choosing: here 8 CPUs with 16 GiB, and 8 CPUs
  # with 64 GiB (both AMD EPYC 7R13). The CPU flags are as `/proc/cpuinfo` shows them on the
  # instance type. A class with `usd_per_hour` is counted in the costs that `ls` and a run's
  # summary show.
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

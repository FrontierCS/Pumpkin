# The root configures the provider, its region and the backend (README.md). The minimums are the
# versions `cargo xtask ci --full` validates with.
terraform {
  required_version = ">= 1.15.9"

  required_providers {
    aws = {
      source  = "hashicorp/aws"
      version = ">= 6.72"
    }
  }
}

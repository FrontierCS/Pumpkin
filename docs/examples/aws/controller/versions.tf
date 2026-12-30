# The root configures the provider, its region and the backend (README.md).
terraform {
  required_version = ">= 1.15.9"

  required_providers {
    aws = {
      source  = "hashicorp/aws"
      version = ">= 6.72"
    }
  }
}

terraform {
  required_version = ">= 1.10, < 2.0"
  required_providers {
    aws = {
      source  = "hashicorp/aws"
      version = "~> 6.25.0"
    }
  }

  backend "s3" {
    encrypt = true
  }
}

variable "deployment" {
  description = "Single deployment manifest passed through to the host module."
  type        = any
}

provider "aws" {
  region              = var.deployment.region
  allowed_account_ids = [var.deployment.account_id]
}

module "host" {
  source     = "./.."
  deployment = var.deployment
}

output "host" {
  value       = module.host.host
  description = "Runtime identifiers and the data origin to register."
}

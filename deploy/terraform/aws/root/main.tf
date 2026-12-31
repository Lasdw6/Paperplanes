terraform {
  required_version = "~> 1.14.3"
  required_providers {
    aws = {
      source  = "hashicorp/aws"
      version = "= 6.33.0"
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
  profile             = var.aws_profile
}

variable "aws_profile" {
  description = "Optional local AWS CLI profile. Supply separately from the deployment manifest."
  type        = string
  default     = null
}

module "host" {
  source      = "./.."
  deployment  = var.deployment
  aws_profile = var.aws_profile
}

output "host" {
  value       = module.host.host
  description = "Runtime identifiers and the data origin to register."
}

output "handoff" {
  value       = module.host.handoff
  description = "Versioned infrastructure handoff for the customer-side runner."
}

output "fleet_handoff" {
  value       = module.host.fleet_handoff
  description = "Versioned runtime inventory for the shared deployment."
}

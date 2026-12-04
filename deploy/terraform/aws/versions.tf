terraform {
  required_version = ">= 1.10, < 2.0"
  required_providers {
    external = {
      source  = "hashicorp/external"
      version = "~> 2.3.5"
    }
    aws = {
      source  = "hashicorp/aws"
      version = ">= 6.25, < 7.0"
    }
  }
}

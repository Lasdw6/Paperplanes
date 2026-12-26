mock_provider "aws" {
  mock_data "aws_vpc" {
    defaults = {
      cidr_block           = "10.84.0.0/16"
      enable_dns_support   = true
      enable_dns_hostnames = true
    }
  }

  mock_data "aws_subnet" {
    defaults = {
      vpc_id            = "vpc-0123456789abcdef0"
      availability_zone = "us-east-2a"
    }
  }
}

mock_provider "external" {
  mock_data "external" {
    defaults = {
      result = { name = "runtime.example.com", private = "true", associated = "true" }
    }
  }
}

variables {
  deployment = {
    name           = "existing-host"
    account_id     = "123456789012"
    region         = "us-east-2"
    ami_id         = "ami-0123456789abcdef0"
    ssh_public_key = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIGbNm9sYk6spqwGe5/J0KLGK1QmRSOKJ7TEBC6P6SfoC"
    endpoint       = { mode = "private", hostname = "runtime.example.com", private_zone_id = "ZPRIVATE1" }
    existing_network = {
      vpc_id         = "vpc-0123456789abcdef0"
      host_subnet_id = "subnet-0123456789abcdef0"
    }
    runtime = {
      tag              = "v1.0.0"
      commit           = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
      checksums_sha256 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    }
    pilot = {
      tag            = "v1.0.0"
      archive_sha256 = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
    }
  }
}

run "existing_private_network" {
  command = plan

  assert {
    condition     = length(aws_vpc.host) == 0 && length(aws_subnet.public) == 0 && length(aws_nat_gateway.host) == 0
    error_message = "Reusing a VPC must skip VPC, subnet, and NAT provisioning."
  }

  assert {
    condition     = one(aws_instance.host).subnet_id == "subnet-0123456789abcdef0" && one(aws_vpc_security_group_ingress_rule.host_private).cidr_ipv4 == "10.84.0.0/16"
    error_message = "Private mode must use the existing host subnet and VPC CIDR."
  }
  assert {
    condition     = length(aws_route53_zone.private) == 0 && one(aws_route53_record.private).zone_id == "ZPRIVATE1"
    error_message = "The host record must use the existing private zone associated with the host VPC."
  }
}

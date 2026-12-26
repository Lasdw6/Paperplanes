mock_provider "aws" {
  mock_resource "aws_acm_certificate" {
    defaults = {
      domain_validation_options = [
        { domain_name = "runtime.example.test", resource_record_name = "_apex.runtime.example.test", resource_record_type = "CNAME", resource_record_value = "apex.example.test" },
        { domain_name = "n02.runtime.example.test", resource_record_name = "_node.n02.runtime.example.test", resource_record_type = "CNAME", resource_record_value = "node.example.test" },
        { domain_name = "n03.runtime.example.test", resource_record_name = "_node.n03.runtime.example.test", resource_record_type = "CNAME", resource_record_value = "node.example.test" },
      ]
    }
  }
}

mock_provider "external" {
  mock_data "external" {
    defaults = {
      result = { name = "runtime.example.test", private = "false" }
    }
  }
}

variables {
  deployment = {
    contract_version          = 2
    name                      = "mixed-fleet"
    owner                     = "fixture"
    account_id                = "123456789012"
    region                    = "us-east-2"
    ami_id                    = "ami-0123456789abcdef0"
    ssh_public_key            = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIGbNm9sYk6spqwGe5/J0KLGK1QmRSOKJ7TEBC6P6SfoC"
    host_count                = 3
    instance_type             = "c8i.2xlarge"
    virtualization            = "nested"
    max_sandboxes             = 7
    sandbox_volume_gib        = 45
    sandbox_volume_iops       = 3000
    sandbox_volume_throughput = 125
    pin_agent_capacity        = true
    availability_zones        = ["us-east-2a", "us-east-2b"]
    profile_revision          = "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    build_digest              = "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
    additional_nodes = {
      n02 = {
        instance_type             = "c7i.metal-24xl"
        virtualization            = "metal"
        max_sandboxes             = 96
        sandbox_volume_gib        = 401
        sandbox_volume_iops       = 9600
        sandbox_volume_throughput = 800
      }
      n03 = {
        instance_type             = "c8i.2xlarge"
        virtualization            = "nested"
        max_sandboxes             = 7
        sandbox_volume_gib        = 45
        sandbox_volume_iops       = 3000
        sandbox_volume_throughput = 125
      }
    }
    endpoint = {
      mode                = "public"
      hostname            = "runtime.example.test"
      public_zone_id      = "ZPUBLIC1"
      managed_public_zone = true
      certificate_mode    = "acm-dns"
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
    state = {
      bucket       = "ppr-fixture-state"
      key          = "installations/mixed-fleet/terraform.tfstate"
      region       = "us-east-2"
      use_lockfile = true
    }
  }
}

run "shared_topology" {
  command = plan

  assert {
    condition     = length(aws_vpc.host) == 1 && length(aws_nat_gateway.host) == 1 && length(aws_lb.public) == 1 && length(aws_acm_certificate.public) == 1
    error_message = "The fleet uses one network, NAT gateway, load balancer and certificate."
  }

  assert {
    condition     = aws_instance.host.tags.PaperplanesNode == "n01" && aws_instance.node["n02"].instance_type == "c7i.metal-24xl" && aws_instance.node["n03"].instance_type == "c8i.2xlarge"
    error_message = "The primary and additional instances use their exact reviewed types."
  }

  assert {
    condition     = one(aws_instance.node["n02"].ebs_block_device).throughput == 800 && one(aws_instance.node["n03"].cpu_options).nested_virtualization == "enabled"
    error_message = "Storage performance and nested virtualization are provisioned per node."
  }

  assert {
    condition     = length(aws_lb_listener_rule.node) == 2 && aws_route53_record.node["n02"].name == "n02.runtime.example.test" && !one(aws_route53_record.node["n02"].alias).evaluate_target_health && !one(one(aws_route53_record.public).alias).evaluate_target_health
    error_message = "Host routing keeps DNS available when another node is unhealthy."
  }

  assert {
    condition     = output.handoff == null && output.fleet_handoff.nodes["n02"].data_origin == "https://n02.runtime.example.test" && output.fleet_handoff.nodes["n02"].max_sandboxes == 96
    error_message = "The fleet handoff identifies each node and cannot be mistaken for a v1 handoff."
  }
}

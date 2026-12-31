mock_provider "aws" {
  mock_resource "aws_launch_template" {
    defaults = { id = "lt-0123456789abcdef0", latest_version = 1 }
  }
  mock_resource "aws_lb" {
    defaults = { arn = "arn:aws:elasticloadbalancing:us-east-2:123456789012:loadbalancer/app/mixed-fleet-data/0000000000000001" }
  }
  mock_resource "aws_lb_listener" {
    defaults = { arn = "arn:aws:elasticloadbalancing:us-east-2:123456789012:listener/app/mixed-fleet-data/0000000000000001/0000000000000002" }
  }
  mock_resource "aws_lb_target_group" {
    defaults = { arn = "arn:aws:elasticloadbalancing:us-east-2:123456789012:targetgroup/mixed-fleet/0000000000000003" }
  }
  mock_resource "aws_acm_certificate_validation" {
    defaults = { certificate_arn = "arn:aws:acm:us-east-2:123456789012:certificate/00000000-0000-0000-0000-000000000001" }
  }
  mock_resource "aws_acm_certificate" {
    defaults = {
      arn = "arn:aws:acm:us-east-2:123456789012:certificate/00000000-0000-0000-0000-000000000001"
      domain_validation_options = [
        { domain_name = "runtime.example.test", resource_record_name = "_apex.runtime.example.test", resource_record_type = "CNAME", resource_record_value = "apex.example.test" },
        { domain_name = "n02.runtime.example.test", resource_record_name = "_node.n02.runtime.example.test", resource_record_type = "CNAME", resource_record_value = "node.example.test" },
        { domain_name = "n03.runtime.example.test", resource_record_name = "_node.n03.runtime.example.test", resource_record_type = "CNAME", resource_record_value = "node.example.test" },
      ]
    }
  }
}

override_resource {
  target = aws_instance.node["n01"]
  values = { id = "i-00000000000000001" }
}

override_resource {
  target = aws_instance.node["n02"]
  values = { id = "i-00000000000000002" }
}

override_resource {
  target = aws_instance.node["n03"]
  values = { id = "i-00000000000000003" }
}

mock_provider "external" {
  mock_data "external" {
    defaults = {
      result = { name = "runtime.example.test", private = "false" }
    }
  }
}

variables {
  deployment = merge({
    contract_version   = 2
    fleet_identity     = "dd7670e4-beb1-4d82-bd3f-00336a151111"
    name               = "mixed-fleet"
    owner              = "fixture"
    account_id         = "123456789012"
    region             = "us-east-2"
    ami_id             = "ami-0123456789abcdef0"
    ssh_public_key     = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIGbNm9sYk6spqwGe5/J0KLGK1QmRSOKJ7TEBC6P6SfoC"
    host_count         = 3
    instance_type      = "c8i.2xlarge"
    virtualization     = "nested"
    pin_agent_capacity = true
    availability_zones = ["us-east-2a", "us-east-2b"]
    profile_revision   = "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    build_digest       = "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
    additional_nodes = {
      n02 = merge(
        { instance_type = "c7i.metal-24xl", virtualization = "metal" },
        jsondecode(file("guided-capacity-v1.json"))["c7i.metal-24xl"]
      )
      n03 = merge(
        { instance_type = "c8i.2xlarge", virtualization = "nested" },
        jsondecode(file("guided-capacity-v1.json"))["c8i.2xlarge"]
      )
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
  }, jsondecode(file("guided-capacity-v1.json"))["c8i.2xlarge"])
}

run "shared_topology" {
  command = apply

  assert {
    condition     = length(aws_vpc.host) == 1 && length(aws_nat_gateway.host) == 1 && length(aws_lb.public) == 1 && length(aws_acm_certificate.public) == 1
    error_message = "The fleet uses one network, NAT gateway, load balancer and certificate."
  }

  assert {
    condition     = length(aws_instance.host) == 0 && aws_instance.node["n01"].tags.PaperplanesNode == "n01" && aws_instance.node["n02"].instance_type == "c7i.metal-24xl" && aws_instance.node["n03"].instance_type == "c8i.2xlarge"
    error_message = "The primary and additional instances use their exact reviewed types."
  }

  assert {
    condition     = one(aws_instance.node["n02"].ebs_block_device).throughput == var.deployment.additional_nodes["n02"].sandbox_volume_throughput && one(aws_instance.node["n03"].cpu_options).nested_virtualization == "enabled"
    error_message = "Storage performance and nested virtualization are provisioned per node."
  }
  assert {
    condition     = aws_instance.node["n02"].timeouts.create == "30m" && aws_instance.node["n03"].timeouts.create == null
    error_message = "Bare metal has the reviewed startup timeout."
  }

  assert {
    condition     = length(aws_lb_listener_rule.node) == 3 && aws_route53_record.node["n02"].name == "n02.runtime.example.test" && !one(aws_route53_record.node["n02"].alias).evaluate_target_health && !one(aws_route53_record.node["n01"].alias).evaluate_target_health
    error_message = "Host routing keeps DNS available when another node is unhealthy."
  }

  assert {
    condition     = output.handoff == null && output.fleet_handoff.nodes["n02"].data_origin == "https://n02.runtime.example.test" && output.fleet_handoff.nodes["n02"].max_sandboxes == var.deployment.additional_nodes["n02"].max_sandboxes && output.fleet_handoff.nodes["n02"].host_id == uuidv5("url", "paperplanes:dd7670e4-beb1-4d82-bd3f-00336a151111:n02")
    error_message = "The fleet handoff identifies each node and cannot be mistaken for a v1 handoff."
  }
}

run "remove_the_first_node" {
  command = plan

  variables {
    deployment = merge(var.deployment, { fleet_active_nodes = ["n02", "n03"] })
  }

  assert {
    condition     = toset(keys(aws_instance.node)) == toset(["n02", "n03"]) && toset(keys(aws_route53_record.node)) == toset(["n02", "n03"])
    error_message = "A reduction can remove the original node without renumbering the survivors."
  }

  assert {
    condition     = output.fleet_handoff.nodes["n02"].instance_id == run.shared_topology.fleet_handoff.nodes["n02"].instance_id && output.fleet_handoff.nodes["n03"].instance_id == run.shared_topology.fleet_handoff.nodes["n03"].instance_id
    error_message = "Reducing the fleet must preserve the surviving instances."
  }

  assert {
    condition     = output.fleet_handoff.vpc_id == run.shared_topology.fleet_handoff.vpc_id && output.host.data_origin == "https://n02.runtime.example.test"
    error_message = "The retained nodes keep their shared network and own data origins."
  }

  assert {
    condition     = toset(one(aws_acm_certificate.public).subject_alternative_names) == toset(["n02.runtime.example.test", "n03.runtime.example.test"])
    error_message = "The surviving nodes keep the original certificate."
  }
}

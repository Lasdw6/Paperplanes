locals {
  first_instance = local.fleet ? aws_instance.node[sort(keys(local.active_fleet))[0]] : aws_instance.host[0]
  first_origin   = local.fleet ? local.fleet_nodes[sort(keys(local.active_fleet))[0]].data_origin : local.data_origin
}

output "host" {
  description = "Instance identifiers and the data origin to register with the hosted console."
  value = {
    instance_id = local.first_instance.id
    private_ip  = local.first_instance.private_ip
    zone        = local.first_instance.availability_zone
    endpoint    = var.deployment.endpoint.mode
    data_origin = local.first_origin
  }
}

output "handoff" {
  description = "Version 1 infrastructure identifiers for a Pilot enrollment and readiness probe."
  value = var.deployment.contract_version != 1 ? null : {
    schema_version = 1
    account_id     = var.deployment.account_id
    installation   = local.name
    region         = var.deployment.region
    ownership_tags = local.tags
    network = {
      vpc_id               = local.vpc_id
      host_subnet_id       = local.host_subnet
      public_subnets       = sort(tolist(local.public_subnets))
      security_group       = aws_security_group.host.id
      nat_gateway_id       = one(aws_nat_gateway.host[*].id)
      managed_vpc          = local.create_vpc
      management_egress    = var.deployment.management_egress
      guest_egress         = var.deployment.guest_egress
      managed_guest_egress = var.deployment.managed_guest_egress
    }
    host = {
      instance_id    = aws_instance.host[0].id
      runtime_role   = aws_iam_role.host.arn
      private_ip     = aws_instance.host[0].private_ip
      zone           = aws_instance.host[0].availability_zone
      ami_id         = var.deployment.ami_id
      instance_type  = var.deployment.instance_type
      virtualization = var.deployment.virtualization
      purchase       = var.deployment.purchase
      runtime        = var.deployment.runtime
      pilot          = var.deployment.pilot
    }
    endpoint = {
      mode            = var.deployment.endpoint.mode
      data_origin     = local.data_origin
      hostname        = local.hostname
      zone_id         = local.public ? var.deployment.endpoint.public_zone_id : aws_route53_record.private[0].zone_id
      certificate_arn = local.certificate_arn
      certificate     = local.public ? "acm-validated" : "private-tls-required"
    }
    enrollment = {
      transport        = "session-manager"
      entrypoint       = "/usr/local/sbin/paperplanes-enroll"
      status           = "requires-pilot-reconciliation"
      profile_revision = var.deployment.profile_revision
      build_digest     = var.deployment.build_digest
    }
  }

  depends_on = [aws_lb_listener_rule.data, aws_lb_listener_rule.block_sandbox_egress, aws_route53_record.public, aws_route53_record.private]
}

output "fleet_handoff" {
  description = "Version 2 runtime inventory with an independent data origin for each node."
  value = var.deployment.contract_version != 2 ? null : {
    schema_version = 2
    installation   = local.name
    account_id     = var.deployment.account_id
    region         = var.deployment.region
    vpc_id         = local.vpc_id
    subnet_id      = local.host_subnet
    zone_id        = var.deployment.endpoint.public_zone_id
    nodes = {
      for key, instance in aws_instance.node : key => {
        instance_id   = instance.id
        host_id       = local.node_tags[key].PaperplanesHost
        hostname      = local.fleet_nodes[key].hostname
        instance_type = instance.instance_type
        private_ip    = instance.private_ip
        zone          = instance.availability_zone
        data_origin   = local.fleet_nodes[key].data_origin
        max_sandboxes = local.fleet_nodes[key].max_sandboxes
      }
    }
  }

  depends_on = [aws_lb_listener_rule.data, aws_lb_listener_rule.node, aws_route53_record.public, aws_route53_record.node]
}

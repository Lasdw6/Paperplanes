output "host" {
  description = "Instance identifiers and the data origin to register with the hosted console."
  value = {
    instance_id = aws_instance.host.id
    private_ip  = aws_instance.host.private_ip
    zone        = aws_instance.host.availability_zone
    endpoint    = var.deployment.endpoint.mode
    data_origin = local.data_origin
  }
}

output "handoff" {
  description = "Version 1 infrastructure identifiers for a Pilot enrollment and readiness probe."
  value = var.deployment.contract_version == null ? null : merge({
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
      instance_id    = aws_instance.host.id
      runtime_role   = aws_iam_role.host.arn
      private_ip     = aws_instance.host.private_ip
      zone           = aws_instance.host.availability_zone
      ami_id         = var.deployment.ami_id
      instance_type  = var.deployment.instance_type
      virtualization = var.deployment.virtualization
      purchase       = var.deployment.purchase
    }
    requested_releases = {
      runtime = var.deployment.runtime
      pilot   = var.deployment.pilot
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
    }, local.extra ? {
    extra_server = {
      hostname     = local.extra_hostname
      data_origin  = "https://${local.extra_hostname}"
      subnet_id    = local.host_subnet
      zone_id      = local.create_vpc ? aws_subnet.host[0].availability_zone_id : data.aws_subnet.existing_host[0].availability_zone_id
      interface_id = aws_network_interface.extra[0].id
      private_ip   = aws_network_interface.extra[0].private_ip
      ami_id       = var.deployment.ami_id
      profile_arn  = aws_iam_instance_profile.host.arn
      types = { for type, server in local.extra_servers : type => {
        max_sandboxes      = server.max_sandboxes
        sandbox_volume_gib = server.sandbox_volume_gib
        template_id        = aws_launch_template.extra[type].id
        template_version   = tostring(aws_launch_template.extra[type].latest_version)
        template_sha256 = sha256(jsonencode({
          ami = var.deployment.ami_id, type = type, server = server, user_data = local.cloud_init[type]
        }))
      } }
    }
  } : {})

  depends_on = [aws_lb_listener_rule.data, aws_lb_listener_rule.block_sandbox_egress, aws_route53_record.public, aws_route53_record.private, aws_lb_listener_rule.extra, aws_route53_record.extra_public, aws_route53_record.extra_private]
}

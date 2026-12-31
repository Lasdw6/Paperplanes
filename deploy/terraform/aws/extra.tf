# One extra server for peaks. Terraform prepares its address, network interface and
# one launch template for each server type. It never starts the server. The manager does.
locals {
  extra_servers  = var.deployment.extra_server == null ? {} : var.deployment.extra_server.types
  extra          = length(local.extra_servers) > 0
  extra_public   = local.extra && local.public
  extra_hostname = "extra.${local.hostname}"
  extra_tags     = merge(local.tags, { PaperplanesElasticSlot = local.name })
}

# AWS lets one server at a time use this interface, so there is never a second extra one.
resource "aws_network_interface" "extra" {
  count           = local.extra ? 1 : 0
  subnet_id       = local.host_subnet
  security_groups = [aws_security_group.host.id]
  tags            = local.extra_tags
}

resource "aws_launch_template" "extra" {
  for_each      = local.extra_servers
  name          = "${local.name}-extra-${replace(each.key, ".", "-")}"
  image_id      = var.deployment.ami_id
  instance_type = each.key
  key_name      = aws_key_pair.operator.key_name
  user_data     = local.cloud_init[each.key]
  ebs_optimized = true
  # The server ends itself by powering off. See host/extra.sh.
  instance_initiated_shutdown_behavior = "terminate"
  disable_api_termination              = false
  tags                                 = local.extra_tags

  cpu_options {
    nested_virtualization = "enabled"
  }

  iam_instance_profile {
    arn = aws_iam_instance_profile.host.arn
  }

  metadata_options {
    http_endpoint               = "enabled"
    http_tokens                 = "required"
    http_put_response_hop_limit = 1
    http_protocol_ipv6          = "disabled"
    # The launch passes the end of the server as tags.
    instance_metadata_tags = "enabled"
  }

  network_interfaces {
    device_index          = 0
    network_interface_id  = aws_network_interface.extra[0].id
    delete_on_termination = false
  }

  block_device_mappings {
    device_name = "/dev/sda1"
    ebs {
      encrypted             = true
      volume_type           = "gp3"
      volume_size           = 24
      delete_on_termination = true
    }
  }

  block_device_mappings {
    device_name = "/dev/sdf"
    ebs {
      encrypted             = true
      volume_type           = "gp3"
      volume_size           = each.value.sandbox_volume_gib
      iops                  = each.value.sandbox_volume_iops
      throughput            = each.value.sandbox_volume_throughput
      delete_on_termination = true
    }
  }

  dynamic "tag_specifications" {
    for_each = ["instance", "volume"]
    content {
      resource_type = tag_specifications.value
      tags          = local.extra_tags
    }
  }
}

resource "aws_route53_record" "extra_private" {
  count   = local.extra && !local.public ? 1 : 0
  zone_id = aws_route53_record.private[0].zone_id
  name    = local.extra_hostname
  type    = "A"
  ttl     = 60
  records = [aws_network_interface.extra[0].private_ip]
}

resource "aws_acm_certificate" "extra" {
  count             = local.extra_public ? 1 : 0
  domain_name       = local.extra_hostname
  validation_method = "DNS"
  tags              = local.tags
}

resource "aws_route53_record" "extra_validation" {
  count   = local.extra_public ? 1 : 0
  zone_id = var.deployment.endpoint.public_zone_id
  name    = one(aws_acm_certificate.extra[0].domain_validation_options).resource_record_name
  type    = one(aws_acm_certificate.extra[0].domain_validation_options).resource_record_type
  records = [one(aws_acm_certificate.extra[0].domain_validation_options).resource_record_value]
  ttl     = 300
}

resource "aws_acm_certificate_validation" "extra" {
  count                   = local.extra_public ? 1 : 0
  certificate_arn         = aws_acm_certificate.extra[0].arn
  validation_record_fqdns = [aws_route53_record.extra_validation[0].fqdn]
}

resource "aws_lb_listener_certificate" "extra" {
  count           = local.extra_public ? 1 : 0
  listener_arn    = aws_lb_listener.https[0].arn
  certificate_arn = aws_acm_certificate_validation.extra[0].certificate_arn
}

# The target is the address of the interface, which stays when no extra server runs.
resource "aws_lb_target_group" "extra" {
  count       = local.extra_public ? 1 : 0
  name        = "${local.name}-extra"
  vpc_id      = local.vpc_id
  target_type = "ip"
  port        = 8083
  protocol    = "HTTP"
  tags        = local.tags

  health_check {
    path              = "/healthz"
    interval          = 5
    timeout           = 2
    healthy_threshold = 2
  }
}

resource "aws_lb_target_group_attachment" "extra" {
  count            = local.extra_public ? 1 : 0
  target_group_arn = aws_lb_target_group.extra[0].arn
  target_id        = aws_network_interface.extra[0].private_ip
}

resource "aws_lb_listener_rule" "extra" {
  count        = local.extra_public ? 1 : 0
  listener_arn = aws_lb_listener.https[0].arn
  priority     = 11

  action {
    type             = "forward"
    target_group_arn = aws_lb_target_group.extra[0].arn
  }

  condition {
    host_header {
      values = [local.extra_hostname]
    }
  }

  condition {
    path_pattern {
      values = ["/data/v1/*"]
    }
  }
  tags = local.tags
}

resource "aws_route53_record" "extra_public" {
  count   = local.extra_public ? 1 : 0
  zone_id = var.deployment.endpoint.public_zone_id
  name    = local.extra_hostname
  type    = "A"

  alias {
    name                   = aws_lb.public[0].dns_name
    zone_id                = aws_lb.public[0].zone_id
    evaluate_target_health = false
  }
}

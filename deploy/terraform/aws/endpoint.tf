resource "aws_route53_zone" "private" {
  count = !local.public && var.deployment.endpoint.private_zone_id == null ? 1 : 0
  name  = local.hostname
  tags  = local.tags

  vpc {
    vpc_id     = local.vpc_id
    vpc_region = var.deployment.region
  }

  lifecycle {
    precondition {
      condition     = local.create_vpc ? true : data.aws_vpc.existing[0].enable_dns_support && data.aws_vpc.existing[0].enable_dns_hostnames
      error_message = "Private DNS requires DNS support and DNS hostnames on the existing VPC."
    }
  }
}

data "external" "existing_private" {
  count   = var.deployment.endpoint.private_zone_id == null ? 0 : 1
  program = ["python3", "${path.module}/route53_zone.py"]

  query = merge({
    zone_id = var.deployment.endpoint.private_zone_id
    region  = var.deployment.region
    vpc_id  = local.vpc_id
  }, var.aws_profile == null ? {} : { profile = var.aws_profile })
}

resource "aws_route53_record" "private" {
  count   = local.public ? 0 : 1
  zone_id = coalesce(var.deployment.endpoint.private_zone_id, one(aws_route53_zone.private[*].zone_id))
  name    = local.hostname
  type    = "A"
  ttl     = 60
  records = [aws_instance.host[0].private_ip]

  lifecycle {
    precondition {
      condition = var.deployment.endpoint.private_zone_id == null ? true : (
        data.external.existing_private[0].result.name == local.hostname &&
        data.external.existing_private[0].result.private == "true" &&
        data.external.existing_private[0].result.associated == "true"
      )
      error_message = "The supplied private zone must match the endpoint hostname and be associated with the host VPC."
    }
  }
}

resource "aws_security_group" "public" {
  count       = local.public ? 1 : 0
  name_prefix = "${local.name}-alb-"
  description = "Public TLS listener for the runtime data endpoint"
  vpc_id      = local.vpc_id
  tags        = local.tags
}

resource "aws_vpc_security_group_ingress_rule" "public_https" {
  count             = local.public ? 1 : 0
  security_group_id = aws_security_group.public[0].id
  ip_protocol       = "tcp"
  from_port         = 443
  to_port           = 443
  cidr_ipv4         = "0.0.0.0/0"
  tags              = local.tags
}

resource "aws_vpc_security_group_ingress_rule" "host_from_alb" {
  count                        = local.public ? 1 : 0
  security_group_id            = aws_security_group.host.id
  referenced_security_group_id = aws_security_group.public[0].id
  ip_protocol                  = "tcp"
  from_port                    = 8083
  to_port                      = 8083
  tags                         = local.tags
}

resource "aws_vpc_security_group_egress_rule" "public_to_host" {
  count                        = local.public ? 1 : 0
  security_group_id            = aws_security_group.public[0].id
  referenced_security_group_id = aws_security_group.host.id
  ip_protocol                  = "tcp"
  from_port                    = 8083
  to_port                      = 8083
  tags                         = local.tags
}

# After an abrupt restart the load balancer can reuse a connection the host no
# longer knows. That reply is a TCP reset outside any tracked flow, so it needs
# its own rule. Without it requests hang until the client gives up.
resource "aws_vpc_security_group_egress_rule" "host_to_alb" {
  count                        = local.public ? 1 : 0
  security_group_id            = aws_security_group.host.id
  referenced_security_group_id = aws_security_group.public[0].id
  ip_protocol                  = "tcp"
  from_port                    = 1024
  to_port                      = 65535
  tags                         = local.tags
}

locals {
  create_certificate = local.public && var.deployment.endpoint.public_certificate_arn == null
  certificate_arn    = local.create_certificate ? aws_acm_certificate.public[0].arn : var.deployment.endpoint.public_certificate_arn
  certificate_options = local.create_certificate ? {
    for record in aws_acm_certificate.public[0].domain_validation_options : record.domain_name => record
  } : {}
  validation_record = !local.public ? null : local.create_certificate ? {
    name  = local.certificate_options[local.hostname].resource_record_name
    type  = local.certificate_options[local.hostname].resource_record_type
    value = local.certificate_options[local.hostname].resource_record_value
  } : data.external.public_certificate[0].result
}

resource "aws_acm_certificate" "public" {
  count                     = local.create_certificate ? 1 : 0
  domain_name               = local.hostname
  subject_alternative_names = [for key in keys(var.deployment.additional_nodes) : local.fleet_nodes[key].hostname]
  validation_method         = "DNS"
  tags                      = local.tags
}

data "external" "public_certificate" {
  count   = local.public && !local.create_certificate ? 1 : 0
  program = ["python3", "${path.module}/public_certificate.py"]

  query = merge({
    certificate_arn = var.deployment.endpoint.public_certificate_arn
    hostname        = local.hostname
    region          = var.deployment.region
  }, var.aws_profile == null ? {} : { profile = var.aws_profile })
}

data "external" "managed_public_zone" {
  count   = var.deployment.endpoint.managed_public_zone ? 1 : 0
  program = ["python3", "${path.module}/route53_zone.py"]

  query = merge({
    zone_id = var.deployment.endpoint.public_zone_id
    region  = var.deployment.region
  }, var.aws_profile == null ? {} : { profile = var.aws_profile })
}

resource "aws_route53_record" "validation" {
  count   = local.public ? 1 : 0
  zone_id = var.deployment.endpoint.public_zone_id
  name    = local.validation_record.name
  type    = local.validation_record.type
  records = [local.validation_record.value]
  ttl     = 300

  lifecycle {
    precondition {
      condition = !var.deployment.endpoint.managed_public_zone ? true : (
        data.external.managed_public_zone[0].result.name == local.hostname &&
        data.external.managed_public_zone[0].result.private == "false"
      )
      error_message = "The controller-managed zone must be public and its apex must match the runtime hostname."
    }
  }
}

resource "aws_acm_certificate_validation" "public" {
  count           = local.public ? 1 : 0
  certificate_arn = local.certificate_arn
  validation_record_fqdns = concat(
    [aws_route53_record.validation[0].fqdn],
    [for record in aws_route53_record.node_validation : record.fqdn]
  )
}

resource "aws_lb" "public" {
  count                      = local.public ? 1 : 0
  name                       = "${local.name}-data"
  internal                   = false
  load_balancer_type         = "application"
  security_groups            = [aws_security_group.public[0].id]
  subnets                    = local.public_subnets
  drop_invalid_header_fields = true
  preserve_host_header       = true
  idle_timeout               = 360 # Commands can run for 300 s without sending data.
  tags                       = local.tags

  lifecycle {
    precondition {
      condition = local.create_vpc ? true : (
        alltrue([for subnet in data.aws_subnet.existing_public : subnet.vpc_id == local.vpc_id]) &&
        length(toset([for subnet in data.aws_subnet.existing_public : subnet.availability_zone])) == 2 &&
        contains([for subnet in data.aws_subnet.existing_public : subnet.availability_zone], data.aws_subnet.existing_host[0].availability_zone)
      )
      error_message = "Select two public subnets in different AZs in the same VPC, including one in the host AZ."
    }
  }
}

resource "aws_lb_target_group" "host" {
  count    = local.public && !local.fleet ? 1 : 0
  name     = "${local.name}-data"
  vpc_id   = local.vpc_id
  port     = 8083
  protocol = "HTTP"
  tags     = local.tags

  # The load balancer returns 503 after a host restart until a check passes.
  health_check {
    path              = "/healthz"
    interval          = 5
    timeout           = 2
    healthy_threshold = 2
  }
}

resource "aws_lb_target_group_attachment" "host" {
  count            = local.public && !local.fleet ? 1 : 0
  target_group_arn = aws_lb_target_group.host[0].arn
  target_id        = aws_instance.host[0].id
}

resource "aws_lb_listener" "https" {
  count             = local.public ? 1 : 0
  load_balancer_arn = aws_lb.public[0].arn
  port              = 443
  protocol          = "HTTPS"
  ssl_policy        = "ELBSecurityPolicy-TLS13-1-2-2021-06"
  certificate_arn   = aws_acm_certificate_validation.public[0].certificate_arn

  default_action {
    type = "fixed-response"

    fixed_response {
      content_type = "text/plain"
      status_code  = "404"
    }
  }
  tags = local.tags
}

# The public load balancer answers connections from this server's NAT IP
# with HTTP 403 instead of forwarding them to the runtime.
resource "aws_lb_listener_rule" "block_sandbox_egress" {
  count        = local.public && local.internet_transport ? 1 : 0
  listener_arn = aws_lb_listener.https[0].arn
  priority     = 5

  action {
    type = "fixed-response"
    fixed_response {
      content_type = "text/plain"
      status_code  = "403"
    }
  }

  condition {
    source_ip {
      values = ["${aws_eip.nat[0].public_ip}/32"]
    }
  }

  tags = local.tags
}

resource "aws_lb_listener_rule" "data" {
  count        = local.public && !local.fleet ? 1 : 0
  listener_arn = aws_lb_listener.https[0].arn
  priority     = 10

  action {
    type             = "forward"
    target_group_arn = aws_lb_target_group.host[0].arn
  }

  condition {
    host_header {
      values = [local.hostname]
    }
  }

  condition {
    path_pattern {
      values = ["/data/v1/*"]
    }
  }
  tags = local.tags
}

resource "aws_route53_record" "public" {
  count   = local.public && !local.fleet ? 1 : 0
  zone_id = var.deployment.endpoint.public_zone_id
  name    = local.hostname
  type    = "A"

  alias {
    name                   = aws_lb.public[0].dns_name
    zone_id                = aws_lb.public[0].zone_id
    evaluate_target_health = true
  }
}

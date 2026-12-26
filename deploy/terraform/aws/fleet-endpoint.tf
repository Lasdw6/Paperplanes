resource "aws_route53_record" "node_validation" {
  for_each = var.deployment.additional_nodes
  zone_id  = var.deployment.endpoint.public_zone_id
  name     = local.certificate_options[local.fleet_nodes[each.key].hostname].resource_record_name
  type     = local.certificate_options[local.fleet_nodes[each.key].hostname].resource_record_type
  records  = [local.certificate_options[local.fleet_nodes[each.key].hostname].resource_record_value]
  ttl      = 300
}

resource "aws_lb_target_group" "node" {
  for_each = var.deployment.additional_nodes
  name     = "${local.name}-${each.key}"
  vpc_id   = local.vpc_id
  port     = 8083
  protocol = "HTTP"
  tags     = local.tags

  health_check {
    path              = "/healthz"
    interval          = 5
    timeout           = 2
    healthy_threshold = 2
  }
}

resource "aws_lb_target_group_attachment" "node" {
  for_each         = var.deployment.additional_nodes
  target_group_arn = aws_lb_target_group.node[each.key].arn
  target_id        = aws_instance.node[each.key].id
}

resource "aws_lb_listener_rule" "node" {
  for_each     = var.deployment.additional_nodes
  listener_arn = aws_lb_listener.https[0].arn
  priority     = 10 + tonumber(trimprefix(each.key, "n"))

  action {
    type             = "forward"
    target_group_arn = aws_lb_target_group.node[each.key].arn
  }

  condition {
    host_header {
      values = [local.fleet_nodes[each.key].hostname]
    }
  }

  condition {
    path_pattern {
      values = ["/data/v1/*"]
    }
  }
  tags = local.tags
}

resource "aws_route53_record" "node" {
  for_each = var.deployment.additional_nodes
  zone_id  = var.deployment.endpoint.public_zone_id
  name     = local.fleet_nodes[each.key].hostname
  type     = "A"

  alias {
    name                   = aws_lb.public[0].dns_name
    zone_id                = aws_lb.public[0].zone_id
    evaluate_target_health = false
  }
}

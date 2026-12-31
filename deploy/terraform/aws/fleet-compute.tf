resource "aws_instance" "node" {
  for_each                    = local.active_fleet
  ami                         = var.deployment.ami_id
  instance_type               = each.value.instance_type
  availability_zone           = var.deployment.availability_zones[0]
  subnet_id                   = local.host_subnet
  vpc_security_group_ids      = [aws_security_group.host.id]
  key_name                    = aws_key_pair.operator.key_name
  iam_instance_profile        = aws_iam_instance_profile.host.name
  associate_public_ip_address = false
  disable_api_termination     = false
  ebs_optimized               = true
  user_data_replace_on_change = true

  dynamic "cpu_options" {
    for_each = each.value.virtualization == "nested" ? [true] : []
    content {
      nested_virtualization = "enabled"
    }
  }

  metadata_options {
    http_endpoint               = "enabled"
    http_tokens                 = "required"
    http_put_response_hop_limit = 1
    http_protocol_ipv6          = "disabled"
    instance_metadata_tags      = "disabled"
  }

  launch_template {
    id      = aws_launch_template.spot_request[0].id
    version = tostring(aws_launch_template.spot_request[0].latest_version)
  }

  root_block_device {
    encrypted             = true
    volume_type           = "gp3"
    volume_size           = 24
    delete_on_termination = true
  }

  ebs_block_device {
    device_name           = "/dev/sdf"
    encrypted             = true
    volume_type           = "gp3"
    volume_size           = each.value.sandbox_volume_gib
    iops                  = each.value.sandbox_volume_iops
    throughput            = each.value.sandbox_volume_throughput
    delete_on_termination = true
  }

  tags             = local.node_tags[each.key]
  volume_tags      = local.node_tags[each.key]
  user_data_base64 = local.node_cloud_init[each.key]

  timeouts {
    create = each.value.virtualization == "metal" ? "30m" : null
  }

  lifecycle {
    precondition {
      condition     = length(local.node_cloud_init[each.key]) <= 21844
      error_message = "The host bootstrap scripts are too large for EC2 user data."
    }
  }

  depends_on = [aws_iam_role_policy.session, aws_vpc_security_group_egress_rule.host_https]
}

locals {
  cloud_init = base64gzip("#cloud-config\n${yamlencode({
    write_files = [
      {
        path        = "/etc/paperplanes-bootstrap.json"
        permissions = "0600"
        content = jsonencode({
          endpoint_mode = var.deployment.endpoint.mode
          data_origin   = local.data_origin
          hostname      = local.hostname
          region        = var.deployment.region
          max_sandboxes = var.deployment.max_sandboxes
          sandbox_gib   = var.deployment.sandbox_volume_gib
          runtime       = var.deployment.runtime
          pilot         = var.deployment.pilot
        })
      },
      {
        path        = "/usr/local/sbin/paperplanes-enroll"
        permissions = "0750"
        encoding    = "b64"
        content     = filebase64("${path.module}/host/enroll.sh")
      },
      {
        path        = "/usr/local/sbin/paperplanes-bootstrap"
        permissions = "0750"
        encoding    = "b64"
        content     = filebase64("${path.module}/host/bootstrap.sh")
      }
    ],
    runcmd = [["/usr/local/sbin/paperplanes-bootstrap"]]
  })}")
}

resource "aws_key_pair" "operator" {
  key_name   = "${local.name}-operator"
  public_key = var.deployment.ssh_public_key
  tags       = local.tags
}

resource "aws_iam_role" "host" {
  name = "${local.name}-runtime"
  assume_role_policy = jsonencode({
    Version = "2012-10-17"
    Statement = [{
      Effect    = "Allow"
      Principal = { Service = "ec2.amazonaws.com" }
      Action    = "sts:AssumeRole"
    }]
  })
  tags = local.tags
}

resource "aws_iam_role_policy" "session" {
  name = "session-manager-agent"
  role = aws_iam_role.host.name
  policy = jsonencode({
    Version = "2012-10-17"
    Statement = [{
      Effect = "Allow"
      Action = [
        "ssm:UpdateInstanceInformation",
        "ssmmessages:CreateControlChannel",
        "ssmmessages:CreateDataChannel",
        "ssmmessages:OpenControlChannel",
        "ssmmessages:OpenDataChannel"
      ]
      Resource = "*"
    }]
  })
}

resource "aws_iam_instance_profile" "host" {
  name = "${local.name}-runtime"
  role = aws_iam_role.host.name
  tags = local.tags
}

resource "aws_instance" "host" {
  ami                         = var.deployment.ami_id
  instance_type               = var.deployment.instance_type
  subnet_id                   = local.host_subnet
  vpc_security_group_ids      = [aws_security_group.host.id]
  key_name                    = aws_key_pair.operator.key_name
  iam_instance_profile        = aws_iam_instance_profile.host.name
  associate_public_ip_address = false
  disable_api_termination     = false
  ebs_optimized               = true
  user_data_replace_on_change = true

  metadata_options {
    http_endpoint               = "enabled"
    http_tokens                 = "required"
    http_put_response_hop_limit = 1
    http_protocol_ipv6          = "disabled"
    instance_metadata_tags      = "disabled"
  }

  dynamic "instance_market_options" {
    for_each = var.deployment.purchase == "spot" ? [true] : []
    content {
      market_type = "spot"
      spot_options {
        instance_interruption_behavior = "terminate"
        spot_instance_type             = "one-time"
      }
    }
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
    volume_size           = var.deployment.sandbox_volume_gib
    delete_on_termination = true
  }

  tags        = merge(local.tags, { Name = local.name })
  volume_tags = local.tags

  user_data_base64 = local.cloud_init

  lifecycle {
    precondition {
      condition     = local.create_vpc ? true : data.aws_subnet.existing_host[0].vpc_id == local.vpc_id
      error_message = "The host subnet must be in the selected VPC."
    }
    precondition {
      condition     = length(local.cloud_init) <= 21844
      error_message = "The host bootstrap scripts are too large for EC2 user data."
    }
  }

  depends_on = [
    aws_iam_role_policy.session,
    aws_route_table_association.host,
    aws_route_table_association.public,
    aws_vpc_security_group_egress_rule.host_https
  ]
}

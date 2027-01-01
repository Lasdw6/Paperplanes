locals {
  servers = merge({
    main = {
      hostname   = local.hostname
      sandboxes  = var.deployment.max_sandboxes
      gib        = var.deployment.sandbox_volume_gib
      iops       = var.deployment.sandbox_volume_iops
      throughput = var.deployment.sandbox_volume_throughput
      spot       = var.deployment.purchase == "spot"
      extra      = false
    }
    }, { for type, server in local.extra_servers : type => {
      hostname   = local.extra_hostname
      sandboxes  = server.max_sandboxes
      gib        = server.sandbox_volume_gib
      iops       = server.sandbox_volume_iops
      throughput = server.sandbox_volume_throughput
      spot       = false
      extra      = true
  } })
  # Reads and writes share the limits of the volume, so writes get four fifths:
  # saving a sandbox's memory then leaves room for the others. gp3 volumes have
  # 125 MiB/s and 3,000 IOPS unless more is bought.
  node_disk_settings = { for key, server in local.servers : key => concat(
    var.deployment.sandbox_disk_limits ? [
      "PP_NODE_DISK_READ_MIB_PER_SEC=${coalesce(server.throughput, 125)}",
      "PP_NODE_DISK_WRITE_MIB_PER_SEC=${floor(coalesce(server.throughput, 125) * 4 / 5)}",
      "PP_NODE_DISK_WRITE_IOPS=${floor(coalesce(server.iops, 3000) * 4 / 5)}",
    ] : [],
    var.deployment.sleep_copy_memory ? ["PP_NODE_SLEEP_COPY_MEMORY=true"] : [],
    var.deployment.sleep_enabled ? ["PP_NODE_SLEEP_ENABLED=true"] : [],
  ) }
  # Only the first boot uses this. A change reaches new servers only, so keep a way
  # to make the same change on a running one.
  # The outer gzip compresses shell text directly and avoids nested base64.
  cloud_init = { for key, server in local.servers : key => base64gzip("#cloud-config\n${yamlencode({
    write_files = concat([
      {
        path        = "/etc/paperplanes-bootstrap.json"
        permissions = "0600"
        content = jsonencode({ for key, value in {
          endpoint_mode      = var.deployment.endpoint.mode
          data_origin        = "https://${server.hostname}"
          hostname           = server.hostname
          region             = var.deployment.region
          max_sandboxes      = server.sandboxes
          pin_agent_capacity = var.deployment.pin_agent_capacity
          sandbox_gib        = server.gib
          # Also with the managed switch: that one controls forwarding, and the profile must allow internet.
          guest_egress   = local.internet_transport ? "internet" : null
          runtime        = { for key, value in var.deployment.runtime : key => value if value != null }
          pilot          = var.deployment.pilot
          spot_log_group = server.spot ? one(aws_cloudwatch_log_group.spot[*].name) : null
        } : key => value if key != "guest_egress" || value != null })
      },
      {
        path        = "/usr/local/sbin/paperplanes-enroll"
        permissions = "0750"
        content     = file("${path.module}/host/enroll.sh")
      },
      {
        path        = "/usr/local/sbin/paperplanes-bootstrap"
        permissions = "0750"
        content     = file("${path.module}/host/bootstrap.sh")
      },
      {
        path        = "/usr/local/lib/paperplanes/durable_files.sh"
        permissions = "0644"
        content     = file("${path.module}/host/durable_files.sh")
      },
      {
        path        = "/usr/local/lib/paperplanes/ebs-device.sh"
        permissions = "0644"
        content     = file("${path.module}/host/ebs-device.sh")
      }
      ], var.deployment.managed_guest_egress ? [
      {
        path        = "/usr/local/sbin/paperplanes-sandbox-internet"
        permissions = "0750"
        content     = file("${path.module}/host/sandbox-internet.sh")
      },
      {
        path        = "/etc/systemd/system/paperplanes-node.service.d/30-managed-guest-access.conf"
        permissions = "0644"
        content     = file("${path.module}/host/30-managed-guest-access.conf")
      }
      ] : [], length(local.node_disk_settings[key]) > 0 ? [
      {
        path        = "/etc/systemd/system/paperplanes-node.service.d/30-disk-limits.conf"
        permissions = "0644"
        content     = join("\n", concat(["[Service]"], [for setting in local.node_disk_settings[key] : "Environment=${setting}"], [""]))
      }
      ] : [], server.spot ? [
      for target_path, name in {
        "/usr/local/lib/paperplanes/aws-cli.sh"        = "aws-cli.sh"
        "/usr/local/sbin/paperplanes-spot"             = "spot.sh"
        "/etc/systemd/system/paperplanes-spot.service" = "paperplanes-spot.service"
        "/etc/systemd/system/paperplanes-spot.timer"   = "paperplanes-spot.timer"
        } : {
        path        = target_path
        permissions = name == "spot.sh" ? "0750" : "0644"
        content     = file("${path.module}/host/${name}")
      }
      ] : [], server.extra ? [
      for target_path, name in {
        "/usr/local/sbin/paperplanes-extra"             = "extra.sh"
        "/etc/systemd/system/paperplanes-extra.service" = "paperplanes-extra.service"
        "/etc/systemd/system/paperplanes-extra.timer"   = "paperplanes-extra.timer"
        } : {
        path        = target_path
        permissions = name == "extra.sh" ? "0750" : "0644"
        content     = file("${path.module}/host/${name}")
      }
    ] : []),
    # An extra server knows its own end before it installs anything.
    runcmd = concat(
      server.extra ? [["/usr/local/sbin/paperplanes-extra", "prepare"]] : [],
      [["/usr/local/sbin/paperplanes-bootstrap"]],
    )
  })}") }
}

resource "aws_key_pair" "operator" {
  key_name   = "${local.name}-operator"
  public_key = var.deployment.ssh_public_key
  tags       = local.tags
}

resource "aws_iam_role" "host" {
  name                 = "${local.name}-runtime"
  permissions_boundary = var.deployment.runtime_permissions_boundary_arn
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

  depends_on = [aws_cloudwatch_log_stream.spot]

  role = aws_iam_role.host.name
  policy = jsonencode({
    Version = "2012-10-17"
    Statement = concat([{
      Effect   = "Allow"
      Action   = "ssm:UpdateInstanceInformation"
      Resource = local.instance_scope
      Condition = {
        StringEquals = {
          "ssm:resourceTag/PaperplanesDeployment" = local.name
        }
      }
      }, {
      Effect = "Allow"
      Action = [
        "ssmmessages:CreateControlChannel",
        "ssmmessages:CreateDataChannel",
        "ssmmessages:OpenControlChannel",
        "ssmmessages:OpenDataChannel"
      ]
      Resource = "*"
      }], var.deployment.purchase == "spot" ? [{
      Effect   = "Allow"
      Action   = "logs:PutLogEvents"
      Resource = "arn:${local.partition}:logs:${var.deployment.region}:${var.deployment.account_id}:log-group:${local.spot_log_group}:log-stream:interruptions"
    }] : [])
  })
}

resource "aws_iam_instance_profile" "host" {
  name = "${local.name}-runtime"
  role = aws_iam_role.host.name
  tags = local.tags
}

locals {
  boot_guest_egress = var.deployment.managed_guest_egress ? "managed" : var.deployment.guest_egress
  # Let Terraform read known user data during plan even if other host attributes change.
  host_boot_user_data = aws_instance.host.user_data_base64
}

resource "terraform_data" "boot_guest_egress" {
  input = local.boot_guest_egress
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

  dynamic "cpu_options" {
    for_each = var.deployment.virtualization == "nested" ? [true] : []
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

  dynamic "launch_template" {
    for_each = aws_launch_template.spot_request
    content {
      id      = launch_template.value.id
      version = tostring(launch_template.value.latest_version)
    }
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
    iops                  = var.deployment.sandbox_volume_iops
    throughput            = var.deployment.sandbox_volume_throughput
    delete_on_termination = true
  }

  tags        = merge(local.tags, { Name = local.name })
  volume_tags = local.tags

  timeouts {
    create = var.deployment.virtualization == "metal" ? "30m" : null
  }

  user_data_base64            = local.cloud_init["main"]
  user_data_replace_on_change = true

  lifecycle {
    # Only boot-time egress changes need a replacement.
    ignore_changes       = [user_data_base64, user_data_replace_on_change]
    replace_triggered_by = [terraform_data.boot_guest_egress]
    precondition {
      condition     = local.create_vpc ? true : data.aws_subnet.existing_host[0].vpc_id == local.vpc_id
      error_message = "The host subnet must be in the selected VPC."
    }
    precondition {
      condition     = alltrue([for user_data in values(local.cloud_init) : length(user_data) <= 21844])
      error_message = "The host bootstrap scripts are too large for EC2 user data."
    }
  }

  # Boot in the private subnet while NAT and its route are being created.
  # Bootstrap retries the signed package index until HTTPS egress is available.
  depends_on = [aws_iam_role_policy.session, aws_vpc_security_group_egress_rule.host_https]
}

# The first plan on older state creates the trigger without replacing the host.
# Check the retained user data so that plan cannot also change egress in place.
data "external" "host_boot_egress" {
  program = ["python3", "${path.module}/host_boot_egress.py"]
  query = {
    user_data = local.host_boot_user_data
    requested = local.boot_guest_egress
  }
}

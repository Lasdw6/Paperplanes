locals {
  partition      = startswith(var.deployment.region, "cn-") ? "aws-cn" : startswith(var.deployment.region, "us-gov-") ? "aws-us-gov" : "aws"
  spot_log_group = "/paperplanes/${local.name}/spot"
  instance_scope = "arn:${local.partition}:ec2:${var.deployment.region}:${var.deployment.account_id}:instance/*"
}

resource "aws_cloudwatch_log_group" "spot" {
  count             = var.deployment.purchase == "spot" ? 1 : 0
  name              = local.spot_log_group
  retention_in_days = 7
  tags              = local.tags
}

resource "aws_cloudwatch_log_stream" "spot" {
  count          = var.deployment.purchase == "spot" ? 1 : 0
  name           = "interruptions"
  log_group_name = aws_cloudwatch_log_group.spot[0].name
}

# Tag the primary ENI and Spot request at launch for independent inventory.
resource "aws_launch_template" "spot_request" {
  count = var.deployment.purchase == "spot" || var.deployment.contract_version != null ? 1 : 0
  name  = var.deployment.contract_version == null ? "${local.name}-spot" : "${local.name}-network"
  tags  = local.tags

  dynamic "tag_specifications" {
    for_each = concat(
      var.deployment.purchase == "spot" ? ["spot-instances-request"] : [],
      var.deployment.contract_version != null ? ["network-interface"] : []
    )
    content {
      resource_type = tag_specifications.value
      tags          = local.tags
    }
  }
}

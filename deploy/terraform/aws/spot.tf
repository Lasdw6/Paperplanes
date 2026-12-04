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

# aws_instance tags the instance and its disks directly. The Spot request
# also needs its own deployment tag so the runner can cancel it on teardown.
resource "aws_launch_template" "spot_request" {
  count = var.deployment.purchase == "spot" ? 1 : 0
  name  = "${local.name}-spot"
  tags  = local.tags

  tag_specifications {
    resource_type = "spot-instances-request"
    tags          = local.tags
  }
}

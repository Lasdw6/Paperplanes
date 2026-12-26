locals {
  name               = var.deployment.name
  create_vpc         = var.deployment.existing_network == null
  public             = var.deployment.endpoint.mode == "public"
  internet           = var.deployment.guest_egress == "internet"
  internet_transport = local.internet || var.deployment.managed_guest_egress
  hostname           = var.deployment.endpoint.hostname
  data_origin        = "https://${local.hostname}"
  tags = merge(
    { PaperplanesDeployment = local.name },
    var.deployment.contract_version == null ? {} : {
      Name        = local.name
      "ppr.owner" = var.deployment.owner
    },
    var.deployment.test_expires_at == null ? {} : { PaperplanesTestExpiresAt = var.deployment.test_expires_at }
  )
  vpc_id         = local.create_vpc ? aws_vpc.host[0].id : var.deployment.existing_network.vpc_id
  host_subnet    = local.create_vpc ? aws_subnet.host[0].id : var.deployment.existing_network.host_subnet_id
  public_subnets = local.create_vpc ? toset(aws_subnet.public[*].id) : var.deployment.existing_network.public_subnet_ids
}

resource "aws_vpc" "host" {
  count                = local.create_vpc ? 1 : 0
  cidr_block           = var.deployment.vpc_cidr
  enable_dns_support   = true
  enable_dns_hostnames = true
  tags                 = local.tags
}

resource "aws_internet_gateway" "host" {
  count  = local.create_vpc ? 1 : 0
  vpc_id = local.vpc_id
  tags   = local.tags
}

resource "aws_subnet" "public" {
  count                   = local.create_vpc ? length(var.deployment.availability_zones) : 0
  vpc_id                  = local.vpc_id
  availability_zone       = var.deployment.availability_zones[count.index]
  cidr_block              = cidrsubnet(var.deployment.vpc_cidr, 2, count.index + 1)
  map_public_ip_on_launch = false
  tags                    = local.tags
}

resource "aws_subnet" "host" {
  count                   = local.create_vpc ? 1 : 0
  vpc_id                  = local.vpc_id
  availability_zone       = var.deployment.availability_zones[0]
  cidr_block              = cidrsubnet(var.deployment.vpc_cidr, 2, 0)
  map_public_ip_on_launch = false
  tags                    = local.tags
}

resource "aws_eip" "nat" {
  count  = local.create_vpc ? 1 : 0
  domain = "vpc"
  tags   = local.tags
}

resource "aws_nat_gateway" "host" {
  count         = local.create_vpc ? 1 : 0
  allocation_id = aws_eip.nat[0].id
  subnet_id     = aws_subnet.public[0].id
  tags          = local.tags

  depends_on = [aws_internet_gateway.host]
}

resource "aws_route_table" "public" {
  count  = local.create_vpc ? 1 : 0
  vpc_id = local.vpc_id
  tags   = local.tags

  route {
    cidr_block = "0.0.0.0/0"
    gateway_id = aws_internet_gateway.host[0].id
  }
}

resource "aws_route_table" "host" {
  count  = local.create_vpc ? 1 : 0
  vpc_id = local.vpc_id
  tags   = local.tags

  route {
    cidr_block     = "0.0.0.0/0"
    nat_gateway_id = aws_nat_gateway.host[0].id
  }
}

resource "aws_route_table_association" "public" {
  count          = length(aws_subnet.public)
  subnet_id      = aws_subnet.public[count.index].id
  route_table_id = aws_route_table.public[0].id
}

resource "aws_route_table_association" "host" {
  count          = local.create_vpc ? 1 : 0
  subnet_id      = local.host_subnet
  route_table_id = aws_route_table.host[0].id
}

resource "aws_security_group" "host" {
  name_prefix = "${local.name}-host-"
  description = "Paperplanes data ingress and outbound TLS"
  vpc_id      = local.vpc_id
  tags        = local.tags
}

resource "aws_vpc_security_group_egress_rule" "host_https" {
  security_group_id = aws_security_group.host.id
  ip_protocol       = "tcp"
  from_port         = 443
  to_port           = 443
  cidr_ipv4         = "0.0.0.0/0"
  tags              = local.tags
}

# The runtime also filters destinations. These IPv4 rules apply to the host
# ENI, so its own processes share the additional AWS egress allowance.
resource "aws_vpc_security_group_egress_rule" "sandbox_internet" {
  for_each = local.internet_transport ? {
    tcp_low  = { protocol = "tcp", from = 1, to = 24 }
    tcp_high = { protocol = "tcp", from = 26, to = 65535 }
    udp_low  = { protocol = "udp", from = 1, to = 24 }
    udp_high = { protocol = "udp", from = 26, to = 65535 }
  } : {}

  security_group_id = aws_security_group.host.id
  ip_protocol       = each.value.protocol
  from_port         = each.value.from
  to_port           = each.value.to
  cidr_ipv4         = "0.0.0.0/0"
  tags              = local.tags
}

resource "aws_vpc_security_group_ingress_rule" "host_private" {
  count             = local.public ? 0 : 1
  security_group_id = aws_security_group.host.id
  ip_protocol       = "tcp"
  from_port         = 443
  to_port           = 443
  cidr_ipv4         = local.create_vpc ? var.deployment.vpc_cidr : data.aws_vpc.existing[0].cidr_block
  tags              = local.tags
}

data "aws_vpc" "existing" {
  count = local.create_vpc ? 0 : 1
  id    = local.vpc_id
}

data "aws_subnet" "existing_host" {
  count = local.create_vpc ? 0 : 1
  id    = local.host_subnet
}

data "aws_subnet" "existing_public" {
  for_each = local.create_vpc ? toset([]) : var.deployment.existing_network.public_subnet_ids
  id       = each.value
}

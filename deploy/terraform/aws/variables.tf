variable "aws_profile" {
  description = "Optional local AWS CLI profile for the customer DNS and certificate lookups."
  type        = string
  default     = null
}

variable "deployment" {
  description = "Non-secret deployment choices. Pin the runtime and Pilot to releases that support hosted v1."
  type = object({
    name                             = string
    account_id                       = string
    region                           = string
    ami_id                           = string
    ssh_public_key                   = string
    runtime_permissions_boundary_arn = optional(string)
    instance_type                    = optional(string, "c5n.metal")
    virtualization                   = optional(string, "metal")
    contract_version                 = optional(number)
    owner                            = optional(string)
    host_count                       = optional(number, 1)
    fleet_identity                   = optional(string)
    fleet_active_nodes               = optional(set(string))
    additional_nodes = optional(map(object({
      instance_type             = string
      virtualization            = string
      max_sandboxes             = number
      sandbox_volume_gib        = number
      sandbox_volume_iops       = number
      sandbox_volume_throughput = number
    })), {})
    management_egress         = optional(string, "outbound-https")
    guest_egress              = optional(string, "runtime-profile")
    managed_guest_egress      = optional(bool, false)
    profile_revision          = optional(string)
    build_digest              = optional(string)
    purchase                  = optional(string, "on-demand")
    sandbox_volume_gib        = optional(number, 128)
    sandbox_volume_iops       = optional(number)
    sandbox_volume_throughput = optional(number)
    pin_agent_capacity        = optional(bool, false)
    max_sandboxes             = optional(number, 16)
    availability_zones        = optional(list(string), [])
    vpc_cidr                  = optional(string, "10.74.0.0/16")
    test_expires_at           = optional(string)
    existing_network = optional(object({
      vpc_id            = string
      host_subnet_id    = string
      public_subnet_ids = optional(set(string), [])
    }))
    endpoint = object({
      mode                   = string
      hostname               = string
      public_zone_id         = optional(string)
      managed_public_zone    = optional(bool, false)
      private_zone_id        = optional(string)
      public_certificate_arn = optional(string)
      certificate_mode       = optional(string)
    })
    runtime = object({
      tag              = string
      commit           = string
      checksums_sha256 = string
      installer_commit = optional(string)
    })
    pilot = object({
      tag            = string
      archive_sha256 = string
    })
    state = optional(object({
      bucket         = string
      key            = string
      region         = string
      dynamodb_table = optional(string)
      kms_key_id     = optional(string)
      use_lockfile   = optional(bool)
    }))
  })

  validation {
    condition     = can(regex("^[a-z][a-z0-9-]{1,21}[a-z0-9]$", var.deployment.name)) && can(regex("^[0-9]{12}$", var.deployment.account_id))
    error_message = "Use a 3–23 character lowercase deployment name and the 12-digit AWS account ID."
  }

  validation {
    condition = contains(["on-demand", "spot"], var.deployment.purchase) && (
      var.deployment.virtualization == "metal" ?
      can(regex("^[a-z0-9]+\\.metal(-[0-9]+x?l)?$", var.deployment.instance_type)) &&
      !can(regex("^[a-z][0-9]+g", var.deployment.instance_type)) :
      var.deployment.virtualization == "nested" &&
      can(regex("^[cmr]8i(-flex)?\\.([0-9]*xlarge|large)$", var.deployment.instance_type))
    )
    error_message = "Choose on-demand or spot and an x86-64 metal or supported C8i, M8i or R8i nested virtualization type."
  }

  validation {
    condition = (
      var.deployment.host_count == 1 + length(var.deployment.additional_nodes) &&
      var.deployment.management_egress == "outbound-https" &&
      contains(["runtime-profile", "internet"], var.deployment.guest_egress) && (
        var.deployment.contract_version == null || (
          try(contains([1, 2], var.deployment.contract_version), false) &&
          can(regex("^[a-zA-Z0-9._-]{1,64}$", var.deployment.owner)) &&
          can(regex("^sha256:[0-9a-f]{64}$", var.deployment.profile_revision)) &&
          can(regex("^sha256:[0-9a-f]{64}$", var.deployment.build_digest)) &&
          try(var.deployment.state.key == "installations/${var.deployment.name}/terraform.tfstate" &&
          var.deployment.state.use_lockfile == true, false) &&
          var.deployment.endpoint.certificate_mode == (
            var.deployment.endpoint.mode == "private" ? "customer-tls" :
            var.deployment.endpoint.public_certificate_arn == null ? "acm-dns" : "acm-customer"
          )
        )
      )
    )
    error_message = "A hosted contract requires a state backend, owner, immutable profile/build digests, the exact host count, outbound HTTPS management and runtime profile guest egress."
  }

  validation {
    condition = var.deployment.contract_version == 2 ? (
      var.deployment.host_count >= 1 && var.deployment.host_count <= 99 &&
      can(regex("^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$", var.deployment.fleet_identity)) &&
      var.deployment.host_count <= try(pow(2, 30 - tonumber(split("/", var.deployment.vpc_cidr)[1])) - 5, 0) &&
      var.deployment.region == "us-east-2" && var.deployment.purchase == "on-demand" &&
      var.deployment.existing_network == null && var.deployment.pin_agent_capacity &&
      var.deployment.endpoint.managed_public_zone && length(var.deployment.endpoint.hostname) <= 60 &&
      sort(keys(var.deployment.additional_nodes)) == formatlist("n%02d", range(2, var.deployment.host_count + 1))
    ) : length(var.deployment.additional_nodes) == 0 && var.deployment.fleet_identity == null && var.deployment.fleet_active_nodes == null
    error_message = "A fleet requires contract v2, contiguous node keys starting at n02, pinned Ohio On-Demand capacity, and a managed public endpoint in a new VPC."
  }

  validation {
    condition = var.deployment.fleet_active_nodes == null ? true : (
      length(var.deployment.fleet_active_nodes) > 0 &&
      length(setsubtract(var.deployment.fleet_active_nodes, toset(concat(["n01"], keys(var.deployment.additional_nodes))))) == 0
    )
    error_message = "An active fleet may retain only nodes from its original ordered node set."
  }

  validation {
    condition = var.deployment.contract_version == 2 ? alltrue([
      for node in concat([{
        instance_type             = var.deployment.instance_type
        virtualization            = var.deployment.virtualization
        max_sandboxes             = var.deployment.max_sandboxes
        sandbox_volume_gib        = var.deployment.sandbox_volume_gib
        sandbox_volume_iops       = var.deployment.sandbox_volume_iops
        sandbox_volume_throughput = var.deployment.sandbox_volume_throughput
        }], values(var.deployment.additional_nodes)) : try(
        node.virtualization == (strcontains(node.instance_type, ".metal") ? "metal" : "nested") &&
        {
          max_sandboxes             = node.max_sandboxes
          sandbox_volume_gib        = node.sandbox_volume_gib
          sandbox_volume_iops       = node.sandbox_volume_iops
          sandbox_volume_throughput = node.sandbox_volume_throughput
      } == jsondecode(file("${path.module}/guided-capacity-v1.json"))[node.instance_type], false)
    ]) : true
    error_message = "Each fleet node must match the reviewed instance type, virtualization, capacity and gp3 settings."
  }

  validation {
    condition = (var.deployment.guest_egress != "internet" && !var.deployment.managed_guest_egress) || (
      var.deployment.existing_network == null &&
      can(regex("^(10[.][0-9.]+/(8|9|[12][0-9]|3[0-2])|172[.](1[6-9]|2[0-9]|3[01])[.][0-9.]+/(1[2-9]|2[0-9]|3[0-2])|192[.]168[.][0-9.]+/(1[6-9]|2[0-9]|3[0-2]))$", var.deployment.vpc_cidr))
    )
    error_message = "Sandbox internet requires a new VPC with a private RFC 1918 IPv4 range."
  }

  validation {
    condition = (
      can(regex("^ami-[0-9a-f]+$", var.deployment.ami_id)) &&
      can(regex("^ssh-ed25519 [A-Za-z0-9+/=]+( [^\\r\\n]*)?$", var.deployment.ssh_public_key)) &&
      var.deployment.max_sandboxes >= 1 && var.deployment.max_sandboxes <= 4096 &&
      floor(var.deployment.max_sandboxes) == var.deployment.max_sandboxes &&
      var.deployment.sandbox_volume_gib >= var.deployment.max_sandboxes * 4 + 16 &&
      var.deployment.sandbox_volume_gib <= 16384 &&
      floor(var.deployment.sandbox_volume_gib) == var.deployment.sandbox_volume_gib
    )
    error_message = "Supply an Ubuntu 24.04 amd64 AMI ID, an Ed25519 public key, a slot count within the 4096 runtime network slots, and an integer gp3 size of at least 4 GiB per slot plus 16 GiB."
  }

  validation {
    condition = (
      var.deployment.sandbox_volume_gib >= (var.deployment.pin_agent_capacity ? ceil(var.deployment.max_sandboxes * 8200 / 1024 + 32) : 0) &&
      (var.deployment.sandbox_volume_iops == null ? true : (
        var.deployment.sandbox_volume_iops >= 3000 &&
        var.deployment.sandbox_volume_iops <= min(80000, max(3000, var.deployment.sandbox_volume_gib * 500)) &&
        floor(var.deployment.sandbox_volume_iops) == var.deployment.sandbox_volume_iops
      )) &&
      (var.deployment.sandbox_volume_throughput == null ? true : (
        var.deployment.sandbox_volume_throughput >= 125 &&
        var.deployment.sandbox_volume_throughput <= min(2000, coalesce(var.deployment.sandbox_volume_iops, 3000) / 4) &&
        floor(var.deployment.sandbox_volume_throughput) == var.deployment.sandbox_volume_throughput
      ))
    )
    error_message = "Use gp3 IOPS and throughput within the volume's supported limits. Pinned agent capacity needs 8,200 MiB per sandbox plus 32 GiB for the host."
  }

  validation {
    condition = (
      contains(["private", "public"], var.deployment.endpoint.mode) &&
      length(var.deployment.endpoint.hostname) <= 253 &&
      can(regex("^([a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?\\.)+[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$", var.deployment.endpoint.hostname)) &&
      (var.deployment.endpoint.mode == "public" ?
        length(var.deployment.endpoint.hostname) <= 64 && can(regex("^Z[A-Z0-9]+$", var.deployment.endpoint.public_zone_id)) && var.deployment.endpoint.private_zone_id == null :
        var.deployment.endpoint.public_zone_id == null && (var.deployment.endpoint.private_zone_id == null || (
          var.deployment.existing_network != null && can(regex("^Z[A-Z0-9]+$", var.deployment.endpoint.private_zone_id))
        ))
      )
    )
    error_message = "Use a lowercase DNS hostname. Public mode requires a Route 53 zone ID and a hostname of at most 64 octets for ACM. Private mode can reuse a private zone ID with an existing VPC."
  }

  validation {
    condition = !var.deployment.endpoint.managed_public_zone || (
      var.deployment.endpoint.mode == "public" && var.deployment.endpoint.certificate_mode == "acm-dns" &&
      var.deployment.endpoint.public_certificate_arn == null
    )
    error_message = "A controller-managed hosted zone requires a public endpoint with an ACM DNS certificate."
  }

  validation {
    condition = var.deployment.test_expires_at == null ? true : (
      can(regex("^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z$", var.deployment.test_expires_at)) &&
      can(formatdate("YYYY-MM-DD", var.deployment.test_expires_at))
    )
    error_message = "test_expires_at must be a UTC timestamp in YYYY-MM-DDTHH:MM:SSZ form."
  }

  validation {
    condition = var.deployment.existing_network == null ? (
      length(toset(var.deployment.availability_zones)) == (var.deployment.endpoint.mode == "public" ? 2 : 1) &&
      length(var.deployment.availability_zones) == length(toset(var.deployment.availability_zones)) &&
      alltrue([for az in var.deployment.availability_zones : startswith(az, var.deployment.region) && length(az) == length(var.deployment.region) + 1]) &&
      can(cidrnetmask(var.deployment.vpc_cidr)) && can(cidrsubnet(var.deployment.vpc_cidr, 2, 2)) &&
      try(tonumber(split("/", var.deployment.vpc_cidr)[1]) >= 16 && tonumber(split("/", var.deployment.vpc_cidr)[1]) <= 25, false)
      ) : (
      length(var.deployment.availability_zones) == 0 &&
      can(regex("^vpc-[0-9a-f]+$", var.deployment.existing_network.vpc_id)) &&
      can(regex("^subnet-[0-9a-f]+$", var.deployment.existing_network.host_subnet_id)) &&
      alltrue([for subnet in var.deployment.existing_network.public_subnet_ids : can(regex("^subnet-[0-9a-f]+$", subnet)) && subnet != var.deployment.existing_network.host_subnet_id]) &&
      length(var.deployment.existing_network.public_subnet_ids) == (var.deployment.endpoint.mode == "public" ? 2 : 0)
    )
    error_message = "For a new IPv4 VPC, select one AZ for private or two distinct AZs for public. For an existing VPC, supply a private host subnet and two public subnets for public mode."
  }

  validation {
    condition = var.deployment.endpoint.mode == "public" && var.deployment.endpoint.public_certificate_arn != null ? (
      can(regex("^arn:aws(-cn|-us-gov)?:acm:[a-z0-9-]+:[0-9]{12}:certificate/[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$", var.deployment.endpoint.public_certificate_arn)) &&
      try(split(":", var.deployment.endpoint.public_certificate_arn)[3] == var.deployment.region &&
      split(":", var.deployment.endpoint.public_certificate_arn)[4] == var.deployment.account_id, false)
      ) : (
      var.deployment.endpoint.public_certificate_arn == null &&
      (var.deployment.endpoint.mode == "private" || try(contains([1, 2], var.deployment.contract_version), false))
    )
    error_message = "A supplied ACM certificate must be in the public deployment's account and region. Hosted contracts can request an ACM certificate for public mode."
  }

  validation {
    condition = (
      can(regex("^v[0-9]+\\.[0-9]+\\.[0-9]+(-[0-9A-Za-z.-]+)?$", var.deployment.runtime.tag)) &&
      can(regex("^v[0-9]+\\.[0-9]+\\.[0-9]+(-[0-9A-Za-z.-]+)?$", var.deployment.pilot.tag)) &&
      can(regex("^[0-9a-f]{40}$", var.deployment.runtime.commit)) &&
      (var.deployment.runtime.installer_commit == null || can(regex("^[0-9a-f]{40}$", var.deployment.runtime.installer_commit))) &&
      can(regex("^[0-9a-f]{64}$", var.deployment.runtime.checksums_sha256)) &&
      can(regex("^[0-9a-f]{64}$", var.deployment.pilot.archive_sha256))
    )
    error_message = "Supply exact release tags, a runtime commit, and independently verified SHA-256 digests."
  }
}

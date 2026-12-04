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
    purchase                         = optional(string, "on-demand")
    sandbox_volume_gib               = optional(number, 128)
    max_sandboxes                    = optional(number, 16)
    availability_zones               = optional(list(string), [])
    vpc_cidr                         = optional(string, "10.74.0.0/16")
    test_expires_at                  = optional(string)
    existing_network = optional(object({
      vpc_id            = string
      host_subnet_id    = string
      public_subnet_ids = optional(set(string), [])
    }))
    endpoint = object({
      mode                   = string
      hostname               = string
      public_zone_id         = optional(string)
      private_zone_id        = optional(string)
      public_certificate_arn = optional(string)
    })
    runtime = object({
      tag              = string
      commit           = string
      checksums_sha256 = string
    })
    pilot = object({
      tag            = string
      archive_sha256 = string
    })
    state = optional(object({
      bucket         = string
      key            = string
      region         = string
      dynamodb_table = string
    }))
  })

  validation {
    condition     = can(regex("^[a-z][a-z0-9-]{1,21}[a-z0-9]$", var.deployment.name)) && can(regex("^[0-9]{12}$", var.deployment.account_id))
    error_message = "Use a 3–23 character lowercase deployment name and the 12-digit AWS account ID."
  }

  validation {
    condition = contains(["on-demand", "spot"], var.deployment.purchase) && can(regex(
      "^[a-z0-9]+\\.metal(-[0-9]+x?l)?$", var.deployment.instance_type
    )) && !can(regex("^[a-z][0-9]+g", var.deployment.instance_type))
    error_message = "Choose on-demand or spot and an x86-64 EC2 bare-metal instance type. Verify KVM support in the selected region."
  }

  validation {
    condition = (
      can(regex("^ami-[0-9a-f]+$", var.deployment.ami_id)) &&
      can(regex("^ssh-ed25519 [A-Za-z0-9+/=]+( [^\\r\\n]*)?$", var.deployment.ssh_public_key)) &&
      var.deployment.max_sandboxes >= 1 && var.deployment.max_sandboxes <= 16 &&
      floor(var.deployment.max_sandboxes) == var.deployment.max_sandboxes &&
      var.deployment.sandbox_volume_gib >= var.deployment.max_sandboxes * 4 + 16 &&
      var.deployment.sandbox_volume_gib <= 16384 &&
      floor(var.deployment.sandbox_volume_gib) == var.deployment.sandbox_volume_gib
    )
    error_message = "Supply an Ubuntu 24.04 amd64 AMI ID, an Ed25519 public key, 1–16 agent slots, and an integer gp3 size of at least 4 GiB per slot plus 16 GiB."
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
    condition = var.deployment.endpoint.mode == "public" ? (
      can(regex("^arn:aws(-cn|-us-gov)?:acm:[a-z0-9-]+:[0-9]{12}:certificate/[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$", var.deployment.endpoint.public_certificate_arn)) &&
      try(split(":", var.deployment.endpoint.public_certificate_arn)[3] == var.deployment.region &&
      split(":", var.deployment.endpoint.public_certificate_arn)[4] == var.deployment.account_id, false)
    ) : var.deployment.endpoint.public_certificate_arn == null
    error_message = "Public mode requires a customer-provisioned ACM certificate ARN in the deployment account and region. Private mode does not use an ACM certificate."
  }

  validation {
    condition = (
      can(regex("^v[0-9]+\\.[0-9]+\\.[0-9]+(-[0-9A-Za-z.-]+)?$", var.deployment.runtime.tag)) &&
      can(regex("^v[0-9]+\\.[0-9]+\\.[0-9]+(-[0-9A-Za-z.-]+)?$", var.deployment.pilot.tag)) &&
      can(regex("^[0-9a-f]{40}$", var.deployment.runtime.commit)) &&
      can(regex("^[0-9a-f]{64}$", var.deployment.runtime.checksums_sha256)) &&
      can(regex("^[0-9a-f]{64}$", var.deployment.pilot.archive_sha256))
    )
    error_message = "Supply exact release tags, a runtime commit, and independently verified SHA-256 digests."
  }
}

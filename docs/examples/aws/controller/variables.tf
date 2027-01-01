variable "name" {
  description = "The team's name, which prefixes every resource's name, such as `pumpkin-<name>-controller`."
  type        = string

  validation {
    condition     = can(regex("^[a-z]([a-z0-9-]{0,14}[a-z0-9])?$", var.name))
    error_message = "The name is not 1 to 16 of a-z, 0-9 and `-`, starting with a letter and ending with no `-`: give one such as `alice`."
  }
}

variable "vpc_id" {
  description = "The existing VPC of the controller. Its IPv4 blocks may reach the controller's `sshd`."
  type        = string
}

variable "subnet_id" {
  description = "A public subnet of that VPC, by whose route to the Internet the controller goes out."
  type        = string
}

variable "modal_workspaces" {
  description = "The Modal workspace IDs (`ac-…`) allowed to pull the roles' images, for members who bring the provider of `docs/examples/modal`."
  type        = set(string)
  default     = []

  validation {
    condition     = alltrue([for workspace in var.modal_workspaces : can(regex("^ac-[A-Za-z0-9]+$", workspace))])
    error_message = "A Modal workspace ID is not one: give one such as `ac-zrUhjAwtDAP4iR3aWkCHl2`."
  }
}

variable "settings" {
  description = "More of the controller's settings, in TOML: the tables of its providers, and of their registries. They may not repeat the table that the module writes, `[registries.aws]`."
  type        = string
  default     = ""
}

variable "controller_instance_type" {
  description = "The controller's instance type, which builds the tasks' images and runs the drivers."
  type        = string
  default     = "m7i.4xlarge"
}

variable "controller_volume_gib" {
  description = "The controller's records volume, in GiB: run records, trees, jobs, and the SSH host key."
  type        = number
  default     = 1000
}

variable "controller_volume_iops" {
  description = "The records volume's provisioned IOPS."
  type        = number
  default     = 3000
}

variable "controller_volume_throughput" {
  description = "The records volume's provisioned throughput, in MiB/s."
  type        = number
  default     = 125
}

variable "controller_engine_volume_gib" {
  description = "The controller's engine volume, in GiB: BuildKit's cache and build staging."
  type        = number
  default     = 1000
}

variable "controller_engine_volume_iops" {
  description = "The engine volume's provisioned IOPS."
  type        = number
  default     = 6000
}

variable "controller_engine_volume_throughput" {
  description = "The engine volume's provisioned throughput, in MiB/s."
  type        = number
  default     = 500
}

variable "controller_build_parallelism" {
  description = "Maximum parallel BuildKit build steps on the controller. Set to `null` to use BuildKit's default."
  type        = number
  default     = 8
  nullable    = true

  validation {
    condition     = var.controller_build_parallelism == null || (var.controller_build_parallelism >= 1 && floor(var.controller_build_parallelism) == var.controller_build_parallelism)
    error_message = "controller_build_parallelism must be null or a whole number >= 1."
  }
}

variable "controller_buildkit_reserved_space" {
  description = "BuildKit GC `reservedSpace` on the engine volume (bytes or percentage, such as `20%`)."
  type        = string
  default     = "20%"

  validation {
    condition     = can(regex("^((100|[1-9]?[0-9])%|[0-9]+([.][0-9]+)?([kKmMgGtTpP][iI]?[bB]?|[bB])?)$", var.controller_buildkit_reserved_space))
    error_message = "controller_buildkit_reserved_space must be a percentage (0%-100%) or size such as `512MB`, `20GB`, or `1024000000`."
  }
}

variable "controller_buildkit_max_used_space" {
  description = "BuildKit GC `maxUsedSpace` on the engine volume (bytes or percentage, such as `80%`)."
  type        = string
  default     = "80%"

  validation {
    condition     = can(regex("^((100|[1-9]?[0-9])%|[0-9]+([.][0-9]+)?([kKmMgGtTpP][iI]?[bB]?|[bB])?)$", var.controller_buildkit_max_used_space))
    error_message = "controller_buildkit_max_used_space must be a percentage (0%-100%) or size such as `512MB`, `20GB`, or `1024000000`."
  }
}

variable "controller_buildkit_min_free_space" {
  description = "BuildKit GC `minFreeSpace` on the engine volume (bytes or percentage, such as `15%`)."
  type        = string
  default     = "15%"

  validation {
    condition     = can(regex("^((100|[1-9]?[0-9])%|[0-9]+([.][0-9]+)?([kKmMgGtTpP][iI]?[bB]?|[bB])?)$", var.controller_buildkit_min_free_space))
    error_message = "controller_buildkit_min_free_space must be a percentage (0%-100%) or size such as `512MB`, `20GB`, or `1024000000`."
  }
}

variable "image_retention_days" {
  description = "Days after last pull (or push, if never pulled) before ECR expires images in `roles` and `cache`. Set to `null` to keep images indefinitely."
  type        = number
  default     = 3
  nullable    = true

  validation {
    condition     = var.image_retention_days == null || (var.image_retention_days >= 1 && floor(var.image_retention_days) == var.image_retention_days)
    error_message = "image_retention_days must be null or a whole number of days >= 1."
  }
}

variable "pumpkin_release" {
  description = "A release's `pumpkinversion` line, `<url> <sha256>`. A new controller installs that release, and a running one updates itself to it (README.md, Versions)."
  type        = string

  validation {
    condition     = can(regex("^https://[^[:space:]']+ [0-9a-f]{64}$", var.pumpkin_release))
    error_message = "The release is not a `pumpkinversion` line, `<url> <sha256>`, with an https URL: give the line of a release's `pumpkinversion` asset, as a task repository's `.pumpkinversion` holds it."
  }
}

variable "members" {
  description = "The team's members, by name, each with the `ssh-ed25519` public keys of their machines, such as `~/.ssh/id_ed25519.pub`. The controller admits only these keys."
  type        = map(list(string))

  # The controller refuses the whole list for one wrong line, and then keeps on whoever was taken off.
  validation {
    condition = alltrue(flatten([for member, keys in var.members : [
      can(regex("^[a-z][a-z0-9-]{0,31}$", member)),
      [for key in keys : can(regex("^ssh-ed25519 [A-Za-z0-9+/]{68}( [ -~]*)?$", key))],
    ]]))
    error_message = "A member's name is not 1 to 32 of a-z, 0-9 and `-`, starting with a letter, or a key is not one line that begins with `ssh-ed25519`, as `ssh-keygen -t ed25519` makes."
  }

  validation {
    condition     = length(distinct([for key in flatten(values(var.members)) : try(split(" ", key)[1], key)])) == length(flatten(values(var.members)))
    error_message = "A key is listed twice: list each once, under the member whose machine holds it."
  }
}

variable "ssh_from" {
  description = "IPv4 CIDR blocks outside the VPC that may reach the controller's `sshd` at its public address, such as a member's Elastic IP as a `/32`."
  type        = list(string)
  default     = []

  validation {
    condition     = alltrue([for cidr in var.ssh_from : can(cidrnetmask(cidr))])
    error_message = "An entry of `ssh_from` is not an IPv4 CIDR block: give one such as `203.0.113.7/32`."
  }
}

variable "drain" {
  description = "Drain the controller for a cutover: `{}` or `{ reason = \"...\" }` refuses new jobs while active ones finish; `null` accepts jobs."
  type = object({
    reason = optional(string)
  })
  default  = null
  nullable = true

  validation {
    condition     = var.drain == null || var.drain.reason == null || (length(var.drain.reason) <= 256 && !can(regex("[[:cntrl:]]", var.drain.reason)) && trimspace(var.drain.reason) != "")
    error_message = "drain.reason must be null or a non-empty single-line string of at most 256 characters with no control characters."
  }
}

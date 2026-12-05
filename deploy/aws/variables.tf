variable "name" {
  description = "The team's name, which prefixes every resource's name, such as `pumpkin-<name>-sandbox`."
  type        = string

  validation {
    condition     = can(regex("^[a-z]([a-z0-9-]{0,14}[a-z0-9])?$", var.name))
    error_message = "The name is not 1 to 16 of a-z, 0-9 and `-`, starting with a letter and ending with no `-`: give one such as `alice`."
  }
}

variable "vpc_id" {
  description = "The VPC of the sandboxes and of the controller that runs them. Its associated IPv4 blocks reach the controller's `sshd`. Its ID is known at plan, as an existing VPC's is."
  type        = string
}

variable "subnet_id" {
  description = "A public subnet of that VPC, which gives each instance launched in it a public IPv4 address: sandboxes pull from ECR through its internet gateway."
  type        = string
}

variable "modal_workspaces" {
  description = "The IDs of the Modal workspaces, `ac-…`, whose tokens alone may assume the Modal pull role: the workspace of each member who runs roles on Modal. With none, the module makes no pull role, and its settings name no Modal provider."
  type        = set(string)
  default     = []

  validation {
    condition     = alltrue([for workspace in var.modal_workspaces : can(regex("^ac-[A-Za-z0-9]+$", workspace))])
    error_message = "A Modal workspace ID is not one: give one such as `ac-zrUhjAwtDAP4iR3aWkCHl2`."
  }
}

# `cpu_features` are the `/proc/cpuinfo` flags of the x86-64 levels the CPU meets (v2: cx16 to
# ssse3, v3: abm to xsave, v4: avx512*), which the tasks' needs name. Raise a class's root volume
# throughput and IOPS when its roles pull images of many GB: a pull is bound by the volume, not
# the network. gp3 allows at most 0.25 MiB/s per IOPS.
variable "classes" {
  description = "The classes of sandbox, by name: instance type, CPU flags, optional CPU model, optional price per hour in USD, and optional root volume throughput (MiB/s) and IOPS, which default to gp3's baseline of 125 and 3000."
  type = map(object({
    instance_type          = string
    cpu_features           = set(string)
    cpu_model              = optional(string)
    usd_per_hour           = optional(number)
    root_volume_throughput = optional(number, 125)
    root_volume_iops       = optional(number, 3000)
  }))

  # Each name is a bare TOML key of the settings and a Pumpkin name.
  validation {
    condition     = alltrue([for name in keys(var.classes) : can(regex("^[a-z][a-z0-9_-]{0,63}$", name))])
    error_message = "A class's name is not 1 to 64 of a-z, 0-9, `_` and `-`, starting with a letter: give one such as `compute_60`."
  }

  validation {
    condition     = alltrue([for class in values(var.classes) : class.root_volume_throughput >= 125 && class.root_volume_iops >= 3000 && class.root_volume_throughput * 4 <= class.root_volume_iops])
    error_message = "A class's root volume needs at least 125 MiB/s and 3000 IOPS, and at most 0.25 MiB/s per IOPS: for 1000 MiB/s, give at least 4000 IOPS."
  }
}

variable "root_volume_gib" {
  description = "The root volume of each sandbox's instance, in GiB, which holds its images and its workspace or scratch: 100 fits the GPU tasks' reference agents' images of about 45 GiB."
  type        = number
  default     = 100
}

variable "controller_instance_type" {
  description = "The controller's instance type, which builds the tasks' images and runs the drivers."
  type        = string
  default     = "m7i.4xlarge"
}

variable "controller_volume_gib" {
  description = "The controller's data volume, in GiB, which outlives each instance of the controller. It holds the build cache and the images of recent tasks, at about 20 to 70 GiB a task, which each job prunes as the volume fills, the trees and the records."
  type        = number
  default     = 1000
}

variable "controller_volume_iops" {
  description = "The controller's data volume's IOPS, a gp3's provisioned I/O operations a second, which the builds of several tasks at once, each unpacking and writing its layers, and the prunes share: gp3's baseline is 3000."
  type        = number
  default     = 6000
}

variable "controller_volume_throughput" {
  description = "The controller's data volume's throughput, in MiB/s, a gp3's provisioned throughput, which the builds' layers and the pushes of their images read and write: gp3's baseline is 125."
  type        = number
  default     = 500
}

variable "pumpkin_release" {
  description = "A Pumpkin release's `pumpkinversion` line: its tag, its commit and its archive's SHA-256. The controller runs that release's `pumpkin-admin install ec2 --settings` at its first boot. An apply that changes it replaces the controller: change it in a cutover, as the module's README says under Versions."
  type        = string

  validation {
    condition     = can(regex("^[a-zA-Z0-9][a-zA-Z0-9._-]* [0-9a-f]{40} [0-9a-f]{64}$", var.pumpkin_release))
    error_message = "The release is not a `pumpkinversion` line, `<tag> <commit> <sha256>`: give the line of a release's `pumpkinversion` asset, as a task repository's `.pumpkinversion` holds it."
  }
}

variable "members" {
  description = "The team's members, by name, each with the `ssh-ed25519` lines of their machines' `~/.config/pumpkin/ssh/key.pub`. The controller admits only these keys, and names each key's jobs by its member. With none, it admits no one."
  type        = map(list(string))

  # The members' list holds a line for each key, so a key with a newline would start a line of its
  # own, under whatever member it names.
  validation {
    condition     = alltrue([for key in flatten(values(var.members)) : !strcontains(key, "\n")])
    error_message = "A member's key holds a newline, which would list a line of its own: give each key as the one line of its machine's `~/.config/pumpkin/ssh/key.pub`."
  }
}

variable "ssh_from" {
  description = "The IPv4 CIDR blocks outside the controller's VPC whose machines reach its `sshd`, on port 22, at its public address, such as a member's Elastic IP as a `/32`. Machines in the VPC reach it without one. None by default."
  type        = list(string)
  default     = []

  validation {
    condition     = alltrue([for cidr in var.ssh_from : can(cidrnetmask(cidr))])
    error_message = "An entry of `ssh_from` is not an IPv4 CIDR block: give one such as `203.0.113.7/32`."
  }
}

variable "draining" {
  description = "Whether the controller's settings say `draining = true`, for a cutover. Each job that starts is then refused, and those that run go on to their ends."
  type        = bool
  default     = false
}

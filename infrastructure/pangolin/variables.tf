variable "name" {
  description = "Name prefix for all resources."
  type        = string
  default     = "pangolin"
}

variable "location" {
  description = "Hetzner location (e.g. nbg1, fsn1, hel1). Primary IPs are bound to this location."
  type        = string
  default     = "nbg1"
}

variable "server_type" {
  description = "Hetzner server type. cx23 = 2 shared vCPU (Intel), 4 GB RAM, 40 GB disk."
  type        = string
  default     = "cx23"
}

variable "image" {
  description = "OS image for the server."
  type        = string
  default     = "debian-13"
}

variable "admin_user" {
  description = "Name of the admin user created by cloud-init (root SSH login is disabled)."
  type        = string
  default     = "admin"
}

variable "ssh_public_key" {
  description = "Public SSH key for the admin user."
  type        = string
}

variable "ssh_allowed_cidrs" {
  description = "CIDRs allowed to reach SSH (22/tcp). No default on purpose; overly broad ranges are rejected."
  type        = list(string)

  validation {
    condition     = length(var.ssh_allowed_cidrs) > 0
    error_message = "Provide at least one CIDR, otherwise the server is unreachable over SSH."
  }

  validation {
    condition = alltrue([
      for c in var.ssh_allowed_cidrs :
      can(cidrhost(c, 0)) && can(regex("/[0-9]+$", c)) && tonumber(reverse(split("/", c))[0]) >= (strcontains(c, ":") ? 32 : 8)
    ])
    error_message = "Every entry must be a valid CIDR with a prefix of at least /8 (IPv4) or /32 (IPv6)."
  }

  # Terraform normalises IPv4-mapped IPv6 (::ffff:0:0/96) to a dotted IPv4 address, which would
  # sidestep the /8 minimum. Only native IPv4 and IPv6 CIDRs are accepted.
  validation {
    condition = alltrue([
      for c in var.ssh_allowed_cidrs :
      !can(cidrhost(c, 0)) || !strcontains(c, ":") || strcontains(cidrhost(c, 0), ":")
    ])
    error_message = "IPv4-mapped IPv6 CIDRs (::ffff:0:0/96) are not accepted; use a native IPv4 or IPv6 CIDR."
  }
}

variable "backups_enabled" {
  description = "Enable Hetzner server backups (adds 20% to the server price)."
  type        = bool
  default     = true
}

variable "protection_enabled" {
  description = "Enable delete and rebuild protection on the server and delete protection on the primary IPs."
  type        = bool
  default     = true
}

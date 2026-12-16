variable "name" {
  description = "Name prefix for all resources."
  type        = string
  default     = "pangolin"
}

variable "location" {
  description = "Hetzner location (e.g. nbg1, fsn1, hel1). Primary IPs are bound to this location; the live IPs are in fsn1."
  type        = string
  default     = "fsn1"
}

variable "server_type" {
  description = "Hetzner server type. cax11 = 2 shared vCPU (Ampere ARM), 4 GB RAM, 40 GB disk. cx23 is the x86 alternative."
  type        = string
  default     = "cax11"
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

  validation {
    condition     = can(regex("^[a-z_][a-z0-9_-]{0,31}$", var.admin_user)) && var.admin_user != "root"
    error_message = "admin_user must be a valid Linux user name (lowercase letters, digits, '_' and '-', max 32 characters, not starting with a digit or '-') and must not be \"root\"."
  }
}

variable "ssh_public_key" {
  description = "Public SSH key for the admin user (one line, OpenSSH format)."
  type        = string

  validation {
    condition     = can(regex("^(ssh-ed25519|ssh-rsa|ecdsa-sha2-nistp(256|384|521)|sk-ssh-ed25519@openssh\\.com|sk-ecdsa-sha2-nistp256@openssh\\.com) [A-Za-z0-9+/=]+( .*)?$", trimspace(var.ssh_public_key)))
    error_message = "ssh_public_key must be a single-line OpenSSH public key (ssh-ed25519, ssh-rsa, ecdsa-sha2-nistp*, or sk-* keys), not a private key."
  }
}

variable "ssh_allowed_cidrs" {
  description = "CIDRs allowed to reach SSH (22/tcp). No default on purpose. Must be native CIDRs with a prefix of at least /8 (IPv4) or /32 (IPv6), so 0.0.0.0/0 and ::/0 are rejected."
  type        = list(string)

  validation {
    condition     = length(var.ssh_allowed_cidrs) > 0
    error_message = "Provide at least one CIDR, otherwise the server is unreachable over SSH."
  }

  # cidrhost() only accepts "address/prefix", so this also rejects bare addresses and non-CIDR text.
  validation {
    condition     = alltrue([for c in var.ssh_allowed_cidrs : can(cidrhost(c, 0))])
    error_message = "Every entry must be a valid CIDR such as 203.0.113.10/32 or 2001:db8::/32."
  }

  # Entries failing the check above are skipped here so each bad entry yields a single error
  # (try() keeps this safe on Terraform < 1.12, where || does not short-circuit).
  validation {
    condition = alltrue([
      for c in var.ssh_allowed_cidrs :
      !can(cidrhost(c, 0)) || try(tonumber(split("/", c)[1]), 0) >= (strcontains(c, ":") ? 32 : 8)
    ])
    error_message = "CIDR prefixes must be at least /8 (IPv4) or /32 (IPv6)."
  }

  # Terraform normalises IPv4-mapped IPv6 (::ffff:0:0/96) to a dotted IPv4 address, which would
  # sidestep the /8 minimum. The condition fails when the input contains ":" (is IPv6 notation)
  # but cidrhost() returns a dotted address, i.e. it was really IPv4.
  validation {
    condition = alltrue([
      for c in var.ssh_allowed_cidrs :
      !can(cidrhost(c, 0)) || !strcontains(c, ":") || strcontains(try(cidrhost(c, 0), ":"), ":")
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

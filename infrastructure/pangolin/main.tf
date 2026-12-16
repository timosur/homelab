locals {
  labels = {
    app        = "pangolin"
    managed-by = "terraform"
  }

  any_ip = ["0.0.0.0/0", "::/0"]
}

resource "hcloud_ssh_key" "admin" {
  name       = "${var.name}-admin"
  public_key = var.ssh_public_key
  labels     = local.labels
}

# Primary IPs are independent of the server so a rebuild keeps address and DNS.
resource "hcloud_primary_ip" "ipv4" {
  name              = "${var.name}-ipv4"
  type              = "ipv4"
  location          = var.location
  auto_delete       = false
  delete_protection = var.protection_enabled
  labels            = local.labels
}

resource "hcloud_primary_ip" "ipv6" {
  name              = "${var.name}-ipv6"
  type              = "ipv6"
  location          = var.location
  auto_delete       = false
  delete_protection = var.protection_enabled
  labels            = local.labels
}

# Ports per Pangolin's install docker-compose (fosrl/pangolin install/config/docker-compose.yml):
#   80/tcp, 443/tcp  Traefik (HTTP -> HTTPS redirect / ACME, HTTPS for dashboard, API and resources)
#   51820/udp        Gerbil WireGuard (Newt sites and clients)
#   21820/udp        Gerbil clients relay / hole-punching
#   icmp             Path MTU discovery (needed by WireGuard/IPv6) and ping; Hetzner's "icmp"
#                    covers ICMPv6 for ::/0
resource "hcloud_firewall" "pangolin" {
  name   = "${var.name}-fw"
  labels = local.labels

  rule {
    description = "SSH from admin CIDRs"
    direction   = "in"
    protocol    = "tcp"
    port        = "22"
    source_ips  = var.ssh_allowed_cidrs
  }

  rule {
    description = "ICMP (PMTU discovery, diagnostics)"
    direction   = "in"
    protocol    = "icmp"
    source_ips  = local.any_ip
  }

  rule {
    description = "HTTP (Traefik, ACME)"
    direction   = "in"
    protocol    = "tcp"
    port        = "80"
    source_ips  = local.any_ip
  }

  rule {
    description = "HTTPS (Traefik)"
    direction   = "in"
    protocol    = "tcp"
    port        = "443"
    source_ips  = local.any_ip
  }

  rule {
    description = "WireGuard (Gerbil)"
    direction   = "in"
    protocol    = "udp"
    port        = "51820"
    source_ips  = local.any_ip
  }

  rule {
    description = "Pangolin clients (Gerbil)"
    direction   = "in"
    protocol    = "udp"
    port        = "21820"
    source_ips  = local.any_ip
  }
}

resource "hcloud_server" "pangolin" {
  name         = var.name
  server_type  = var.server_type
  image        = var.image
  location     = var.location
  ssh_keys     = [hcloud_ssh_key.admin.id]
  firewall_ids = [hcloud_firewall.pangolin.id]
  backups      = var.backups_enabled
  labels       = local.labels

  delete_protection  = var.protection_enabled
  rebuild_protection = var.protection_enabled

  public_net {
    ipv4_enabled = true
    ipv4         = hcloud_primary_ip.ipv4.id
    ipv6_enabled = true
    ipv6         = hcloud_primary_ip.ipv6.id
  }

  user_data = templatefile("${path.module}/cloud-init.yaml.tftpl", {
    admin_user     = var.admin_user
    ssh_public_key = var.ssh_public_key
  })

  lifecycle {
    # cloud-init only runs on first boot; editing it (or a newer image or SSH key) must not
    # silently force a replacement. Use `terraform apply -replace=hcloud_server.pangolin`
    # deliberately (after disabling protection) to rebuild.
    ignore_changes = [user_data, image, ssh_keys]
  }
}

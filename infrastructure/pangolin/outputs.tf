output "server_id" {
  description = "Hetzner server ID."
  value       = hcloud_server.pangolin.id
}

output "ipv4_address" {
  description = "Public IPv4 (stable primary IP) for the A records."
  value       = hcloud_primary_ip.ipv4.ip_address
}

output "ipv6_address" {
  description = "Public IPv6 (stable primary IP) for the AAAA records."
  value       = hcloud_primary_ip.ipv6.ip_address
}

output "ipv6_network" {
  description = "IPv6 /64 network of the primary IPv6."
  value       = hcloud_primary_ip.ipv6.ip_network
}

# Pangolin on Hetzner Cloud (Terraform)

Provisions the VM that will host the self-hosted Pangolin server (Pangolin + Gerbil + Traefik).
This stack only creates the infrastructure: server, stable primary IPv4/IPv6, firewall, SSH key and
a minimal cloud-init (admin user, SSH hardening, unattended security upgrades, Docker Engine +
compose plugin). Pangolin itself is installed later by an Ansible role.

Applying is manual; CI only runs `fmt`, `validate` and `tflint`.

## Firewall

| Port      | Proto | Source             | Purpose                                |
| --------- | ----- | ------------------ | -------------------------------------- |
| 80        | tcp   | everywhere         | Traefik: HTTP redirect, ACME           |
| 443       | tcp   | everywhere         | Traefik: dashboard, API, resources     |
| 51820     | udp   | everywhere         | Gerbil WireGuard (Newt sites)          |
| 21820     | udp   | everywhere         | Gerbil client connections              |
| 22        | tcp   | `ssh_allowed_cidrs`| SSH (variable, `0.0.0.0/0` rejected)   |

Ports follow Pangolin's install `docker-compose.yml`. UDP/443 (HTTP/3) is intentionally not opened.

## One-time state backend bootstrap

The backend is **not** created by this Terraform. Run once with the Azure CLI as an owner of the subscription:

```bash
LOCATION=westeurope
RG=rg-homelab-tfstate
SA=sthomelabtfstate$RANDOM      # must be globally unique, lowercase alphanumerics
CONTAINER=tfstate

az group create -n "$RG" -l "$LOCATION"
az storage account create -n "$SA" -g "$RG" -l "$LOCATION" \
  --sku Standard_LRS --kind StorageV2 --min-tls-version TLS1_2 \
  --allow-blob-public-access false --allow-shared-key-access false
az storage account blob-service-properties update --account-name "$SA" -g "$RG" \
  --enable-versioning true
az storage container create -n "$CONTAINER" --account-name "$SA" --auth-mode login

# Grant yourself (the person applying) data-plane access; repeat for any other principal
SCOPE=$(az storage account show -n "$SA" -g "$RG" --query id -o tsv)
az role assignment create --assignee "$(az ad signed-in-user show --query id -o tsv)" \
  --role "Storage Blob Data Contributor" --scope "$SCOPE"
```

Then copy `backend.hcl.example` to `backend.hcl` (git-ignored) and fill in the names.

## Usage

```bash
cd infrastructure/pangolin
az login                                   # backend uses Azure AD auth
export HCLOUD_TOKEN=...                    # Read & Write token of a dedicated Hetzner project
cp terraform.tfvars.example terraform.tfvars   # set ssh_public_key and ssh_allowed_cidrs
terraform init -backend-config=backend.hcl
terraform plan
terraform apply
```

The Hetzner token is read from `HCLOUD_TOKEN` only. Store it in Key Vault `homelab-timosur`
(e.g. secret `hcloud-token`) and export it from there:
`export HCLOUD_TOKEN=$(az keyvault secret show --vault-name homelab-timosur -n hcloud-token --query value -o tsv)`.
Never put it in a tfvars file.

Outputs: `server_id`, `ipv4_address`, `ipv6_address`, `ipv6_network`.

## Protection and rebuilds

- Server and primary IPs have delete protection (server also rebuild protection) when
  `protection_enabled = true` (default). To destroy or rebuild, set it to `false`, apply, then proceed.
- Primary IPs have `auto_delete = false`, so replacing the server keeps both addresses.
- `user_data` and `image` are in `ignore_changes`: editing cloud-init does not replace the server.
  To rebuild deliberately: `terraform apply -replace=hcloud_server.pangolin` (with protection disabled).
- Backups (`backups_enabled`, default on) cost 20% of the server price.

## DNS

This change does not touch DNS. `api.pangolin.timosur.com` and `app.pangolin.timosur.com` keep pointing at
the current host (`2.31.64.255`, see `apps/pangolin-newt/cronjob.yaml`) and are switched to the
`ipv4_address`/`ipv6_address` outputs only during the later migration, so Newt keeps working without re-enrollment.

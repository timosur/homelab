# Pangolin on Hetzner Cloud (Terraform)

Provisions the VM that will host the self-hosted Pangolin server (Pangolin + Gerbil + Traefik).
This stack only creates the infrastructure: server, stable primary IPv4/IPv6, firewall, SSH key and
a minimal cloud-init (admin user, SSH hardening, unattended security upgrades, Docker Engine +
compose plugin). Pangolin itself is installed by the Ansible role `ansible/roles/pangolin`
(`ansible/playbooks/pangolin.yml`); see the migration runbook
[`docs/runbooks/pangolin-hetzner-migration.md`](../../docs/runbooks/pangolin-hetzner-migration.md).

Docker is installed by cloud-init because the base host prerequisites belong to the VM; Pangolin's own
configuration and containers are deployed by Ansible.

Applying is manual. The workflow `.github/workflows/terraform-pangolin.yaml` runs on pull requests and pushes
to `main` that touch `infrastructure/**`: `terraform fmt -check`, `init -backend=false`, `validate` and
`tflint`. It needs no credentials and never plans or applies.

## Firewall

| Port      | Proto | Source              | Purpose                                                          |
| --------- | ----- | ------------------- | ---------------------------------------------------------------- |
| -         | icmp  | everywhere          | Path MTU discovery, ping (Hetzner `icmp` also covers ICMPv6)     |
| 80        | tcp   | everywhere          | Traefik: HTTP redirect, ACME                                     |
| 443       | tcp   | everywhere          | Traefik: dashboard, API, resources                               |
| 51820     | udp   | everywhere          | Gerbil WireGuard (Newt sites)                                    |
| 21820     | udp   | everywhere          | Gerbil client connections                                        |
| 22        | tcp   | `ssh_allowed_cidrs` | SSH; CIDRs must be at least /8 (IPv4) or /32 (IPv6), so `0.0.0.0/0` and `::/0` are rejected |

Ports follow Pangolin's install `docker-compose.yml`. UDP/443 (HTTP/3) is intentionally not opened.

## One-time state backend bootstrap

The backend is **not** created by this Terraform. Run once with the Azure CLI as an owner of the subscription.
The live backend is `sthomelabtfstate6086` in `rg-homelab-tfstate`, subscription **Homelab**
(`ab4ef4d7-e374-4fef-ad25-b607dcab3669`, the one holding Key Vault `homelab-timosur`). Pass
`--subscription` explicitly or `az account set` first: the CLI default may be a different subscription.

```bash
az account set -s Homelab
# Fresh subscriptions may not have the storage provider registered yet.
az provider register -n Microsoft.Storage --wait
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
# Container via the management plane: needs no data-plane role
az storage container-rm create --storage-account "$SA" -g "$RG" -n "$CONTAINER"

# Data-plane access for state reads/writes (the backend uses Azure AD auth).
# Grant it to the person applying; repeat for any other principal (e.g. a CI service
# principal, should one ever run plan/apply). RBAC can take 1-5 minutes to propagate.
SCOPE=$(az storage account show -n "$SA" -g "$RG" --query id -o tsv)
az role assignment create --assignee "$(az ad signed-in-user show --query id -o tsv)" \
  --role "Storage Blob Data Contributor" --scope "$SCOPE"
```

Then copy `backend.hcl.example` to `backend.hcl` (git-ignored) and fill in the names, including
`subscription_id` (otherwise the backend uses whatever subscription the CLI defaults to).

## Before the first apply: check stock, image and location

The defaults are `fsn1` and `cax11` (Ampere ARM, 2 vCPU, 4 GB, 40 GB): the primary IPs were imported from
the previous hand-built server in `fsn1`, and `cx23` was sold out there in December 2026. All images used
(Debian, Docker, Pangolin, Gerbil, Traefik) support arm64. Check stock before creating or rebuilding:

```bash
hcloud server-type list            # is the type offered, and where?
hcloud location list
hcloud image list --type system    # confirm the image name, e.g. debian-13
```

or use the Hetzner console. `cx23` (x86, ~€6.53) is the alternative when in stock; avoid `cpx22`, which costs
~€23/month. Verify the `image` name (default `debian-13`) with
`hcloud image list`. **Choose the location before the first apply**: the primary IPs are bound to it,
and changing it later means new addresses (and DNS changes).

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
- `user_data`, `image` and `ssh_keys` are in `ignore_changes`: editing cloud-init or rotating `ssh_public_key`
  does not replace the server. The key is only used at creation; rotate it on the host (later via Ansible).
  To rebuild deliberately: `terraform apply -replace=hcloud_server.pangolin` (with protection disabled).
- Backups (`backups_enabled`, default on) cost 20% of the server price.
- Cost (December 2026, gross): `cax11` €7.13 + backups €1.43 + primary IPv4 €0.60 (IPv6 free) ≈ **€9.16/month**.
- The primary IPs predate this stack (imported with `terraform import`); they have `auto_delete = false` and delete
  protection, so the addresses survive any server replacement.

## Admin account

Cloud-init creates one admin user (`admin_user`) with passwordless `sudo` and membership of the `docker`
group. Both are deliberate: the account has no password (locked), so `sudo` cannot be password-gated, and
the Ansible follow-up needs unattended privileged access. Note that the `docker` group is equivalent to root.
This is acceptable because SSH is key-only, restricted to this single user (`AllowUsers`, no root login), and
the firewall only admits SSH from `ssh_allowed_cidrs`.

## DNS

This change does not touch DNS. `api.pangolin.timosur.com` and `app.pangolin.timosur.com` keep pointing at
the current host (see `apps/pangolin-newt/cronjob.yaml`) and are switched to the
`ipv4_address`/`ipv6_address` outputs only during the migration (see the runbook), so Newt keeps working without
re-enrollment. The Ansible inventory takes the VM address from `PANGOLIN_HOST`:
`export PANGOLIN_HOST=$(terraform output -raw ipv4_address)`.

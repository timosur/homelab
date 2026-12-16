# Runbook: move Pangolin to the Hetzner VM

Moves the self-hosted Pangolin server (Pangolin + Gerbil + Traefik) from the current host (`2.31.64.255`,
pinned in `apps/pangolin-newt/cronjob.yaml`) to the VM from `infrastructure/pangolin`, keeping data, Newt site and
API key so nothing has to be re-enrolled. A fresh install without data migration is described at the end.

> **Status: completed on 2026-12-16 (about 5½ minutes of downtime).** The old server turned out to be a
> hand-built Hetzner VM (`homelab-pangolin`, cax11, Ubuntu, Pangolin 1.25.2, SQLite) in the same project. The
> migration therefore **kept the IPs** instead of switching DNS, so DNS and `hostAliases` did not change:
>
> 1. Primary IPs: `auto_delete` off and delete protection on (CLI), then `terraform import` into
>    `hcloud_primary_ip.ipv4`/`ipv6`.
> 2. Dry run: throwaway VM with the repo's cloud-init, playbook with a restore of data from a snapshot clone,
>    `curl --resolve` checks.
> 3. Cutover: `hcloud server shutdown` the old server, boot it into rescue mode (no SSH key on the old host
>    was available), mount the root disk read-only and `tar` `/opt/pangolin/config`, power off,
>    `hcloud primary-ip unassign` both IPs, `terraform apply` (new server takes the IPs), playbook with
>    `-e pangolin_restore_archive=...`.
> 4. **Restart Newt** (`kubectl --context homelab -n newt rollout restart deploy/pangolin-newt-newt-main-tunnel`).
>    This was skipped at first and caused a ~10 minute outage: Newt reconnected on its own, but the sync from the
>    newer Pangolin (1.25.2 → 1.28.3; Pangolin's in-memory config version restarts at 0) removed all of Newt's
>    proxy listeners without adding the new ones, so every resource returned 502. A fresh Newt process registers
>    from scratch and receives the full target list. Always restart Newt after replacing or upgrading Pangolin.
>
> The old server stays powered off (label `status=decommission-pending`, no IPs) as rollback. To roll back:
> power off `pangolin`, unassign both primary IPs, assign them to `homelab-pangolin`, power it on. After the
> rollback window, delete `homelab-pangolin` and its firewall `homelab-firewall` with the CLI (neither is in
> Terraform). The sections below describe the general DNS-switch procedure.

Everything is manual. Nothing here runs in CI. Commands run from the repo root unless noted.

Terms: `$OLD` is the SSH target of the old server (`user@host`), `$OLD_DIR` the directory on it that holds
`docker-compose.yml` and `config/`. `$PANGOLIN_HOST` is the new VM's IPv4 (Terraform output).

## 0. Prerequisites

1. **Terraform state backend** exists: one-time bootstrap in
   [`infrastructure/pangolin/README.md`](../../infrastructure/pangolin/README.md#one-time-state-backend-bootstrap), plus
   `backend.hcl` and `terraform.tfvars` (`ssh_public_key`, `ssh_allowed_cidrs` that include your current IP).
2. **Hetzner token** in Key Vault `homelab-timosur` as `hcloud-token`:
   ```bash
   az login
   export HCLOUD_TOKEN=$(az keyvault secret show --vault-name homelab-timosur -n hcloud-token --query value -o tsv)
   ```
3. **Server secret.** `server.secret` in Pangolin's `config.yml` is the key Pangolin uses to encrypt secrets it has to
   read back later (OIDC client secrets, provider API keys, target auth tokens, stored certificate keys, the organization SSH CA key;
   upstream `docs/database.md`, `server/lib/certificates.ts`, `server/lib/sshCA.ts`). When you migrate the database, the
   new server **must use the old server's secret**, otherwise that data cannot be decrypted. Copy it into Key Vault
   without printing it (needs `yq`; if the old container sets `SERVER_SECRET` in its environment instead of
   `config.yml`, take it from `docker inspect pangolin` there):
   ```bash
   az keyvault secret set --vault-name homelab-timosur -n pangolin-server-secret \
     --value "$(ssh $OLD "sudo cat $OLD_DIR/config/config.yml" | yq -r '.server.secret')" --output none
   ```
   For a fresh install generate a new one instead: `openssl rand -base64 32`.
4. **ACME email** in Key Vault:
   ```bash
   az keyvault secret set --vault-name homelab-timosur -n pangolin-letsencrypt-email --value 'you@example.com' --output none
   ```
5. Tools on the controller: `terraform`, `ansible-core`, `az`, `jq`, `yq`, `kubectl`, `dig`, `curl`, `openssl`.
   `ansible-galaxy collection install -r ansible/requirements.yml`.

## 1. T-1 day: lower TTLs

The cutover is only as fast as the DNS TTL. At least one old-TTL ahead of the cutover (24 h to be safe), set the TTL
of **every** A/AAAA (or CNAME) record that points at Pangolin to 300 s or lower, and note the old values for step 9.

Hostnames served by Pangolin: the two Pangolin endpoints plus every route in `apps/pangolin-newt/routes.json`:

```bash
{ echo app.pangolin.timosur.com; echo api.pangolin.timosur.com
  jq -r '.routes[] | if .subdomain then "\(.subdomain).\(.domain)" else .domain end' apps/pangolin-newt/routes.json
} | sort -u
```

At the time of writing:

| Hostname | Source |
| --- | --- |
| `app.pangolin.timosur.com` | Dashboard, Newt endpoint |
| `api.pangolin.timosur.com` | Integration API (route reconciler) |
| `timosur.com`, `auth.`, `docs.`, `mealie.`, `ai.`, `factory-hooks.timosur.com` | `routes.json` |
| `givgroov.de` | `routes.json` |
| `bike-weather.com`, `fahrrad-wetter.com`, `preview.bike-weather.com`, `auth.bike-weather.com` | `routes.json` |

`routes.json` does not use wildcards; if your DNS has a wildcard record for a Pangolin domain, lower it too.
Resources created by hand in the dashboard are not in `routes.json`; list them all from the old server's API:

```bash
KEY=$(az keyvault secret show --vault-name homelab-timosur -n pangolin-api-key --query value -o tsv)
curl -s -H "Authorization: Bearer $KEY" https://api.pangolin.timosur.com/v1/org/timosur/public-resources \
  | jq -r '.. | objects | .fullDomain? // empty' | sort -u
```

## 2. Create the VM

```bash
cd infrastructure/pangolin
terraform init -backend-config=backend.hcl
terraform plan
terraform apply
export PANGOLIN_HOST=$(terraform output -raw ipv4_address)
export PANGOLIN_HOST6=$(terraform output -raw ipv6_address)
cd ../..
ssh admin@$PANGOLIN_HOST 'cloud-init status --wait; docker compose version'
```

Cloud-init reboots the VM once; if SSH drops, retry after a minute. Expected: `status: done` and a compose version.
`admin` is the default `admin_user`.

## 3. Record the old versions

DB migrations are forward-only. The new stack must not be older than the old one, for Pangolin and Gerbil. Traefik
should not be older either.

```bash
ssh $OLD 'sudo docker ps --format "{{.Names}}\t{{.Image}}"'
ssh $OLD 'sudo docker exec traefik traefik version | head -3'
ssh $OLD "sudo grep -A3 badger $OLD_DIR/config/traefik/traefik_config.yml"
```

If an image is tagged `latest`, compare its digest with the tags (`docker buildx imagetools inspect
docker.io/fosrl/pangolin:1.28.3`) or read the image's `org.opencontainers.image.version` label
(`docker image inspect --format '{{json .Config.Labels}}' <image>`).

Compare against the role defaults in `ansible/roles/pangolin/defaults/main.yml`
(`pangolin_version` 1.28.3, `pangolin_gerbil_version` 1.6.1, `pangolin_traefik_version` v3.7.20,
`pangolin_badger_version` v1.8.0). If the old server is newer, raise the defaults first (own commit) and re-run the
checks. If it is older, the first start on the new VM runs the migrations on the restored database, so keep the archive
from step 6 as the rollback copy.

## 4. Dry install (no data)

Installs the stack on the VM with an empty database to prove the role, the firewall and Traefik work.

```bash
cd ansible
ansible-playbook playbooks/pangolin.yml --check --diff     # preview; config.yml diff is hidden (secret)
ansible-playbook playbooks/pangolin.yml
```

The playbook reads `pangolin-server-secret` and `pangolin-letsencrypt-email` from Key Vault (override with `-e`).
Check, still before any DNS change, with `--resolve` so DNS is not involved (`-k`: Traefik serves its default
certificate until DNS points here, and ACME HTTP-01 errors in the Traefik log are expected for the same reason):

```bash
ssh admin@$PANGOLIN_HOST 'sudo docker compose -f /opt/pangolin/docker-compose.yml ps'    # pangolin healthy, gerbil + traefik running
curl -sk --resolve app.pangolin.timosur.com:443:$PANGOLIN_HOST https://app.pangolin.timosur.com/api/v1/ -o /dev/null -w '%{http_code}\n'   # 200
curl -sk --resolve api.pangolin.timosur.com:443:$PANGOLIN_HOST https://api.pangolin.timosur.com/v1/docs -o /dev/null -w '%{http_code}\n'  # Integration API Swagger UI; any status below 400 shows the router works
curl -sI --resolve app.pangolin.timosur.com:80:$PANGOLIN_HOST http://app.pangolin.timosur.com/ | head -3                                 # redirect to https
ssh admin@$PANGOLIN_HOST 'sudo docker logs gerbil --tail 20; sudo docker logs traefik --tail 20'                                         # no crash loops
```

Re-running the playbook must report `changed=0`.

## 5. Prepare the cutover

1. Tell anyone with admin access to stop changing things in the Pangolin dashboard.
2. Check the TTLs from step 1 have expired: `dig +noall +answer app.pangolin.timosur.com` shows the lowered TTL.
3. Diff the old `config.yml` and Traefik config against what the role renders. The restore deliberately does not
   copy them, so anything custom must be mapped to role variables (`pangolin_config_extra`, `pangolin_flags`,
   `pangolin_base_domain`, `pangolin_dashboard_url`, `pangolin_gerbil_base_endpoint`, `pangolin_integration_api_host`,
   `pangolin_traefik_config_token`). Look at additional `domains:`, `email:` (SMTP), `flags:`, `traefik.config_token`,
   extra routers in `dynamic_config.yml` and a DNS-challenge resolver in `traefik_config.yml`:
   ```bash
   ssh $OLD "sudo cat $OLD_DIR/config/config.yml" | sed -E 's/(secret|smtp_pass|config_token): .*/\1: <redacted>/'
   ssh $OLD "sudo cat $OLD_DIR/config/traefik/traefik_config.yml $OLD_DIR/config/traefik/dynamic_config.yml"
   ssh admin@$PANGOLIN_HOST 'sudo cat /opt/pangolin/config/config.yml' | sed -E 's/(secret|config_token): .*/\1: <redacted>/'
   ```
4. Note that Newt uses `https://app.pangolin.timosur.com` (`apps/pangolin-newt/external-secret.yaml`). Pangolin hands out
   `gerbil.base_endpoint` as the WireGuard endpoint; the role defaults it to the dashboard host, so Newt follows the DNS
   switch. If the old `base_endpoint` differs, set `pangolin_gerbil_base_endpoint` accordingly.

## 6. Cutover

The route reconciler CronJob (`*/15`) keeps running; runs that fail while the old server is down are harmless
(`backoffLimit: 2`, `concurrencyPolicy: Forbid`). It cannot be suspended with `kubectl` because Argo CD self-heals.

1. **Stop the old stack** (stop, not `down`, so it can be started again for rollback) and archive `config/`. SQLite is
   only consistent once Pangolin has stopped:
   ```bash
   ssh $OLD "cd $OLD_DIR && sudo docker compose stop"
   ssh $OLD "cd $OLD_DIR && sudo tar -czf /tmp/pangolin-config.tgz config && sudo chown \$USER /tmp/pangolin-config.tgz && chmod 600 /tmp/pangolin-config.tgz"
   scp $OLD:/tmp/pangolin-config.tgz ~/pangolin-config.tgz
   chmod 600 ~/pangolin-config.tgz
   tar -tzf ~/pangolin-config.tgz | grep -E '^config/(db/db\.sqlite|key|letsencrypt/acme\.json)$'   # all three must be listed
   ```
   The archive holds the database, the server secret and private keys. Treat it as a secret and delete it in step 9.
   If one of the three members is missing (for example no `key` because Gerbil was not used), remove it from
   `pangolin_restore_include`.
2. **Reset the dry-install database.** Pangolin created `db.sqlite` in step 4 and the restore only runs when it is
   absent:
   ```bash
   ssh admin@$PANGOLIN_HOST 'cd /opt/pangolin && sudo docker compose down && sudo rm -rf config/db'
   ```
3. **Restore and start** (from `ansible/`):
   ```bash
   ansible-playbook playbooks/pangolin.yml -e pangolin_restore_archive=$HOME/pangolin-config.tgz
   ```
   The restore extracts `config/db`, `config/letsencrypt` and `config/key`; `config.yml` and `traefik/` are templated.
4. **Verify before DNS moves** (the restored database must answer with the old data, using the old API key):
   ```bash
   ssh admin@$PANGOLIN_HOST 'sudo docker compose -f /opt/pangolin/docker-compose.yml ps; sudo docker logs pangolin --tail 50'
   KEY=$(az keyvault secret show --vault-name homelab-timosur -n pangolin-api-key --query value -o tsv)
   curl -sk --resolve api.pangolin.timosur.com:443:$PANGOLIN_HOST -H "Authorization: Bearer $KEY" \
     https://api.pangolin.timosur.com/v1/org/timosur/domains | jq '.data'      # lists the domains of routes.json
   ```
   Expected: all containers up, no migration or decryption errors in the Pangolin log, the domains listed. A decryption
   error means the server secret differs from the old one: stop, fix the Key Vault value and redo steps 2-3.
5. **Switch DNS** to the new VM for every hostname from step 1: A to `$PANGOLIN_HOST`, AAAA to `$PANGOLIN_HOST6`.
   If a hostname is a CNAME to `app.pangolin.timosur.com`, only the target's records change. The role does not enable
   IPv6 on the Docker network, and IPv6 reachability of the published ports depends on the Docker daemon settings on
   the VM, so test it before publishing AAAA records:
   `curl -6 -sk --resolve app.pangolin.timosur.com:443:[$PANGOLIN_HOST6] https://app.pangolin.timosur.com/api/v1/ -o /dev/null -w '%{http_code}\n'`.
   Remove AAAA records that would still point at the old host.
6. **Point the CronJob at the new server.** In a PR change `apps/pangolin-newt/cronjob.yaml`
   (not part of the PR that adds this runbook):
   ```diff
            hostAliases:
              # CoreDNS may retain an NXDOMAIN response after a DNS record change.
   -          - ip: 2.31.64.255
   +          - ip: <terraform output -raw ipv4_address>
                hostnames:
                  - api.pangolin.timosur.com
   ```
   Once resolvers everywhere return the new address, the whole `hostAliases` block can be removed in a later change.
   Merge the PR so Argo CD syncs it.
7. **Restart Newt.** The Deployment is named `<release>-newt-<instance>` by the chart; with Argo CD's release name
   `pangolin-newt` and instance `main-tunnel` that is `pangolin-newt-newt-main-tunnel` (rendered with
   `helm template pangolin-newt fossorial/newt --version 1.5.0`; confirm with `kubectl -n newt get deploy`):
   ```bash
   kubectl -n newt get deploy
   kubectl -n newt rollout restart deploy/pangolin-newt-newt-main-tunnel
   kubectl -n newt rollout status deploy/pangolin-newt-newt-main-tunnel
   kubectl -n newt logs deploy/pangolin-newt-newt-main-tunnel --tail=50
   ```

## 7. Verify

1. Newt is connected: the Pangolin dashboard (`https://app.pangolin.timosur.com`) shows the site online, and the Newt log
   shows a successful connection to the endpoint instead of retries.
2. Run the reconciler once and read its output; each route must print `host -> ip:port`:
   ```bash
   kubectl -n newt create job --from=cronjob/pangolin-routes manual-$(date +%s)
   kubectl -n newt logs -f job/manual-<timestamp>
   ```
   Delete the job afterwards: `kubectl -n newt delete job manual-<timestamp>`.
3. Every public hostname answers and presents a valid certificate:
   ```bash
   for h in $(jq -r '.routes[] | if .subdomain then "\(.subdomain).\(.domain)" else .domain end' apps/pangolin-newt/routes.json | sort -u) app.pangolin.timosur.com api.pangolin.timosur.com; do
     printf '%s  DNS=%s  HTTP=%s  ' "$h" "$(dig +short "$h" A | head -1)" "$(curl -s -o /dev/null -w '%{http_code}' --max-time 15 "https://$h/")"
     echo | openssl s_client -connect "$h:443" -servername "$h" 2>/dev/null | openssl x509 -noout -issuer -enddate | tr '\n' ' '; echo
   done
   ```
   Expected: DNS equals `$PANGOLIN_HOST`, HTTP codes as before the move (redirect or SSO page for protected apps, 200 for
   `public: true` ones), issuer Let's Encrypt, `notAfter` in the future. The restored `acme.json` provides existing certificates;
   new ones are issued over HTTP-01 once DNS points at the VM (`docker logs traefik`).
4. Log in to the dashboard (SSO/OIDC users included) and open one resource.

## 8. Rollback

Possible until the old VM is deleted. Do not run both servers against Newt at the same time.

1. Stop the new stack: `ssh admin@$PANGOLIN_HOST 'cd /opt/pangolin && sudo docker compose stop'`.
   Changes made on the new server since the cutover exist only there; if you need them, copy `config/db` back
   to `$OLD_DIR/config/db` (old stack stopped) before starting it.
2. Start the old stack: `ssh $OLD "cd $OLD_DIR && sudo docker compose start"`.
3. Point every DNS record from step 1.5 back at the old address (TTLs are still low).
4. Revert the `hostAliases` change from step 6.6 and let Argo CD sync.
5. `kubectl -n newt rollout restart deploy/pangolin-newt-newt-main-tunnel` and repeat the checks in section 7.

## 9. Clean up and decommission

Wait N days (suggested: 7) with the new server in normal use, then:

- Restore the original TTLs recorded in step 1.
- Remove the `hostAliases` block from `apps/pangolin-newt/cronjob.yaml` if DNS resolves correctly in the cluster.
- Delete `~/pangolin-config.tgz` and `/tmp/pangolin-config.tgz` on the old host. If you want a last copy, keep it
  encrypted outside the repo; it contains the server secret.
- The old VM is not in Terraform: take a final snapshot if wanted, then delete it at its provider by hand. Revoke what
  was only used for it: its SSH access and keys, entries for its IP in any firewall or allow-list, and stale DNS records.
- The server secret was kept, so no rotation is needed. Rotating it would invalidate the data it encrypts.

## Alternative: fresh install, no data migration

Use this when the old data is not worth keeping. Everything that lives in the database has to be set up again:
users and SSO/IdP, organization, domains, sites, resources, API key.

1. Prerequisites as in section 0, but with a **new** `pangolin-server-secret` (`openssl rand -base64 32`).
2. Section 2 (VM) and section 4 (install; this is the real install, there is no reset and no restore).
3. Create the first admin: the setup token is in the log, `ssh admin@$PANGOLIN_HOST 'sudo docker logs pangolin 2>&1 | grep -A2 "SETUP TOKEN"'`;
   open `https://app.pangolin.timosur.com/auth/initial-setup` (DNS or `/etc/hosts` pointing at the VM).
4. In the dashboard: create the organization with ID `timosur` (it must match `organization` in `routes.json`), add and
   verify every domain used by `routes.json` (`timosur.com`, `givgroov.de`, `bike-weather.com`, `fahrrad-wetter.com`,
   `preview.bike-weather.com`, `auth.bike-weather.com`), configure IdP/users.
5. Create a **site** of type Newt. Store its credentials and a new organization API key in Key Vault:
   ```bash
   az keyvault secret set --vault-name homelab-timosur -n pangolin-newt-id     --value '<newt id>'     --output none
   az keyvault secret set --vault-name homelab-timosur -n pangolin-newt-secret --value '<newt secret>' --output none
   az keyvault secret set --vault-name homelab-timosur -n pangolin-api-key     --value '<api key>'     --output none
   ```
   Then refresh the ExternalSecrets: `kubectl -n newt annotate externalsecret pangolin-newt-auth pangolin-api-auth force-sync=$(date +%s) --overwrite`.
6. Put the new site's numeric ID into `siteId` in `apps/pangolin-newt/routes.json` (the Swagger UI at
   `https://api.pangolin.timosur.com/v1/docs` documents the sites endpoint) and merge it, together with the `hostAliases`
   IP change from step 6.6.
7. Switch DNS (6.5), restart Newt (6.7) and verify (section 7). The reconciler recreates the resources from `routes.json`.
   Without a restored `acme.json`, certificates are issued fresh over HTTP-01 (Let's Encrypt rate limits apply).

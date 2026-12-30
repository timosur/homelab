# homelab

My HomeLab running on a local K3s cluster with GitOps workflow.

## Architecture

- **Cluster**: K3s on local hardware (control plane `homelab-amd`, two ARM workers, a GPU worker `homelab-gpu` and a desktop worker `homelab-amd-desktop`, provisioned via Ansible)
- **CNI**: Cilium with Gateway API support and L2 announcements
- **GitOps**: ArgoCD (App of Apps pattern), automated sync for most apps
- **Ingress**: Envoy Gateway for home/LAN services; Pangolin and Newt for internet services
- **TLS**: cert-manager for the home gateway; Pangolin for internet services
- **DNS**: Pi-hole for local DNS; public domains configured for Pangolin
- **Storage**: Synology CSI Driver (iSCSI), SMB CSI Driver, and NFS CSI Driver (Dark Factory workspaces)
- **Secrets**: External Secrets Operator with Azure Key Vault
- **Identity**: Authentik; Vaultwarden for passwords
- **Observability and Security**: Monitoring stack, Hubble, Tetragon, Trivy Operator, Kured for node reboots
- **Databases**: CloudNativePG, with Crossplane-provisioned per-app databases
- **AI / Agents**: AgentGateway, Dark Factory sandboxes (Kata) with a wake-on-LAN proxy
- **Cloud**: Terraform-managed Hetzner VM for the self-hosted Pangolin server (`infrastructure/pangolin/`)
- **Dependency Updates**: Renovate Bot for automated image and chart updates

## Repository Structure

```text
homelab/
├── ansible/                    # Ansible playbooks and roles for cluster provisioning
│   ├── inventory.yml
│   ├── playbooks/
│   │   ├── amd-gpu.yml
│   │   ├── amdgpu-runtime-pm.yml
│   │   ├── argocd-gitops-setup.yml
│   │   ├── cluster-backup.yml
│   │   ├── dark-factory-kata.yml
│   │   ├── dark-factory-power-guard.yml
│   │   ├── home-mount.yml
│   │   ├── k3s-cluster.yml
│   │   ├── k3s-update.yml
│   │   ├── node-hardening.yml
│   │   ├── pangolin.yml
│   │   ├── power-off.yml       # Clean shutdown of the whole lab
│   │   └── power-on.yml        # Preflight + guided start-up order
│   └── roles/
│       ├── amd-gpu/
│       ├── amdgpu-runtime-pm/
│       ├── argocd-install/
│       ├── cilium/
│       ├── cluster-backup/
│       ├── dark-factory-kata/
│       ├── dark-factory-power-guard/
│       ├── gitops-setup/
│       ├── gpu-blacklist/
│       ├── home-mount/
│       ├── k3s-control-plane/
│       ├── k3s-desktop-worker/
│       ├── k3s-gpu-worker/
│       ├── k3s-update/
│       ├── k3s-worker/
│       ├── node-hardening/
│       ├── pangolin/          # Pangolin + Gerbil + Traefik on the Hetzner VM
│       ├── power-off/
│       ├── power-on/
│       └── wakeonlan/
├── apps/                       # Application definitions and ArgoCD apps
│   ├── _argocd/               # ArgoCD Application manifests
│   ├── root.yaml              # Root ArgoCD Application (App of Apps)
│   ├── agent-sandbox/         # Agent sandbox controller
│   ├── agentgateway/          # LLM and MCP gateway
│   ├── argocd/                # ArgoCD self-management overlay
│   ├── atuin/, atuin-ai/      # Shell history sync and AI service
│   ├── authentik/             # Identity provider
│   ├── bike-weather*/         # Bike weather app (backend, auth, preview)
│   ├── cert-manager/          # Certificate management (DNS-01)
│   ├── cloudnative-pg/        # PostgreSQL operator
│   ├── cratekeeper/           # Cratekeeper landing page
│   ├── crossplane/            # Crossplane app database composition
│   ├── dark-factory/          # Dark Factory chart values, runtime class, alerts
│   ├── dark-factory-sync/     # Git-owned Dark Factory personas and MCP servers
│   ├── dark-factory-wake/     # Sandbox admission webhooks and power interlock
│   ├── external-secrets/      # External secrets operator
│   ├── garden/                # Garden management app
│   ├── givgroov/              # Music sharing app
│   ├── home-assistant/        # Home automation
│   ├── house-builder/         # House builder app
│   ├── kured/                 # Node reboot daemon
│   ├── mealie/                # Recipe management
│   ├── monitoring/            # Monitoring and alerting
│   ├── navidrome/             # Music streaming (NAS library)
│   ├── nfs-csi-driver/        # NFS storage driver (workspaces)
│   ├── open-webui/            # LLM interface
│   ├── pangolin-newt/         # Pangolin tunnel and public route reconciliation
│   ├── paperless/             # Document management
│   ├── penpot/                # Design and prototyping
│   ├── pi-hole/               # DNS ad blocker
│   ├── portfolio/             # Personal portfolio
│   ├── postgres/              # Shared PostgreSQL clusters
│   ├── rmfakecloud/           # reMarkable cloud replacement
│   ├── smb-csi-driver/        # SMB storage driver
│   ├── synology-csi-driver/   # Synology NAS storage driver
│   ├── tetragon/              # Runtime security observability
│   ├── vaultwarden/           # Password manager
│   └── wol-proxy/             # Wake-on-LAN proxy for the GPU/desktop node
├── networking/                 # Networking configurations
│   ├── kustomization.yaml
│   ├── cilium-lb-ipam/        # IP pools and L2 announcements
│   ├── cilium-network-policies/ # Network segmentation (home + internet)
│   ├── gateways/              # Home gateway definitions
│   │   └── home/              #   *.home.timosur.com (HTTPS, LAN only)
│   └── httproutes/            # HTTPRoute definitions
│       └── home/              #   LAN-only service routes
├── docs/                       # Docs (e.g. dark-factory-onboarding.md)
│   ├── adr/                   # Architecture decision records
│   ├── plans/                 # Plans
│   ├── runbooks/              # Operational runbooks (Pangolin migration)
│   └── specs/                 # Design specs
├── infrastructure/             # Terraform (Hetzner VM for self-hosted Pangolin; installed by ansible/roles/pangolin)
├── images/                     # Container images (dev-sandbox)
├── openspec/                   # OpenSpec specs and change records
├── product/                    # Product glossary (GLOSSARY.md)
├── scripts/                    # Utility scripts
├── models.yaml                 # Model definitions
├── renovate.json               # Renovate Bot configuration
├── AGENTS.md                   # Agent guidance (commit conventions)
└── TODO.md
```

## Deployment Flow

### 1. Infrastructure Provisioning

The cluster is provisioned on local hardware using Ansible:

```bash
cd ansible
ansible-playbook -i inventory.yml playbooks/k3s-cluster.yml
ansible-playbook -i inventory.yml playbooks/argocd-gitops-setup.yml
```

### 2. GitOps Bootstrap

```bash
# Apply root ArgoCD application (App of Apps pattern)
kubectl apply -f apps/root.yaml
```

The root application will automatically deploy all other applications defined in `apps/_argocd/`.

### ArgoCD self-management and upgrades

ArgoCD manages its own installation through `apps/_argocd/argocd-app.yaml`.
The upstream release and local configuration are pinned in
`apps/argocd/kustomization.yml`. Renovate opens a reviewable PR for version
updates; after a PR is merged, ArgoCD automatically syncs the updated overlay.
Review and merge minor-version upgrades in order, reading each upstream upgrade
guide and backing up ArgoCD before merging. Renovate proposes separate minor
versions, but reviewers must ensure that no minor version is skipped.
Automatic pruning is disabled for this application to protect its CRDs and
other resources; review and remove obsolete resources separately when needed.

Ansible bootstraps the same overlay only when both the ArgoCD server deployment
and self-management Application are absent. Normal reruns do not overwrite a
self-managed installation. For recovery, `-e argocd_bootstrap_force=true`
explicitly reapplies the overlay using server-side apply with ArgoCD's
`argocd-controller` field manager and takes ownership of conflicting fields.
The overlay requires the `argocd` namespace and pins workloads to `homelab-amd`.

Older bootstraps used other field managers, including `argocd-bootstrap` and
update-based Ansible managers. Matching values can remain shared with those
managers even after ArgoCD syncs, preventing later field removals from taking
effect. For existing installations, inspect `metadata.managedFields`, back up
the affected objects, and carefully relinquish obsolete ownership before
depending on field removal. Do not remove entries belonging to active
controllers or clear all managed fields indiscriminately.

### 3. Access ArgoCD

```bash
# Port forward to ArgoCD
kubectl port-forward svc/argocd-server -n argocd 8080:443

# Get admin password
kubectl -n argocd get secret argocd-initial-admin-secret -o jsonpath="{.data.password}" | base64 -d
```

### 4. Monitor Deployment

```bash
# Watch applications
kubectl get applications -n argocd -w

# Check application status
kubectl get httproutes,gateways,certificates -A

# Monitor cluster health
kubectl get nodes -o wide
kubectl get pods -A
```

## Applications

The homelab runs several applications managed through ArgoCD:

### Infrastructure Applications

- **envoy-gateway**: Ingress controller for home traffic (Helm chart)
- **pangolin-newt**: Tunnel and route reconciliation for internet services
- **cert-manager**: Automatic TLS certificate management with Let's Encrypt (DNS-01 via Cloudflare)
- **cloudnative-pg**: PostgreSQL operator for database management
- **external-secrets**: Secure secrets management from Azure Key Vault
- **smb-csi-driver**: SMB storage driver for NAS/storage box access
- **synology-csi-driver**: Synology NAS iSCSI storage driver
- **nfs-csi-driver**: NFS storage driver for Dark Factory workspaces
- **argocd**: Self-managed ArgoCD installation
- **agentgateway**: LLM/MCP gateway (MCP endpoints require authentication)
- **crossplane**: Provisions per-application databases (`appdb`)
- **monitoring, tetragon, trivy-operator, kured**: Observability, runtime security, vulnerability scanning, node reboots
- **authentik, vaultwarden**: Identity and password management
- **postgres**: Shared CloudNativePG clusters (e.g. `central-postgres`)
- **dark-factory, dark-factory-prerequisites, dark-factory-wake, dark-factory-sync, wol-proxy**: Dark Factory (see below)
- **agent-sandbox**: Agent sandbox controller

### Dark Factory

Dark Factory runs autonomous agent workspaces in Kata sandboxes. `wol-proxy`
([timosur/wakeonlan-proxy](https://github.com/timosur/wakeonlan-proxy)) wakes the desktop and GPU workers on demand and enforces workspace
ownership and admission; `dark-factory-wake` provides the admission webhooks and
the power interlock for automatic sleep. The `dark-factory`, `dark-factory-prerequisites`
and `dark-factory-wake` ArgoCD apps (as well as `agent-sandbox`) require manual sync;
`wol-proxy` and `dark-factory-sync` auto-sync. Sandbox admission and the
power interlock are enabled in `apps/wol-proxy/configmap.yaml`; `wol-proxy` wakes and sleeps the
desktop and GPU workers (`homelab-amd-desktop`, `homelab-gpu`) as a pool. See
[docs/dark-factory-onboarding.md](docs/dark-factory-onboarding.md) before syncing.

Up to 8 sandboxes run concurrently, of which 2 can be chats (`apps/dark-factory/values.yaml`).

### Development sandboxes

Personal development sandboxes are plain-SSH Kata sandboxes, one per worker node, reached through
wol-proxy's wake-on-connect SSH ports on the home LAN. See
[apps/dev-sandbox/README.md](apps/dev-sandbox/README.md).

### User Applications

| Application | Description | URL |
|---|---|---|
| **atuin** | Shell history sync | `atuin.home.timosur.com` |
| **bike-weather** | Bike weather app | `bike-weather.com` |
| **cratekeeper** | Cratekeeper landing page | `cratekeeper.eu` |
| **garden** | Garden management and planning | `garden.home.timosur.com` |
| **givgroov** | Music sharing platform | `givgroov.de` |
| **grafana** | Dashboards (monitoring) | `grafana.home.timosur.com` |
| **home-assistant** | Home automation | `ha.home.timosur.com` |
| **house-builder** | House builder app | `house.home.timosur.com` |
| **mealie** | Recipe management and meal planning | `mealie.timosur.com` |
| **navidrome** | Music streaming from the NAS library (authentik SSO) | `navidrome.home.timosur.com` |
| **open-webui** | Modern interface for LLMs | `ai.timosur.com` |
| **paperless** | Document management system | `docs.timosur.com` |
| **penpot** | Design and prototyping | `penpot.home.timosur.com` |
| **pi-hole** | DNS-level ad blocking | `pihole.home.timosur.com` |
| **portfolio** | Personal portfolio website | `timosur.com` |
| **rmfakecloud** | Self-hosted reMarkable cloud | `rmfakecloud.home.timosur.com` |
| **vaultwarden** | Password manager | `vault.home.timosur.com` |

## Networking

The home gateway handles LAN traffic. Pangolin exposes internet services through Newt;
public routes are configured in `apps/pangolin-newt/routes.json`. The reconciler also
removes them: deleting a route from `routes.json` deletes its Pangolin resource on the next run.
Only resources whose name starts with `Kubernetes ` are managed; others are never touched, and
pruning is blocked if it would delete more than 3 or more than 50% of managed resources.

Reconciler operations (`apps/pangolin-newt/reconcile.py`):

- `--dry-run` or `PANGOLIN_DRY_RUN=1` logs intended creates, updates and deletes and calls no
  mutating endpoint.
- `PRUNE_MAX_DELETES` (default 3) and `PRUNE_MAX_SHARE` (default 0.5) cap pruning. Pruning is also
  skipped when `routes.json` has no routes. A tripped guard, or an invalid limit, fails the Job
  (exit 1), so it is retried (`backoffLimit: 2`) and then shows as failed until `routes.json` or
  the limits change.
- One-off runs with overrides. `kubectl create job --from=cronjob/...` starts a real, mutating
  run immediately and a Job's pod template is immutable, so render the Job first, inject the env,
  then create it:

  ```sh
  # dry run: logs intended changes, mutates nothing
  kubectl -n newt create job pangolin-dry-run --from=cronjob/pangolin-routes --dry-run=client -o json \
    | jq '.spec.template.spec.containers[0].env += [{"name":"PANGOLIN_DRY_RUN","value":"1"}]' \
    | kubectl create -f -
  kubectl -n newt logs job/pangolin-dry-run
  kubectl -n newt delete job pangolin-dry-run
  ```

  Intentional bulk removal: run the dry run above first, then repeat with the limits raised and
  without `PANGOLIN_DRY_RUN`, and delete the Job afterwards:

  ```sh
  kubectl -n newt create job pangolin-bulk-prune --from=cronjob/pangolin-routes --dry-run=client -o json \
    | jq '.spec.template.spec.containers[0].env += [{"name":"PRUNE_MAX_DELETES","value":"10"},{"name":"PRUNE_MAX_SHARE","value":"1"}]' \
    | kubectl create -f -
  ```
- The reconciler owns all targets of the resources it manages. A target on the configured site is
  updated in place; if there is none, a new one is created. Other targets are deleted afterwards.

| Exposure | IP | Protocol | Domain | Purpose |
|---|---|---|---|---|
| Home gateway | `192.168.2.100` | HTTPS | `*.home.timosur.com` | LAN-only services |
| Pangolin | — | HTTPS | Configured public domains | Internet services |

- **Load Balancer**: Cilium LB IPAM with L2 announcements
- **DNS**: Pi-hole for local names; configure public domains for Pangolin
- **TLS**: cert-manager for the home gateway; Pangolin for public routes
- **Network Policies**: Cilium-based policies enforce LAN/internet segmentation

## Key Features

- **GitOps Workflow**: All changes deployed via Git commits
- **Home/Internet Segmentation**: Home gateway and Pangolin with Cilium network policies
- **Automated TLS**: Home gateway certificates provisioned and renewed via DNS-01
- **Security**: Network policies and secret management via Azure Key Vault
- **Automated Updates**: Renovate Bot keeps container images and Helm charts up to date
- **Observability**: Hubble UI for network observability

## Useful Commands

### Cluster Management

```bash
# Get cluster status
kubectl get nodes -o wide
kubectl get pods -A

# Check ArgoCD applications
kubectl get applications -n argocd
kubectl describe application <app-name> -n argocd

# View application logs
kubectl logs -f deployment/<app-name> -n <namespace>

# Port forward for local access
kubectl port-forward svc/<service-name> -n <namespace> <local-port>:<service-port>
```

### Certificate Management

```bash
# Check certificates
kubectl get certificates -A
kubectl get certificaterequests -A

# Check cert-manager logs
kubectl logs -f deployment/cert-manager -n cert-manager
```

### Network Troubleshooting

```bash
# Check gateways and routes
kubectl get gateways -A
kubectl get httproutes -A

# Check Cilium status
kubectl exec -n kube-system ds/cilium -- cilium status

# View Hubble flows
kubectl exec -n kube-system ds/cilium -- hubble observe

# Check LoadBalancer IPs
kubectl get svc -A | grep LoadBalancer
```

### Database Management

```bash
# Check PostgreSQL clusters
kubectl get clusters.postgresql.cnpg.io -A

# Connect to database
kubectl exec -it <postgresql-pod> -n <namespace> -- psql
```

## Troubleshooting

Common issues and solutions:

1. **Application not accessible**: Check HTTPRoute, Gateway, and Certificate status
2. **Certificate issues**: Verify cert-manager logs and ACME challenge records
3. **Database connection errors**: Check PostgreSQL cluster status and credentials
4. **ArgoCD sync failures**: Review application events and resource conflicts
5. **Network connectivity**: Use Cilium connectivity tests and Hubble observability

Renovate Bot is configured in `renovate.json`. Agents should follow [AGENTS.md](AGENTS.md) for commits.

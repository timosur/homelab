# pangolin

Installs the self-hosted [Pangolin](https://github.com/fosrl/pangolin) stack (Pangolin + Gerbil + Traefik) with
Docker Compose on the Hetzner VM from `infrastructure/pangolin` (Debian 13, Docker and the compose plugin
installed by its cloud-init). Community Edition with SQLite; the PostgreSQL, Redis and Enterprise variants of
the upstream installer are not supported.

The templates mirror the upstream installer files `install/config/{docker-compose.yml,config.yml,traefik/*.yml}`
of `fosrl/pangolin` tag `1.28.3` (commit `3c07287f6c4e83177189ea9ff51facbaaf11220e`); each template header cites it.
Besides upstream, the role renders the Integration API routers that `apps/pangolin-newt/reconcile.py` uses
(`api.pangolin.timosur.com/v1`).

The full migration from the existing server is in
[`docs/runbooks/pangolin-hetzner-migration.md`](../../../docs/runbooks/pangolin-hetzner-migration.md).

## Usage

Run the playbook from `ansible/` (see its header for the full sequence):

```bash
ansible-galaxy collection install -r requirements.yml
export PANGOLIN_HOST=$(terraform -chdir=../infrastructure/pangolin output -raw ipv4_address)
ansible-playbook playbooks/pangolin.yml --check --diff   # preview
ansible-playbook playbooks/pangolin.yml
```

Requirements: the `community.docker` collection (`ansible/requirements.yml`, for `docker_compose_v2`) and
a controller with `az login` (the playbook reads Key Vault). Debian 13 ships Python 3.13 on the target; use an
`ansible-core` that supports it (2.18 or newer).

## Variables

| Variable | Default | Purpose |
| --- | --- | --- |
| `pangolin_dir` | `/opt/pangolin` | Compose project directory on the VM |
| `pangolin_version` | `1.28.3` | `fosrl/pangolin` image tag |
| `pangolin_gerbil_version` | `1.6.1` | `fosrl/gerbil` image tag |
| `pangolin_traefik_version` | `v3.7.20` | `traefik` image tag (the one upstream pins) |
| `pangolin_badger_version` | `v1.8.0` | `fosrl/badger` Traefik plugin version |
| `pangolin_base_domain` | `timosur.com` | `domains.domain1.base_domain` |
| `pangolin_dashboard_url` | `https://app.pangolin.timosur.com` | Dashboard URL, Traefik host, CORS origin |
| `pangolin_gerbil_base_endpoint` | dashboard host | `gerbil.base_endpoint`, the WireGuard endpoint handed to Newt |
| `pangolin_integration_api_host` | `api.pangolin.timosur.com` | Integration API host; `""` disables it |
| `pangolin_server_secret` | none, **required** | `server.secret` |
| `pangolin_letsencrypt_email` | none, **required** | ACME account email |
| `pangolin_traefik_config_token` | `""` | Optional bearer token for `/traefik-config` |
| `pangolin_log_level`, `pangolin_anonymous_usage` | `info`, `true` | `app:` settings (upstream defaults) |
| `pangolin_flags` | upstream flags | `flags:` section |
| `pangolin_config_extra` | `{}` | Extra top-level `config.yml` sections, e.g. `email:` |
| `pangolin_restore_archive` | `""` | Controller path of a tar.gz of the old `config/` directory |
| `pangolin_restore_include` | `config/db`, `config/letsencrypt`, `config/key` | Archive members to restore |

`pangolin_gerbil_base_endpoint` defaults to the dashboard host, as upstream does. Existing Newt sites are enrolled
against `app.pangolin.timosur.com`, so this keeps them working after DNS moves to the new VM without re-enrollment.

## Secrets

`pangolin_server_secret` and `pangolin_letsencrypt_email` have no defaults; the role asserts they are set.
`playbooks/pangolin.yml` reads them from Key Vault `homelab-timosur` (`pangolin-server-secret`,
`pangolin-letsencrypt-email`) with `az keyvault secret show` on the controller. Override either with
`-e pangolin_server_secret=...`. Nothing secret is stored in the repo.

`server.secret` is the key Pangolin uses to encrypt secrets it must read back later (OIDC client secrets, provider
API keys, target auth tokens, stored certificate keys, the organization SSH CA key; see `docs/database.md` and
`server/lib/{certificates,sshCA}.ts` upstream). When migrating data it must be the old server's value, otherwise
that data cannot be decrypted. Tasks that render it use `no_log: true`, so the `config.yml` diff is not shown in `--diff`.

## Restore behaviour

With `pangolin_restore_archive` set and `<pangolin_dir>/config/db/db.sqlite` absent, the role stops the stack
(if present), extracts `pangolin_restore_include` from the archive into `<pangolin_dir>/config`, then continues.
The restore is one-time: once `db.sqlite` exists it is skipped, so passing the variable again is harmless and
never overwrites a live database. `config.yml` and `traefik/` are never restored; they come from the templates,
so diff the old files against the templated ones first (`pangolin_config_extra`, `pangolin_flags` and the
domain variables cover typical differences). `acme.json` and the Gerbil `key` are forced to mode `0600`.

Pangolin creates `db.sqlite` when it first starts, so after a dry install the restore is skipped; stop the stack
and remove `<pangolin_dir>/config/db` first (the runbook has the exact commands).

## Handlers and check mode

Config files are bind mounts, so the role restarts the stack when a template changes and the stack was not just
created. In check mode on a VM without a compose project the stack tasks are skipped.

## Renovate

The compose template is Jinja, so Renovate's docker-compose manager does not read it. The version defaults carry
`# renovate: datasource=... depName=...` comments that a custom regex manager in `renovate.json` tracks, with
automerge off (Pangolin migrations are forward-only). Review the upstream release notes before merging.

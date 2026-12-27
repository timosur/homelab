-- Projects and MCP servers of Dark Factory, owned by Git: edit the lists below and push. sync.sh
-- runs this after the personas. Same effect as the UI, without audit entries.
SET search_path TO dark_factory;
BEGIN;

-- Projects. Each builds its sandbox image from `.dark-factory/Containerfile` of its repository.
-- Git owns name, repository, base branch and forge credential; everything else (push policy,
-- skills, webhooks) stays in the UI. The key never changes (task keys and branches derive from it).
-- The sync starts a project's first build; after a Containerfile change, start the next one with
-- "Build image" in the UI.
CREATE TEMP TABLE want_projects (
    key text PRIMARY KEY, name text NOT NULL, repo_url text NOT NULL, base_branch text NOT NULL,
    forge_credential text NOT NULL
) ON COMMIT DROP;
INSERT INTO want_projects VALUES
    ('HOME',  'homelab',       'https://github.com/timosur/homelab',       'main', 'github-token'),
    ('BIKE',  'bike-weather',  'https://github.com/timosur/bike-weather',  'main', 'github-token'),
    ('GENRE', 'genre-sorter',  'https://github.com/timosur/genre-sorter',  'main', 'github-token'),
    ('VINYL', 'vinyl-manager', 'https://github.com/timosur/vinyl-manager', 'main', 'github-token'),
    ('DOT',   'dotfiles',      'https://github.com/timosur/dotfiles',      'main', 'github-token'),
    ('CRATE', 'cratekeeper',   'https://github.com/timosur/cratekeeper',   'main', 'github-token');

-- Hosts a project's runs may reach on top of the instance rules (package registries the image
-- cannot preload, as the build context is only `.dark-factory/`). Git only adds rules.
CREATE TEMP TABLE want_egress (project text, host text, port int, PRIMARY KEY (project, host, port)) ON COMMIT DROP;
INSERT INTO want_egress VALUES
    ('BIKE',  'registry.npmjs.org', 443),
    ('VINYL', 'registry.npmjs.org', 443),
    ('GENRE', 'registry.npmjs.org', 443),
    ('GENRE', 'index.crates.io',    443),
    ('GENRE', 'static.crates.io',   443),
    ('CRATE', 'registry.npmjs.org', 443);

DO $$
DECLARE bad text;
BEGIN
    SELECT string_agg(p.key || ' -> ' || p.forge_credential, ', ') INTO bad FROM want_projects p
    LEFT JOIN credential_refs c ON c.name = p.forge_credential
    WHERE c.id IS NULL OR c.id IN (SELECT credential_ref_id FROM mcp_servers);
    IF bad IS NOT NULL THEN RAISE EXCEPTION 'forge credential missing or used by an MCP server: %', bad; END IF;

    SELECT string_agg(project, ', ') INTO bad FROM want_egress
    WHERE project NOT IN (SELECT key FROM want_projects);
    IF bad IS NOT NULL THEN RAISE EXCEPTION 'egress rules for unknown projects: %', bad; END IF;
END $$;

INSERT INTO projects (id, key, name, repo_url, base_branch, image, image_source, forge_credential_id)
SELECT encode(set_bit(set_bit(overlay(uuid_send(gen_random_uuid())
           placing substring(int8send(floor(extract(epoch FROM clock_timestamp()) * 1000)::bigint) FROM 3)
           FROM 1 FOR 6), 52, 1), 53, 1), 'hex')::uuid,
       p.key, p.name, p.repo_url, p.base_branch, NULL, 'build', c.id
FROM want_projects p JOIN credential_refs c ON c.name = p.forge_credential
ON CONFLICT (key) DO UPDATE SET
    name = EXCLUDED.name,
    repo_url = EXCLUDED.repo_url,
    base_branch = EXCLUDED.base_branch,
    image = NULL,
    image_source = 'build',
    forge_credential_id = EXCLUDED.forge_credential_id,
    updated_at = now()
WHERE (projects.name, projects.repo_url, projects.base_branch, projects.image,
       projects.image_source, projects.forge_credential_id)
      IS DISTINCT FROM
      (EXCLUDED.name, EXCLUDED.repo_url, EXCLUDED.base_branch, NULL, 'build',
       EXCLUDED.forge_credential_id);

-- First build of a project that has none (cancelled ones do not count), as saving "Build from
-- repository" in the UI does. The notification wakes the control plane's build worker.
WITH started AS (
    INSERT INTO image_builds (id, project_id, number, created_by)
    SELECT encode(set_bit(set_bit(overlay(uuid_send(gen_random_uuid())
               placing substring(int8send(floor(extract(epoch FROM clock_timestamp()) * 1000)::bigint) FROM 3)
               FROM 1 FOR 6), 52, 1), 53, 1), 'hex')::uuid,
           p.id,
           (SELECT COALESCE(MAX(number), 0) + 1 FROM image_builds b WHERE b.project_id = p.id),
           'dark-factory-sync'
    FROM projects p
    WHERE p.key IN (SELECT key FROM want_projects)
      AND NOT EXISTS (SELECT 1 FROM image_builds b WHERE b.project_id = p.id AND b.state <> 'cancelled')
    RETURNING id
)
SELECT pg_notify('image_build_changed', json_build_object('build_id', id)::text) FROM started;

INSERT INTO egress_allowlist (id, scope, project_id, kind, host, port)
SELECT encode(set_bit(set_bit(overlay(uuid_send(gen_random_uuid())
           placing substring(int8send(floor(extract(epoch FROM clock_timestamp()) * 1000)::bigint) FROM 3)
           FROM 1 FOR 6), 52, 1), 53, 1), 'hex')::uuid,
       'project', p.id, 'http-host', e.host, e.port
FROM want_egress e JOIN projects p ON p.key = e.project
WHERE NOT EXISTS (
    SELECT 1 FROM egress_allowlist a
    WHERE a.scope = 'project' AND a.project_id = p.id AND a.kind = 'http-host'
      AND a.host = e.host AND a.port = e.port);

-- Token credential references: a key of a Secret in the dark-factory namespace. An MCP server
-- needs its own reference; it may not share the one of a model provider or a project's forge.
CREATE TEMP TABLE want_credentials (name text PRIMARY KEY, secret_ref text NOT NULL) ON COMMIT DROP;
INSERT INTO want_credentials VALUES
    ('agentgateway-mcp', 'k8s://dark-factory-agentgateway/token');

-- Servers, all with Bearer auth. Agents see their tools as `<name>__<tool>`; never rename one.
-- private_network: the URL resolves to a LAN address (the gateway refuses those otherwise).
CREATE TEMP TABLE want_servers (
    name text PRIMARY KEY, url text NOT NULL, credential text NOT NULL, private_network boolean NOT NULL
) ON COMMIT DROP;
INSERT INTO want_servers VALUES
    ('agentgateway', 'https://mcp.ai.home.timosur.com/mcp', 'agentgateway-mcp', true);

-- Enablement per project key. Git only adds: disable a server in the UI after removing it here.
CREATE TEMP TABLE want_enabled (project text, server text, PRIMARY KEY (project, server)) ON COMMIT DROP;
INSERT INTO want_enabled VALUES
    ('HOME', 'agentgateway'),
    ('BIKE', 'agentgateway'),
    ('GENRE', 'agentgateway'),
    ('VINYL', 'agentgateway'),
    ('DOT', 'agentgateway'),
    ('CRATE', 'agentgateway');

-- Typos fail the sync instead of doing nothing.
DO $$
DECLARE bad text;
BEGIN
    SELECT string_agg(s.name || ' -> ' || s.credential, ', ') INTO bad FROM want_servers s
    WHERE s.credential NOT IN (SELECT name FROM want_credentials);
    IF bad IS NOT NULL THEN RAISE EXCEPTION 'servers with a credential not in want_credentials: %', bad; END IF;

    SELECT string_agg(e.project || '/' || e.server, ', ') INTO bad FROM want_enabled e
    WHERE e.project NOT IN (SELECT key FROM projects) OR e.server NOT IN (SELECT name FROM want_servers);
    IF bad IS NOT NULL THEN RAISE EXCEPTION 'unknown project or server in want_enabled: %', bad; END IF;
END $$;

-- Dark Factory uses UUIDv7 ids; PostgreSQL 17 has no uuidv7() (same expression as upsert.sql).
INSERT INTO credential_refs (id, name, secret_ref, kind)
SELECT encode(set_bit(set_bit(overlay(uuid_send(gen_random_uuid())
           placing substring(int8send(floor(extract(epoch FROM clock_timestamp()) * 1000)::bigint) FROM 3)
           FROM 1 FOR 6), 52, 1), 53, 1), 'hex')::uuid,
       name, secret_ref, 'token'
FROM want_credentials
ON CONFLICT (name) DO UPDATE SET secret_ref = EXCLUDED.secret_ref, updated_at = now()
WHERE credential_refs.kind = 'token' AND credential_refs.secret_ref IS DISTINCT FROM EXCLUDED.secret_ref;

-- Upstream refuses a reference that a model provider or a project's forge already uses.
DO $$
DECLARE bad text;
BEGIN
    SELECT string_agg(DISTINCT c.name, ', ') INTO bad FROM want_credentials w
    JOIN credential_refs c ON c.name = w.name
    WHERE c.kind <> 'token'
       OR c.id IN (SELECT credential_ref_id FROM model_providers)
       OR c.id IN (SELECT forge_credential_id FROM projects WHERE forge_credential_id IS NOT NULL);
    IF bad IS NOT NULL THEN RAISE EXCEPTION 'credential references not usable by an MCP server: %', bad; END IF;
END $$;

-- config_version makes the gateways end their open upstream sessions; bump it only on a change.
-- Servers created in the UI with OAuth (owns_credential) are left alone.
INSERT INTO mcp_servers (id, name, url, credential_ref_id, credential_scheme, private_network)
SELECT encode(set_bit(set_bit(overlay(uuid_send(gen_random_uuid())
           placing substring(int8send(floor(extract(epoch FROM clock_timestamp()) * 1000)::bigint) FROM 3)
           FROM 1 FOR 6), 52, 1), 53, 1), 'hex')::uuid,
       s.name, s.url, c.id, 'bearer', s.private_network
FROM want_servers s JOIN credential_refs c ON c.name = s.credential
ON CONFLICT (name) DO UPDATE SET
    url = EXCLUDED.url,
    credential_ref_id = EXCLUDED.credential_ref_id,
    credential_scheme = 'bearer',
    credential_header = NULL,
    credential_prefix = NULL,
    credential_query_param = NULL,
    private_network = EXCLUDED.private_network,
    config_version = mcp_servers.config_version + 1,
    updated_at = now()
WHERE NOT mcp_servers.owns_credential
  AND (mcp_servers.url, mcp_servers.credential_ref_id, mcp_servers.credential_scheme,
       mcp_servers.credential_header, mcp_servers.credential_prefix,
       mcp_servers.credential_query_param, mcp_servers.private_network)
      IS DISTINCT FROM
      (EXCLUDED.url, EXCLUDED.credential_ref_id, 'bearer', NULL, NULL, NULL, EXCLUDED.private_network);

INSERT INTO project_mcp_servers (project_id, server_id)
SELECT p.id, s.id FROM want_enabled e
JOIN projects p ON p.key = e.project
JOIN mcp_servers s ON s.name = e.server
ON CONFLICT DO NOTHING;

-- What the UI does after every change: gateways reload their policy (delivered on commit).
SELECT pg_notify('egress_policy', '{}');

COMMIT;

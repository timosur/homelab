# Dark Factory sync

Version-controlled Dark Factory personas, modelled on the pi subagent workflow
(orchestrator + explorer / implementer / reviewer / QA).

Dark Factory has no CRD or API for personas; they live only in its database. The
`dark-factory-sync` ArgoCD application therefore renders each file in `personas/` into a
ConfigMap and runs a `PostSync` Job that upserts them into the database by handle. A change to a
persona file changes the ConfigMap hash, which makes the auto-synced application run the Job again.

- Personas defined here are owned by Git: UI edits are overwritten on the next sync (the commit
  email only when the file sets `commit_email`; signing keys are never touched).
- Personas not defined here (created in the UI) are left alone.
- Removing a file does not delete the persona, since tasks reference it. Delete it in the UI.
- A missing model is registered on the provider. The provider and the model's wire API must exist.
- `context` and `max_output` (together) set the model's token limits on the provider; without
  them existing limits are kept.
- The Job writes directly to the Dark Factory schema with the owner role. Upstream is pre-MVP;
  check `upsert.sql` against the `personas` table after every Dark Factory upgrade.

## Projects and MCP servers

`config.sql` holds, as lists at the top of the file: projects, their extra egress rules, MCP servers
with their token credential references, and which projects enable which server. The same Job
applies it after the personas and notifies the control plane and gateways, like a save in the UI
(no audit entries).

- Every project builds its sandbox image from `.dark-factory/Containerfile` in its repository. The
  sync starts a project's first build; after a Containerfile change, use **Build image** in the UI.
- Git owns a listed project's name, repository, base branch and forge credential; everything else
  stays in the UI. Egress rules and MCP enablements are only added, never removed.
- MCP servers created in the UI with OAuth are left alone.

## File format

```markdown
---
name: Reviewer                  # display name
handle: reviewer                # optional, default: slug of name (unique, [a-z0-9-], max 39)
commit_email: reviewer@example  # optional; default <handle>@dark-factory.localhost for new
                                # personas, existing ones keep theirs
description: At most 500 characters; agents read it through list_personas.
harness: claude-code            # or opencode, mistral-vibe
provider: Claude subscription (claude-token)
model: claude-opus-5-5
wire_api: anthropic-messages    # optional, default anthropic-messages
context: 262144                 # optional, with max_output
max_output: 65536               # optional, with context
prompt_from: explorer.md        # optional: reuse the body of another persona file
---
System prompt …
```

Add new files to `configMapGenerator` in `kustomization.yaml`.

## Models

Planning and review run on Claude, implementation on Mistral Vibe (provider `Mistral Vibe`, kind
`mistral`, Vibe CLI key from Key Vault `dark-factory-mistral-vibe-key`, created once by hand like the
other providers); exploration and QA run on Platform Lab Qwen 4
(provider `agentgateway`, created in the UI) through OpenCode. The Implementer left Qwen on
2026-12-30 because of very long reasoning and slow uncached prompts.

| Persona | Model |
| --- | --- |
| Orchestrator | `claude-opus-5-5` |
| Reviewer | `claude-opus-5-5` |
| Implementer | `mistral-large-4` (Mistral Vibe) |
| Explorer, QA | `platform-lab-qwen4-35b-a3b-oq4e-mac-studio01` |

Explorer and QA are pinned to the Mac Studio: `platform-lab-qwen4` also routes to the slower Spark, where
a run loses its prompt cache. The Macs accept at most 196,608 tokens of context. While the Mac Studio is
off, both fail; switch them back to `platform-lab-qwen4` then.

The Orchestrator's prompt holds the flow of each project (which subtasks, which checks).

### When the Claude subscription is at its limit

`scripts/dark-factory-claude.sh foundry` moves Orchestrator and Reviewer to the provider
`Azure Foundry` (pay per token, models `claude-opus-5-5-factory`);
`scripts/dark-factory-claude.sh subscription` moves them back. The script commits and pushes. A
provider switch ends the active runs of these personas: send them "Continue" afterwards.

The provider `Azure Foundry` was created once in the database: Anthropic Messages to the homelab
agentgateway (`https://inference.ai.home.timosur.com`, scheme `bearer`, credential `agentgateway`).
The agentgateway route `claude-foundry` forwards models named `*-factory` to Foundry
(`scripts/agentgateway-foundry-route.sh`, applied by hand because the Foundry resource name stays
out of this public repository; key `dark-factory-foundry-api-key` in Key Vault). Dark Factory cannot
call Foundry directly: its gateway sends request bodies without `Content-Length`, which Foundry
rejects with `400 no_content_length_header`.

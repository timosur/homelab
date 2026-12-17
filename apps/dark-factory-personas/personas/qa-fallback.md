---
name: QA (fallback)
description: Fallback for QA on Platform Lab via agentgateway (Qwen 4, any Platform Lab host). Use only while the Claude subscription is at its usage limit. Independently verifies an implementation with proportionate checks and reports exact commands and outcomes. Never changes source files.
harness: opencode
provider: agentgateway
model: platform-lab-qwen4
wire_api: openai-chat
context: 262144
max_output: 65536
prompt_from: qa.md
---

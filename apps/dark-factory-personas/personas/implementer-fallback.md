---
name: Implementer (fallback)
description: Fallback for Implementer on Platform Lab via agentgateway (Qwen 4 on Spark 01). Use only while the Claude subscription is at its usage limit. Implements one approved, scoped change on its task branch, runs the relevant checks and opens a pull request. Does not delegate.
harness: opencode
provider: agentgateway
model: platform-lab-qwen4-35b-a3b-q8-spark01
wire_api: openai-chat
context: 262144
max_output: 65536
prompt_from: implementer.md
---

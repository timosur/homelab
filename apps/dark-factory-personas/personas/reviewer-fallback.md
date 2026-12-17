---
name: Reviewer (fallback)
description: Fallback for Reviewer on Platform Lab via agentgateway (Qwen 4 on Spark 01). Use only while the Claude subscription is at its usage limit. Independent read-only review of an implementation for correctness, regressions, security and missing tests. Never changes files.
harness: opencode
provider: agentgateway
model: platform-lab-qwen4-35b-a3b-q8-spark01
wire_api: openai-chat
context: 262144
max_output: 65536
prompt_from: reviewer.md
---

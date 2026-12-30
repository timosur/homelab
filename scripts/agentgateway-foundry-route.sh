#!/bin/sh
# Applies the agentgateway route `claude-foundry`: Claude models named `*-factory` go to the
# Azure AI Foundry resource (Anthropic Messages, key from agentgateway-foundry-secret). The resource
# name comes from the rbw entry `AzureFoundry` and is kept out of this public repository, so the
# route is applied by hand instead of by ArgoCD. Run it again after the cluster is rebuilt.
# Dark Factory reaches Foundry through this route: its own gateway sends no Content-Length, which
# Foundry requires (provider "Azure Foundry", scripts/dark-factory-claude.sh).
set -eu
resource="$(rbw get --raw AzureFoundry | jq -r '.data.username')"
case "$resource" in ''|*[!a-z0-9-]*) echo "unexpected resource name in rbw AzureFoundry" >&2; exit 1 ;; esac

kubectl apply -f - <<EOF
apiVersion: agentgateway.dev/v1alpha1
kind: AgentgatewayModel
metadata:
  name: claude-foundry
  namespace: agentgateway-system
spec:
  parentRefs:
    - group: gateway.networking.k8s.io
      kind: Gateway
      name: agentgateway-proxy
      sectionName: https
  match:
    model: "*-factory"
  provider: Anthropic
  baseURL: https://$resource.services.ai.azure.com/anthropic/v1
  policies:
    auth:
      secretRef:
        name: agentgateway-foundry-secret
EOF

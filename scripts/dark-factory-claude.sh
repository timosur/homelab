#!/bin/sh
# Switches the Claude personas of Dark Factory between the Claude subscription and Azure Foundry
# (pay per token), then commits and pushes; ArgoCD syncs them within a minute.
#   scripts/dark-factory-claude.sh foundry        # the subscription is at its usage limit
#   scripts/dark-factory-claude.sh subscription   # back, once the limit has reset
# A provider switch ends the active runs of these personas: send them "Continue" afterwards.
# Foundry has no Opus 5.6, so the Reviewer runs on Opus 5.5 there.
set -eu
cd "$(dirname "$0")/../apps/dark-factory-sync/personas"

case "${1-}" in
  foundry) provider='Azure Foundry'; suffix='-factory' ;;
  subscription) provider='Claude subscription (claude-token)'; suffix='' ;;
  *) echo "usage: $0 foundry|subscription" >&2; exit 2 ;;
esac

set_persona() { # file, model on the subscription
  model="$2$suffix"
  [ "$1" = reviewer.md ] && [ -n "$suffix" ] && model="claude-opus-5-5$suffix"
  sed -i.bak -e "s/^provider: .*/provider: $provider/" -e "s/^model: .*/model: $model/" "$1"
  rm "$1.bak"
}
set_persona orchestrator.md claude-opus-5-5
set_persona implementer.md claude-sonnet-5-5
set_persona reviewer.md claude-opus-5-6

if git diff --quiet -- .; then echo "already on $1"; exit 0; fi
git commit -q -m "chore(dark-factory): run the Claude personas on $1" -- orchestrator.md implementer.md reviewer.md
git push -q origin HEAD
echo "switched to $1; ArgoCD syncs the personas within a minute"

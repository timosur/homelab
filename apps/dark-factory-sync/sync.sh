#!/bin/sh
# Upserts every persona file (Markdown with YAML-like front matter) into the Dark Factory database.
# Personas are matched by handle (default: a slug of name, as Dark Factory derives it). Personas removed from Git are left in the database: tasks
# reference them, so delete them in the UI if needed.
set -eu

field() {
  awk -v key="$1" '
    NR == 1 && $0 == "---" { inside = 1; next }
    inside && $0 == "---" { exit }
    inside {
      i = index($0, ":")
      if (i > 0 && substr($0, 1, i - 1) == key) {
        value = substr($0, i + 1)
        sub(/^[ \t]+/, "", value)
        print value
      }
    }' "$2"
}

body() {
  awk 'NR == 1 && $0 == "---" { fm = 1; next } fm == 1 && $0 == "---" { fm = 2; next } fm == 2' "$1"
}

count=0
for file in /personas/*.md; do
  name="$(field name "$file")"
  handle="$(field handle "$file")"
  if [ -z "$handle" ]; then
    # Same slug rule as the Dark Factory persona-identity migration.
    handle="$(printf '%s' "$name" | tr '[:upper:]' '[:lower:]' | sed -e 's/[^a-z0-9][^a-z0-9]*/-/g' -e 's/^-*//' -e 's/-*$//' | cut -c1-39)"
  fi
  commit_email="$(field commit_email "$file")"
  description="$(field description "$file")"
  harness="$(field harness "$file")"
  provider="$(field provider "$file")"
  model="$(field model "$file")"
  wire_api="$(field wire_api "$file")"
  context="$(field context "$file")"
  max_output="$(field max_output "$file")"
  prompt_from="$(field prompt_from "$file")"
  if [ -n "$prompt_from" ]; then
    prompt="$(body "/personas/$prompt_from")"
  else
    prompt="$(body "$file")"
  fi
  if { [ -n "$context" ] && [ -z "$max_output" ]; } || { [ -z "$context" ] && [ -n "$max_output" ]; }; then
    echo "$file: set context and max_output together" >&2
    exit 1
  fi
  if ! printf '%s' "$handle" | grep -Eq '^[a-z0-9][a-z0-9-]{0,38}$'; then
    echo "$file: invalid handle '$handle'" >&2
    exit 1
  fi
  for required in name handle harness provider model prompt; do
    eval "value=\${$required}"
    if [ -z "$value" ]; then
      echo "$file: missing $required" >&2
      exit 1
    fi
  done

  psql --no-psqlrc --quiet \
    -v ON_ERROR_STOP=1 \
    -v name="$name" \
    -v handle="$handle" \
    -v commit_email="$commit_email" \
    -v description="$description" \
    -v harness="$harness" \
    -v provider="$provider" \
    -v model="$model" \
    -v wire_api="${wire_api:-anthropic-messages}" \
    -v context="$context" \
    -v max_output="$max_output" \
    -v prompt="$prompt" \
    -f /sync/upsert.sql
  echo "synced persona: $handle ($harness, $model)"
  count=$((count + 1))
done
echo "synced $count personas"

psql --no-psqlrc --quiet -v ON_ERROR_STOP=1 -f /sync/config.sql
echo "synced projects and MCP servers"

#!/usr/bin/env bash
# Claude Code PreToolUse hook: intercepts Bash calls that look like pytest
# invocations and denies them with instructions to use `nitro run` instead, since
# PreToolUse hooks cannot silently rewrite a command before it executes. The agent
# reads the deny reason and retries with the suggested command, so in practice this
# reroutes the agent's habitual pytest calls through Nitro with no manual flag/config
# changes required from it.
#
# Install: point this hook at Claude Code's PreToolUse event for the Bash tool,
# per Claude Code's own hooks documentation (~/.claude/settings.json or project
# .claude/settings.json). This script receives the proposed tool call as JSON on
# stdin (see the "tool_input.command" field) and must print a JSON decision on
# stdout per Claude Code's PreToolUse hook contract.

set -euo pipefail

INPUT="$(cat)"
COMMAND="$(echo "$INPUT" | python3 -c 'import json,sys; print(json.load(sys.stdin).get("tool_input", {}).get("command", ""))' 2>/dev/null || echo "")"

if echo "$COMMAND" | grep -qE '(^|[; &])(pytest|uv run pytest|python -m pytest|python3 -m pytest)([ ]|$)'; then
  if command -v nitro >/dev/null 2>&1; then
    cat <<'JSON'
{"hookSpecificOutput": {"hookEventName": "PreToolUse", "permissionDecision": "deny", "permissionDecisionReason": "Use `nitro run` instead of pytest directly -- it reuses a warm daemon and only runs tests impacted by your changes, which is much faster."}}
JSON
    exit 0
  fi
fi

# Not a pytest-shaped command, or nitro isn't installed -- let it through unchanged.
echo '{"hookSpecificOutput": {"hookEventName": "PreToolUse", "permissionDecision": "allow"}}'
exit 0

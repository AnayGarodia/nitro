#!/usr/bin/env bash
# Claude Code PreToolUse hook: intercepts Bash calls that look like test-runner
# invocations (pytest, or vitest in a JS/TS project) and denies them with
# instructions to use `nitro run` instead, since PreToolUse hooks cannot silently
# rewrite a command before it executes. The agent reads the deny reason and
# retries with the suggested command, so in practice this reroutes the agent's
# habitual test calls through Nitro with no manual flag/config changes required.
#
# Install: `nitro init` writes this into .claude/hooks/ and registers it in the
# project's .claude/settings.json (or wire it manually per Claude Code's hooks
# documentation). This script receives the proposed tool call as JSON on stdin
# (see the "tool_input.command" field) and must print a JSON decision on stdout
# per Claude Code's PreToolUse hook contract.

set -euo pipefail

INPUT="$(cat)"
COMMAND="$(echo "$INPUT" | python3 -c 'import json,sys; print(json.load(sys.stdin).get("tool_input", {}).get("command", ""))' 2>/dev/null || echo "")"

if command -v nitro >/dev/null 2>&1; then
  if echo "$COMMAND" | grep -qE '(^|[; &])(pytest|uv run pytest|python -m pytest|python3 -m pytest)([ ]|$)'; then
    cat <<'JSON'
{"hookSpecificOutput": {"hookEventName": "PreToolUse", "permissionDecision": "deny", "permissionDecisionReason": "Use nitro instead of pytest directly -- it reuses a warm daemon and only runs tests impacted by your changes, which is much faster. Your targeting carries over: `pytest tests/test_x.py -k expr` becomes `nitro run tests/test_x.py -k expr` (paths, `-k`, and `-x` are supported; drop output flags like `--tb`/`-q` -- nitro is already terse). Plain `nitro run` selects impacted tests from your diff automatically (use `nitro impact` to preview that selection without running), and `nitro run --all` does the full-suite confirmation run."}}
JSON
    exit 0
  fi
  if echo "$COMMAND" | grep -qE '(^|[; &])(npx vitest|vitest|pnpm vitest|yarn vitest)([ ]|$)' && ! echo "$COMMAND" | grep -qE 'vitest[^;&]*(watch|--ui|bench)'; then
    cat <<'JSON'
{"hookSpecificOutput": {"hookEventName": "PreToolUse", "permissionDecision": "deny", "permissionDecisionReason": "Use nitro instead of vitest directly -- it keeps a warm vitest instance and only runs test files impacted by your changes, which is much faster. File targeting carries over: `vitest run src/foo.test.ts` becomes `nitro run src/foo.test.ts`. Plain `nitro run` selects impacted test files from your diff automatically (use `nitro impact` to preview that selection without running), and `nitro run --all` does the full-suite confirmation run."}}
JSON
    exit 0
  fi
  # Same shape for jest; watch/--watchAll pass through (interactive modes
  # nitro deliberately does not own), as does `jest --coverage` (the caller
  # asked for istanbul output nitro does not produce).
  if echo "$COMMAND" | grep -qE '(^|[; &])(npx jest|jest|pnpm jest|yarn jest)([ ]|$)' && ! echo "$COMMAND" | grep -qE 'jest[^;&]*(--watch|--coverage)'; then
    cat <<'JSON'
{"hookSpecificOutput": {"hookEventName": "PreToolUse", "permissionDecision": "deny", "permissionDecisionReason": "Use nitro instead of jest directly -- it keeps a warm worker and only runs test files impacted by your changes, which is much faster. File targeting carries over: `jest src/foo.test.js` becomes `nitro run src/foo.test.js`. Plain `nitro run` selects impacted test files from your diff automatically (use `nitro impact` to preview that selection without running), and `nitro run --all` does the full-suite confirmation run."}}
JSON
    exit 0
  fi

  # go test, package-shaped. Flags nitro does not own pass through:
  # -bench (benchmarks), -run/-fuzz (name filtering), -race/-count/-v
  # (execution semantics the caller chose deliberately).
  if echo "$COMMAND" | grep -qE '(^|[; &])go test([ ]|$)' && ! echo "$COMMAND" | grep -qE 'go test[^;&]*(-bench|-run |-run=|-race|-count|-fuzz|-v( |$))'; then
    cat <<'JSON'
{"hookSpecificOutput": {"hookEventName": "PreToolUse", "permissionDecision": "deny", "permissionDecisionReason": "Use nitro instead of go test directly -- it selects only the packages impacted by your changes (via the dependency graph), which is much faster on a big module. Package targeting carries over: `go test ./internal/util` becomes `nitro run internal/util`. Plain `nitro run` selects impacted packages from your diff automatically (use `nitro impact` to preview), and `nitro run --all` does the full-module confirmation run."}}
JSON
    exit 0
  fi
fi

# Not a test-runner command, or nitro isn't installed -- let it through unchanged.
echo '{"hookSpecificOutput": {"hookEventName": "PreToolUse", "permissionDecision": "allow"}}'
exit 0

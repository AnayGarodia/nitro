# Nitro Claude Code hook

A `PreToolUse` hook for the `Bash` tool. It intercepts commands that look like
a test-runner invocation -- pytest (`pytest`, `uv run pytest`, `python -m
pytest`, `python3 -m pytest`) and vitest (`npx vitest`, `vitest`, `pnpm
vitest`, `yarn vitest`, excluding watch/`--ui`/bench modes) -- and denies them
with a message that TRANSLATES the agent's own command: `pytest
tests/test_x.py -k expr` becomes `nitro run tests/test_x.py -k expr`, so the
agent's targeting intent survives the redirect. The message also names `nitro
impact` (preview the selection) and `nitro run --all` (full-suite confirmation
run), which agents otherwise never discover mid-session.

Claude Code's `PreToolUse` hooks cannot silently rewrite a command before it
executes, so deny-with-reason is the actual mechanism; in practice the agent
reads the reason and retries with the suggested command immediately. Commands
that aren't test invocations, or environments without `nitro` installed, pass
through unmodified (allowed).

## Install

`nitro init` is the supported path: it writes this script to
`.claude/hooks/nitro-pretooluse.sh`, registers it in the project's
`.claude/settings.json`, and also appends a `## nitro` section to the
project's `CLAUDE.md` so agents learn the commands up front. Everything is
idempotent.

Manual install (if you must):

```json
{
  "hooks": {
    "PreToolUse": [
      { "matcher": "Bash", "hooks": [{ "type": "command", "command": ".claude/hooks/nitro-pretooluse.sh" }] }
    ]
  }
}
```

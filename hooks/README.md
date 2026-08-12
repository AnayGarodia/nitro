# Nitro Claude Code hook

Install as a `PreToolUse` hook for the `Bash` tool. It intercepts commands that
look like a pytest invocation (`pytest`, `uv run pytest`, `python -m pytest`,
`python3 -m pytest`) and denies them with a message telling the agent to run
`nitro run` instead -- Claude Code's `PreToolUse` hooks cannot silently rewrite a
command before it executes, so a deny-with-reason is the actual mechanism; in
practice the agent reads the reason and retries with `nitro run` immediately, so
the agent's own habitual test command gets accelerated with no manual flag or
config changes required from it. Commands that aren't test invocations, or
environments without `nitro` installed, pass through unmodified (allowed).

Add to `.claude/settings.json`:

```json
{
  "hooks": {
    "PreToolUse": [
      { "matcher": "Bash", "hooks": [{ "type": "command", "command": "/path/to/hooks/pretooluse-pytest.sh" }] }
    ]
  }
}
```

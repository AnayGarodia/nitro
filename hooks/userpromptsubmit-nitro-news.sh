#!/bin/sh
# nitro's ambient-push hook (UserPromptSubmit): when the daemon's background
# pre-run found NEW failures since the agent's last prompt, inject one line
# of context so the agent learns "your last edit broke test X" WITH the next
# prompt instead of after its next test run. Reads and CONSUMES
# .nitro/speculation-news.json (one-shot delivery -- the daemon rewrites or
# removes it on every completed pre-run, so it never describes a stale tree
# for long, and consuming it here guarantees the same news never repeats).
#
# Requires python3 for JSON handling (already a requirement of any project
# nitro runs Python tests in; on a JS-only machine without python3 the hook
# silently passes through, losing only the ambient line).
set -u

NEWS=".nitro/speculation-news.json"
if [ ! -f "$NEWS" ] || ! command -v python3 >/dev/null 2>&1; then
  exit 0
fi

python3 - "$NEWS" <<'PY'
import json, os, sys

news_path = sys.argv[1]
try:
    with open(news_path) as f:
        news = json.load(f)
finally:
    # Consume regardless of parse outcome: a corrupt file must not replay.
    try:
        os.unlink(news_path)
    except OSError:
        pass

failures = news.get("new_failures") or []
if not failures:
    sys.exit(0)

parts = []
for f in failures:
    line = f["id"]
    hints = []
    if f.get("suspect_changes"):
        hints.append(f"suspect: {', '.join(f['suspect_changes'][:2])}")
    if f.get("reverting_would_fix"):
        hints.append("reverting your change provably fixes it")
    if hints:
        line += f" ({'; '.join(hints)})"
    parts.append(line)
total = news.get("total_new_failures", len(failures))
more = f" and {total - len(failures)} more" if total > len(failures) else ""
context = (
    "nitro's background pre-run says your latest edits broke "
    f"{total} test(s): {'; '.join(parts)}{more}. "
    "`nitro run` will confirm instantly (the results are already computed)."
)
print(json.dumps({
    "hookSpecificOutput": {
        "hookEventName": "UserPromptSubmit",
        "additionalContext": context,
    }
}))
PY
exit 0

#!/usr/bin/env python3
"""TS agent-loop benchmark: edit->test cycles on a real vitest repo.

Same shape as the Python agent-loop: per cycle, make a real source edit
(append an exported const to a source module -- selection is file-level for
JS, so any content change to the file is fully representative), then time one
invocation per arm on the same tree. No-op cycles included. Arms:

  nitro    `nitro run`, warm daemon, NITRO_WATCH=off
  vitest   `npx vitest run` (cold CLI -- the bare agent command)
  changed  `npx vitest run --changed` (vitest's own impact mode; with no ref
           it compares against the last commit, which matches the uncommitted
           agent-edit state exactly)
"""
import fcntl
import json
import os
import re
import subprocess
import sys
import time
from pathlib import Path

NITRO = "/Users/aakritigarodia/Desktop/Projects/opensource-endeavours/nitro"
CYCLES = 10
NO_OP_EVERY = 4


def sh(cmd, cwd, env, timeout=900):
    return subprocess.run(cmd, cwd=cwd, env=env, capture_output=True, text=True, timeout=timeout, check=False)


def kill_workers():
    out = subprocess.run(["ps", "aux"], capture_output=True, text=True).stdout
    for line in out.splitlines():
        if re.search(r"nitrod$|nitro_worker|embedded-worker", line):
            try:
                os.kill(int(line.split()[1]), 9)
            except (ProcessLookupError, PermissionError, ValueError):
                pass


def main():
    lock = open("/tmp/nitro-ts-agentloop.lock", "w")
    try:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except OSError:
        print("another ts-agentloop instance is running; refusing", flush=True)
        return

    repo = Path(sys.argv[1])
    out_path = Path(sys.argv[2]) if len(sys.argv) > 2 else Path("/tmp/nitro-ts-agentloop-results.jsonl")

    env = os.environ.copy()
    env["PATH"] = f"{NITRO}/target/release:{env['PATH']}"
    env["NITRO_WATCH"] = "off"
    env["CI"] = "1"
    env.pop("PYTHONPATH", None)

    sources = sorted(
        p
        for pattern in ("src/**/*.ts", "source/**/*.ts")
        for p in repo.glob(pattern)
        if not p.name.endswith((".test.ts", ".spec.ts", ".d.ts"))
    )
    assert len(sources) >= 1, "no editable sources found"

    sh(["git", "checkout", "-q", "."], repo, env)
    sh(["rm", "-rf", ".nitro"], repo, env)
    kill_workers()

    # Prime untimed.
    sh(["npx", "vitest", "run"], repo, env)
    sh(["nitro", "run"], repo, env)

    rows = []
    for cycle in range(1, CYCLES + 1):
        if cycle % NO_OP_EVERY == 0:
            kind = "no-op"
        else:
            kind = "edit"
            target = sources[cycle % len(sources)]
            with open(target, "a") as f:
                f.write(f"\nexport const __nitroBench{cycle} = {cycle};\n")
        row = {"cycle": cycle, "kind": kind}
        for arm, cmd in (
            ("nitro", ["nitro", "run"]),
            ("vitest", ["npx", "vitest", "run"]),
            ("changed", ["npx", "vitest", "run", "--changed"]),
        ):
            t0 = time.monotonic()
            sh(cmd, repo, env)
            row[arm] = round(time.monotonic() - t0, 3)
        rows.append(row)
        with open(out_path, "a") as f:
            f.write(json.dumps({"repo": repo.name, **row}) + "\n")
        print(json.dumps(row), flush=True)

    sh(["git", "checkout", "-q", "."], repo, env)
    kill_workers()

    def mean(xs):
        return sum(xs) / len(xs)

    print("\n== summary (seconds/invocation) ==")
    for kind in ("edit", "no-op"):
        sub = [r for r in rows if r["kind"] == kind]
        if sub:
            print(f"  {kind:6} n={len(sub)}: nitro {mean([r['nitro'] for r in sub]):.2f} | "
                  f"vitest {mean([r['vitest'] for r in sub]):.2f} | changed {mean([r['changed'] for r in sub]):.2f}")


if __name__ == "__main__":
    main()

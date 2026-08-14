#!/usr/bin/env python3
"""Agent-loop benchmark: the usage pattern nitro exists for, measured honestly.

A coding agent's session is dozens of small edit->test cycles against one warm
tree, not one run per commit. This simulates that directly on a real repo:

  cycle = pick a REAL function body in a source file that tests actually cover,
          insert a harmless statement INSIDE the body (changes that block's
          hash -- a genuine method edit, not the append-a-comment trap that
          invalidated the old session simulator), then time one invocation of
          each arm on the same edited tree. Arms run sequentially per cycle,
          never concurrently. Includes no-op cycles (agent re-runs without
          editing) and a revert cycle (agent undoes its change) at a realistic
          ratio.

Arms:
  nitro       `nitro run` warm daemon, NITRO_WATCH=off (inline latency).
  nitro-spec  `nitro run` with the watcher ON, invoked 3s after the edit --
              the shipped default experience, where speculation has usually
              pre-run the selection. Reported separately, never mixed.
  pytest      `python -m pytest -q --tb=no` (cold interpreter every time).
  testmon     `python -m pytest -q --tb=no --testmon` (COVERAGE_CORE=ctrace).

Output: JSONL per cycle to stdout-named file + summary. Single instance
(flock). Kills stray daemons between arms' setup, never mid-timing.
"""
import fcntl
import json
import os
import random
import re
import subprocess
import sys
import time
from pathlib import Path

NITRO = "/Users/aakritigarodia/Desktop/Projects/opensource-endeavours/nitro"
CYCLES = 12
NO_OP_EVERY = 4   # every 4th cycle is a rerun with no edit
REVERT_AT = 9     # this cycle reverts the previous edit instead of a new one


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


def coverable_defs(repo: Path, source_glob: str):
    """(file, line_index, indent) of function bodies we can safely edit:
    a `def ...:` whose next line is an indented statement (not a docstring,
    to keep the edit semantically inert)."""
    sites = []
    for path in sorted(repo.glob(source_glob)):
        rel = path.relative_to(repo)
        lines = path.read_text().splitlines()
        for n, line in enumerate(lines[:-1]):
            m = re.match(r"^(\s*)def \w+\(.*\)( -> [^:]+)?:$", line)
            if not m:
                continue
            body = lines[n + 1]
            if body.strip().startswith(('"""', "'''", "#")) or not body.strip():
                continue
            body_indent = len(body) - len(body.lstrip())
            if body_indent > len(m.group(1)):
                sites.append((str(rel), n + 1, body_indent))
    return sites


def apply_edit(repo: Path, site, tag):
    rel, line_index, indent = site
    path = repo / rel
    lines = path.read_text().splitlines()
    lines.insert(line_index, f"{' ' * indent}_nitro_bench_{tag} = {tag}  # inert body statement")
    path.write_text("\n".join(lines) + "\n")


def main():
    lock = open("/tmp/nitro-agentloop.lock", "w")
    try:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except OSError:
        print("another agentloop instance is running; refusing", flush=True)
        return

    repo = Path(sys.argv[1])
    venv_bin = Path(sys.argv[2])
    source_glob = sys.argv[3] if len(sys.argv) > 3 else "src/**/*.py"
    out_path = Path(sys.argv[4]) if len(sys.argv) > 4 else Path("/tmp/nitro-agentloop-results.jsonl")

    base_env = os.environ.copy()
    base_env["PATH"] = f"{NITRO}/target/release:{venv_bin}:{base_env['PATH']}"
    base_env["COVERAGE_CORE"] = "ctrace"
    base_env.pop("PYTHONPATH", None)

    sh(["git", "checkout", "-q", "."], repo, base_env)
    sh(["rm", "-rf", ".nitro", ".testmondata"], repo, base_env)
    kill_workers()

    sites = coverable_defs(repo, source_glob)
    random.seed(42)  # same edit sequence every invocation of this script
    random.shuffle(sites)
    assert len(sites) >= CYCLES, f"only {len(sites)} editable defs found"

    # Prime every arm untimed on the clean tree.
    env_off = dict(base_env, NITRO_WATCH="off")
    sh(["python3", "-m", "pytest", "-q", "--tb=no"], repo, base_env)
    sh(["python3", "-m", "pytest", "-q", "--tb=no", "--testmon"], repo, base_env)
    sh(["nitro", "run"], repo, env_off)

    rows = []
    site_iter = iter(sites)
    for cycle in range(1, CYCLES + 1):
        if cycle % NO_OP_EVERY == 0:
            kind = "no-op"
        elif cycle == REVERT_AT:
            kind = "revert"
            sh(["git", "checkout", "-q", "."], repo, base_env)
        else:
            kind = "edit"
            apply_edit(repo, next(site_iter), cycle)
        row = {"cycle": cycle, "kind": kind}
        # Inline nitro first so speculation from a previous cycle can't help it.
        for arm, cmd, env in (
            ("nitro", ["nitro", "run", "--json"], env_off),
            ("pytest", ["python3", "-m", "pytest", "-q", "--tb=no"], base_env),
            ("testmon", ["python3", "-m", "pytest", "-q", "--tb=no", "--testmon"], base_env),
        ):
            t0 = time.monotonic()
            r = sh(cmd, repo, env)
            row[arm] = round(time.monotonic() - t0, 3)
            # Validity alongside speed (blind-session finding: testmon can
            # crash with a normal-looking "N passed" on stdout; only the exit
            # code tells the truth). rc 0/1 = ran to a verdict.
            row[arm + "_rc"] = r.returncode
            if arm == "nitro":
                # Verdict capture: a loop that silently went red measures the
                # standing-failure contract, not the green agent loop.
                try:
                    summary = json.loads(r.stdout)["run"]
                    row["nitro_selected"] = summary["selected"]
                    row["nitro_failed"] = summary["failed"]
                    row["nitro_fallback"] = bool(summary["fallback_reason"])
                except Exception:
                    row["nitro_parse_error"] = (r.stdout or "")[:120]
        rows.append(row)
        with open(out_path, "a") as f:
            f.write(json.dumps({"repo": repo.name, **row}) + "\n")
        print(json.dumps(row), flush=True)

    # Speculation pass, separately: same edit shapes, watcher ON, agent asks
    # 3s after the edit (a realistic think-gap). Reported as its own arm.
    kill_workers()
    sh(["git", "checkout", "-q", "."], repo, base_env)
    sh(["rm", "-rf", ".nitro"], repo, base_env)
    env_on = dict(base_env)
    env_on.pop("NITRO_WATCH", None)
    sh(["nitro", "run"], repo, env_on)  # prime + start watcher
    spec_rows = []
    for cycle, site in enumerate(sites[CYCLES : CYCLES + 6], start=1):
        apply_edit(repo, site, 100 + cycle)
        time.sleep(3.0)
        t0 = time.monotonic()
        sh(["nitro", "run"], repo, env_on)
        dt = round(time.monotonic() - t0, 3)
        spec_rows.append(dt)
        with open(out_path, "a") as f:
            f.write(json.dumps({"repo": repo.name, "cycle": f"spec-{cycle}", "kind": "edit+3s", "nitro-spec": dt}) + "\n")
        print(f"spec cycle {cycle}: {dt}s", flush=True)

    sh(["git", "checkout", "-q", "."], repo, base_env)
    kill_workers()

    def mean(xs):
        return sum(xs) / len(xs)

    print("\n== summary (seconds/invocation) ==")
    for kind in ("edit", "no-op", "revert"):
        sub = [r for r in rows if r["kind"] == kind]
        if sub:
            print(f"  {kind:7} n={len(sub)}: nitro {mean([r['nitro'] for r in sub]):.2f} | "
                  f"pytest {mean([r['pytest'] for r in sub]):.2f} | testmon {mean([r['testmon'] for r in sub]):.2f}")
    print(f"  edit+3s (speculation on) n={len(spec_rows)}: nitro {mean(spec_rows):.2f}")


if __name__ == "__main__":
    main()

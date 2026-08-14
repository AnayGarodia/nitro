#!/usr/bin/env python3
"""TypeScript/vitest benchmark: nitro vs cold vitest vs vitest --changed.

Mirrors the Python fleet's discipline exactly: per repo, verify the ground
truth runs (else SKIP -- env noise must not pollute numbers), prime all arms
untimed at the oldest commit, then walk real commits timing three arms:

  - vitest:   `npx vitest run` -- the cold-CLI baseline (what an agent's bare
              test command costs every time).
  - changed:  `npx vitest run --changed <prev-commit>` -- vitest's own
              impact-analysis mode, the closest incumbent comparator.
  - nitro:    `nitro run` against the warm daemon, speculation off.

One instance ever (flock); JSONL rows compatible with nitro-fleetagg.py
(arms keyed pytest->vitest, testmon->changed at report time).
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
CORPUS = Path("/tmp/nitro-ts-corpus")
RESULTS = CORPUS / "ts-results.jsonl"
COMMITS = 8

# Small-to-medium OSS repos whose suites actually run on vitest and install
# with plain npm. unjs-heavy on purpose: consistent tooling, quick installs.
REPOS = [
    "https://github.com/unjs/defu.git",
    "https://github.com/unjs/ufo.git",
    "https://github.com/unjs/pathe.git",
    "https://github.com/unjs/hookable.git",
    "https://github.com/unjs/ofetch.git",
    "https://github.com/unjs/destr.git",
    "https://github.com/unjs/klona.git",
    "https://github.com/unjs/scule.git",
    "https://github.com/unjs/knitwork.git",
    "https://github.com/pmndrs/zustand.git",
    "https://github.com/flightcontrolhq/superjson.git",
    "https://github.com/sindresorhus/p-limit.git",
    "https://github.com/sindresorhus/ky.git",
    "https://github.com/colinhacks/zod.git",
    "https://github.com/toss/es-toolkit.git",
]


def sh(cmd, cwd=None, env=None, timeout=600):
    return subprocess.run(cmd, cwd=cwd, env=env, capture_output=True, text=True, timeout=timeout, check=False)


def kill_workers():
    out = sh(["ps", "aux"]).stdout
    for line in out.splitlines():
        if re.search(r"nitrod$|nitro_worker|embedded-worker", line):
            try:
                os.kill(int(line.split()[1]), 9)
            except (ProcessLookupError, PermissionError, ValueError):
                pass


def setup(url):
    name = url.rstrip("/").split("/")[-1].removesuffix(".git")
    repo = CORPUS / name
    if not repo.exists():
        r = sh(["git", "clone", "--quiet", "--filter=blob:none", url, str(repo)], timeout=300)
        if r.returncode != 0:
            return name, None, None, "clone failed"
    if not (repo / "node_modules").exists():
        # npm even when the repo ships a pnpm/yarn lockfile: resolution is
        # fresh but the DEPENDENCIES are what the suite needs, and one
        # package manager keeps the environment story identical across the
        # corpus. A repo that genuinely can't stand npm fails the ground
        # truth check below and is skipped, honestly.
        r = sh(["npm", "install", "--no-audit", "--no-fund", "--silent"], cwd=repo, timeout=900)
        if r.returncode != 0:
            return name, None, None, f"npm install failed: {r.stderr.strip()[:120]}"
    env = os.environ.copy()
    env["PATH"] = f"{NITRO}/target/release:{env['PATH']}"
    env["NITRO_WATCH"] = "off"
    env["CI"] = "1"  # vitest disables watch/interactive behavior under CI
    env.pop("PYTHONPATH", None)
    return name, repo, env, None


def ground_truth_ok(repo, env):
    r = sh(["npx", "vitest", "run"], cwd=repo, env=env, timeout=600)
    combined = (r.stdout or "") + (r.stderr or "")
    ok = r.returncode == 0 and re.search(r"\bpassed\b", combined)
    return bool(ok), combined.strip().splitlines()[-2:] or [""]


def walk(name, repo, env):
    commits = sh(["git", "log", "--format=%H", "-n", str(COMMITS)], cwd=repo).stdout.split()
    commits.reverse()
    if len(commits) < 3:
        return None
    sh(["git", "checkout", "--quiet", commits[0]], cwd=repo)
    sh(["rm", "-rf", ".nitro"], cwd=repo)
    # prime all arms untimed
    sh(["npx", "vitest", "run"], cwd=repo, env=env, timeout=900)
    sh(["nitro", "run"], cwd=repo, env=env, timeout=900)
    totals = {"vitest": 0.0, "changed": 0.0, "nitro": 0.0}
    per_commit = []
    prev = commits[0]
    for head in commits[1:]:
        sh(["git", "checkout", "--quiet", head], cwd=repo)
        row = {"commit": head[:10]}
        for arm, cmd in (
            ("vitest", ["npx", "vitest", "run"]),
            ("changed", ["npx", "vitest", "run", f"--changed={prev}"]),
            ("nitro", ["nitro", "run"]),
        ):
            t0 = time.monotonic()
            try:
                sh(cmd, cwd=repo, env=env, timeout=900)
            except subprocess.TimeoutExpired:
                row[arm] = 900.0
                totals[arm] += 900.0
                continue
            dt = time.monotonic() - t0
            row[arm] = round(dt, 3)
            totals[arm] += dt
        per_commit.append(row)
        prev = head
    return {"repo": name, "commits": len(per_commit), "totals": {k: round(v, 2) for k, v in totals.items()},
            "per_commit": per_commit}


def main():
    lock = open("/tmp/nitro-tsbench.lock", "w")
    try:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except OSError:
        print("another tsbench instance is already running; refusing to start", flush=True)
        return
    CORPUS.mkdir(parents=True, exist_ok=True)
    prep_only = "--prep-only" in sys.argv
    done = set()
    if RESULTS.exists():
        for line in RESULTS.read_text().splitlines():
            try:
                done.add(json.loads(line)["repo"])
            except Exception:
                pass
    for url in REPOS:
        name = url.rstrip("/").split("/")[-1].removesuffix(".git")
        if name in done:
            print(f"[skip-done] {name}", flush=True)
            continue
        kill_workers()
        try:
            name, repo, env, err = setup(url)
            if err:
                print(f"[skip] {name}: {err}", flush=True)
                if not prep_only:
                    with open(RESULTS, "a") as f:
                        f.write(json.dumps({"repo": name, "skipped": err}) + "\n")
                continue
            if prep_only:
                print(f"[prepped] {name}", flush=True)
                continue
            ok, tail = ground_truth_ok(repo, env)
            if not ok:
                print(f"[skip] {name}: ground truth won't run ({tail})", flush=True)
                with open(RESULTS, "a") as f:
                    f.write(json.dumps({"repo": name, "skipped": str(tail)}) + "\n")
                continue
            result = walk(name, repo, env)
            if result is None:
                print(f"[skip] {name}: too little history", flush=True)
                continue
            with open(RESULTS, "a") as f:
                f.write(json.dumps(result) + "\n")
            t = result["totals"]
            print(f"[done] {name}: vitest={t['vitest']}s changed={t['changed']}s nitro={t['nitro']}s", flush=True)
        except Exception as e:  # noqa: BLE001
            print(f"[error] {name}: {e}", flush=True)
    kill_workers()
    print("TSBENCH COMPLETE", flush=True)


if __name__ == "__main__":
    main()

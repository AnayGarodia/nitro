#!/usr/bin/env python3
"""Simulates a realistic agent test-invocation session against one of three
arms (plain pytest, pytest-testmon, nitro) and reports total wall-clock time.
The headline metric this project is accountable to is Nitro vs. pytest-testmon
specifically -- beating plain pytest alone doesn't prove the warm-daemon's own
contribution, since testmon's impact analysis already beats a naive full-suite
rerun on its own."""

import argparse
import random
import shutil
import subprocess
import tempfile
import time
from pathlib import Path


def make_incremental_change(repo_dir: Path, seed: int):
    files = [f for f in repo_dir.glob("**/*.py") if ".nitro" not in f.parts]
    if not files:
        return
    random.seed(seed)
    target = random.choice(files)
    with target.open("a") as f:
        f.write(f"\n# nitro-bench-touch-{seed}\n")


def time_command(cmd, cwd):
    start = time.monotonic()
    subprocess.run(cmd, cwd=cwd, capture_output=True, check=False)
    return time.monotonic() - start


def run_session(arm_cmd, repo_dir: Path, invocations: int) -> float:
    total = 0.0
    for i in range(invocations):
        make_incremental_change(repo_dir, seed=i)
        total += time_command(arm_cmd, repo_dir)
    return total


def run_arm(name: str, cmd, source_repo: Path, invocations: int) -> float:
    """Each arm runs against its own fresh copy of the fixture repo so one
    arm's accumulated edits and persisted state can never leak into the
    next -- without this, arms measured later in the sequence would start
    from a dirtier baseline than arms measured first, and the reported
    speedup would not be reproducible."""
    with tempfile.TemporaryDirectory(prefix=f"nitro-bench-{name.replace(' ', '_')}-") as tmp:
        arm_dir = Path(tmp) / "repo"
        shutil.copytree(source_repo, arm_dir)
        return run_session(cmd, arm_dir, invocations)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--repo-dir", type=Path, required=True)
    parser.add_argument("--invocations", type=int, default=20)
    args = parser.parse_args()

    arms = {
        "plain pytest": ["python3", "-m", "pytest", "-q"],
        "pytest-testmon": ["python3", "-m", "pytest", "-q", "--testmon"],
        "nitro": ["nitro", "run"],
    }

    results = {name: run_arm(name, cmd, args.repo_dir, args.invocations) for name, cmd in arms.items()}

    print(f"{'arm':<20}{'total seconds':>15}")
    for name, seconds in results.items():
        print(f"{name:<20}{seconds:>15.2f}")

    if results.get("pytest-testmon") and results.get("nitro"):
        speedup = results["pytest-testmon"] / results["nitro"]
        print(f"\nnitro vs. pytest-testmon: {speedup:.1f}x")


if __name__ == "__main__":
    main()

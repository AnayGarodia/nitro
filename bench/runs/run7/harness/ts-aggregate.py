#!/usr/bin/env python3
"""Aggregate fleet-results.jsonl into best/average/worst-case numbers.

Reads per-repo, per-commit wall-clock rows for the three arms (pytest, nitro,
testmon) and reports, separately for nitro-vs-pytest and nitro-vs-testmon:
per-repo speedups (sorted, with an explicit losers list), the distribution of
per-commit speedups (p10/p25/median/p75/p90), and totals. Ratios use the
other arm's time / nitro's time, so >1 means nitro wins.
"""
import json
import statistics
import sys
from pathlib import Path

RESULTS = Path(sys.argv[1] if len(sys.argv) > 1 else "/tmp/nitro-ts-corpus/ts-results.jsonl")


def pct(values, p):
    values = sorted(values)
    if not values:
        return float("nan")
    k = (len(values) - 1) * p / 100
    lo, hi = int(k), min(int(k) + 1, len(values) - 1)
    return values[lo] + (values[hi] - values[lo]) * (k - lo)


def main():
    repos, skipped = [], []
    for line in RESULTS.read_text().splitlines():
        row = json.loads(line)
        if "skipped" in row:
            skipped.append(row["repo"])
        else:
            repos.append(row)

    per_commit = {"vitest": [], "changed": []}
    per_repo = []
    for row in repos:
        t = row["totals"]
        if not t["nitro"]:
            continue
        per_repo.append(
            {
                "repo": row["repo"],
                "commits": row["commits"],
                "vitest_s": t["vitest"],
                "nitro_s": t["nitro"],
                "changed_s": t["changed"],
                "vs_vitest": t["vitest"] / t["nitro"],
                "vs_changed": t["changed"] / t["nitro"],
            }
        )
        for commit in row["per_commit"]:
            if commit.get("nitro"):
                for arm in ("vitest", "changed"):
                    if commit.get(arm):
                        per_commit[arm].append(commit[arm] / commit["nitro"])

    per_repo.sort(key=lambda r: r["vs_vitest"], reverse=True)
    print(f"{len(per_repo)} repos measured, {len(skipped)} skipped (env/collect problems)")
    print(f"{sum(r['commits'] for r in per_repo)} timed commits total\n")

    print(f"{'repo':28} {'commits':>7} {'vitest':>9} {'nitro':>9} {'changed':>9} {'vs vitest':>10} {'vs changed':>11}")
    for r in per_repo:
        print(
            f"{r['repo']:28} {r['commits']:>7} {r['vitest_s']:>8.1f}s {r['nitro_s']:>8.1f}s "
            f"{r['changed_s']:>8.1f}s {r['vs_vitest']:>9.2f}x {r['vs_changed']:>10.2f}x"
        )

    for arm, label in (("vitest", "nitro vs cold vitest run"), ("changed", "nitro vs vitest --changed")):
        ratios = per_commit[arm]
        repo_ratios = [r[f"vs_{arm}"] for r in per_repo]
        total_other = sum(r[f"{arm}_s"] for r in per_repo)
        total_nitro = sum(r["nitro_s"] for r in per_repo)
        print(f"\n== {label} ==")
        print(f"  fleet total wall clock: {total_other:.0f}s vs {total_nitro:.0f}s -> {total_other / total_nitro:.2f}x")
        print(
            "  per-commit speedup: best {:.2f}x | p90 {:.2f}x | p75 {:.2f}x | median {:.2f}x | "
            "p25 {:.2f}x | p10 {:.2f}x | worst {:.2f}x".format(
                max(ratios), pct(ratios, 90), pct(ratios, 75), statistics.median(ratios),
                pct(ratios, 25), pct(ratios, 10), min(ratios),
            )
        )
        wins = sum(1 for x in repo_ratios if x >= 1.05)
        ties = sum(1 for x in repo_ratios if 0.95 <= x < 1.05)
        print(f"  repos: {wins} wins, {ties} ties, {len(repo_ratios) - wins - ties} losses")
        losers = [r for r in per_repo if r[f"vs_{arm}"] < 0.95]
        for r in sorted(losers, key=lambda r: r[f"vs_{arm}"]):
            print(f"    LOSS {r['repo']}: {r[f'vs_{arm}']:.2f}x ({r[f'{arm}_s']:.1f}s vs nitro {r['nitro_s']:.1f}s)")

    if skipped:
        print(f"\nskipped: {', '.join(sorted(set(skipped)))}")


if __name__ == "__main__":
    main()

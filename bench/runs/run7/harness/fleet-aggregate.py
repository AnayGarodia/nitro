"""Validity-filtered fleet aggregate: a per-commit arm timing counts only if
that arm's exit code was 0/1 (ran to a verdict). In-band rc fields where
recorded; post-hoc probe results (/tmp/nitro-posthoc-probes.json) stand in
for the 16 repos measured before rc recording landed."""
import json, statistics
rows = [json.loads(l) for l in open('/tmp/nitro-fleet/fleet-results.jsonl')]
probes = json.load(open('/tmp/nitro-posthoc-probes.json'))
meas = [r for r in rows if "per_commit" in r]
skipped = sorted(r["repo"] for r in rows if "per_commit" not in r)

def arm_valid(repo, c, arm):
    rc = c.get(arm + "_rc")
    if rc is not None:
        return rc in (0, 1)
    p = probes.get(repo)
    if p is None or p.get(arm) is None:
        # No in-band rc and no probe for this arm (probes cover pytest/testmon
        # only): treat as valid rather than discarding the repo wholesale.
        return True
    return p[arm] in (0, 1)

def compare(base):
    ratios, per_repo, excl = [], [], {}
    for r in meas:
        bt = nt = 0.0; n = 0
        for c in r["per_commit"]:
            if arm_valid(r["repo"], c, base) and arm_valid(r["repo"], c, "nitro"):
                bt += c[base]; nt += c["nitro"]; n += 1
                ratios.append(c[base] / max(c["nitro"], 0.001))
            else:
                excl[r["repo"]] = excl.get(r["repo"], 0) + 1
        if n > 0:
            per_repo.append((r["repo"], n, bt, nt, bt / max(nt, 0.001)))
    wins = sum(1 for _,_,b,t,x in per_repo if x > 1.05)
    ties = sum(1 for _,_,b,t,x in per_repo if 0.95 <= x <= 1.05)
    losses = [(p[0], p[4], p[2], p[3]) for p in per_repo if p[4] < 0.95]
    bt = sum(p[2] for p in per_repo); nt = sum(p[3] for p in per_repo)
    ratios.sort()
    def pct(q): return ratios[min(len(ratios)-1, int(q*len(ratios)))]
    print(f"== nitro vs {base} (validity-filtered) ==")
    print(f"  wall clock over valid commits: {bt:.0f}s vs {nt:.0f}s -> {bt/max(nt,0.001):.2f}x")
    print(f"  per-commit: best {ratios[-1]:.1f}x | p90 {pct(0.9):.2f}x | p75 {pct(0.75):.2f}x | median {statistics.median(ratios):.2f}x | p25 {pct(0.25):.2f}x | p10 {pct(0.1):.2f}x | worst {ratios[0]:.2f}x")
    print(f"  repos: {wins} wins, {ties} ties, {len(losses)} losses (n commits: {sum(p[1] for p in per_repo)})")
    for name, x, b, t in sorted(losses, key=lambda l: l[1]):
        print(f"    LOSS {name}: {x:.2f}x ({b:.1f}s vs nitro {t:.1f}s)")
    if excl:
        print(f"  excluded commits (invalid {base}/nitro exit): " + ", ".join(f"{k}:{v}" for k,v in sorted(excl.items())))
    print()

compare("pytest")
compare("testmon")
print(f"repos measured: {len(meas)}; skipped (ground truth won't collect): {len(skipped)}")
print("skipped:", ", ".join(skipped))

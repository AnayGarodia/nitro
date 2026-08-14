#!/usr/bin/env python3
"""Nitro's correctness release gate: proves the impact-analysis engine never
produces a false negative (a skipped test that should have run) across a corpus
of real repos with real git history. See README.md in this directory for why
this is a release gate, not a unit test.

Environment note: nitrod's socket lives at `<project_path>/.nitro/nitrod.sock`,
and Unix domain socket paths have a hard OS limit (~104 bytes on macOS/BSD) on
`sun_path`. Pass a short, shallow `--corpus-dir` (e.g. `/tmp/nitro-corpus`) --
a deeply nested one can push the socket path over that limit and make every
`nitro run` call fail with "path must be shorter than SUN_LEN" before any of
Nitro's actual selection logic is exercised at all.
"""

import argparse
import os
import re
import subprocess
import sys
import time
from pathlib import Path


def run(cmd, cwd=None, check=True, env=None):
    return subprocess.run(cmd, cwd=cwd, capture_output=True, text=True, check=check, env=env)


def full_suite_failures(repo_dir: Path, env: dict) -> set[str]:
    """Ground truth: run the ENTIRE suite directly via pytest, bypassing
    Nitro's selection logic completely. Must never go through `nitro run` --
    doing so would make ground truth circular with the exact thing under test.

    (`env` is one addition to this function beyond the original plan's literal
    text: it carries the PATH pointing at this repo's isolated venv, so
    `python3` here resolves to that venv's interpreter -- with this repo's own
    dependencies and `nitro_worker` installed -- rather than whatever `python3`
    happens to be first on the ambient PATH. The other addition is the
    "ERROR " branch below, added after code review: ground truth is the ONLY
    input to `missed = full_failures - nitro_failures`, so any real bug this
    parsing loop can't see is invisible to the release gate, not just to this
    function -- silently the opposite direction of what a release gate must
    never be wrong in.)"""
    result = run(["python3", "-m", "pytest", "--tb=no", "-q", "-ra"], cwd=repo_dir, check=False, env=env)
    # Exit 2/3/4 = interrupted collection / internal error / usage error: the
    # suite never actually ran, so the summary lines below name only whatever
    # pytest got through before dying -- NOT the commit's real failure set.
    # Comparing any arm against that would certify nitro against a truth that
    # does not exist (found live: click commits old enough that their conftest
    # trips PytestRemovedIn10Warning under this venv's pytest -- plain pytest
    # dies at collection with exit 2 before running anything). Exit 1 (tests
    # failed) and 5 (no tests collected) are both COMPLETED truths and pass
    # through. Raising -- rather than returning the partial set -- forces the
    # caller to mark the commit uncertifiable instead of silently comparing.
    if result.returncode in (2, 3, 4):
        raise GroundTruthUnavailable(
            f"plain pytest exited {result.returncode} without completing the suite; "
            f"last output: {result.stdout.strip().splitlines()[-1] if result.stdout.strip() else result.stderr.strip()[:300]}"
        )
    failures = set()
    for line in result.stdout.splitlines():
        line = line.strip()
        # pytest's "-ra" short test summary lines look like:
        # "FAILED tests/test_foo.py::test_bar - AssertionError: ..."
        # "ERROR tests/test_foo.py::test_bar - RuntimeError: ..." (setup/collection
        #   errored rather than a plain assertion failing -- a DIFFERENT report
        #   category from FAILED, but just as real a bug, and Nitro's worker
        #   reports both as failures (its coverage-collector hookwrapper brackets
        #   the whole test protocol, not just the "call" phase). Matching only
        #   "FAILED " here would make a test that ERRORs in ground truth but gets
        #   dropped by Nitro's selection invisible to `missed = full_failures -
        #   nitro_failures` -- exactly the silent gap this script exists to catch.
        if line.startswith("FAILED "):
            failures.add(line[len("FAILED "):].split(" - ", 1)[0].strip())
        elif line.startswith("ERROR "):
            failures.add(line[len("ERROR "):].split(" - ", 1)[0].strip())
    return failures


class GroundTruthUnavailable(RuntimeError):
    """The ground-truth arm itself (plain pytest, no nitro involvement) could
    not complete at this commit -- the commit is uncertifiable in this
    environment, for every arm equally. Distinct from `NitroRunError`: that
    one means nitro failed where ground truth succeeded (release-blocking);
    this one means there is no truth to compare anyone against (skipped,
    loudly). A commit old enough to be incompatible with the corpus venv's
    pytest is the observed cause."""


class NitroRunError(RuntimeError):
    """`nitro run` did not produce a normal RunResult summary at all -- e.g. it
    hit `ClientResponse::Error` (worker crash, collection failure, transport
    error) rather than completing a selection-and-run pass. This is distinct
    from a false negative (Nitro ran and under-selected) and from a normal
    test failure (Nitro ran, selected correctly, and a selected test failed):
    it means Nitro could not even attempt the comparison for this commit, so
    the release gate cannot certify anything about it either way. Silently
    treating this the same as "0 selected, 0 failed" would be exactly the kind
    of false confidence this script exists to prevent -- confirmed necessary
    by a real run against a real corpus repo (see README's "Real findings from
    running this against real corpora" section) where `nitro run` failed with
    `ClientResponse::Error` and, before this was added, the script reported
    that commit as a clean "ok" with 0 selected / 0 failed."""


def nitro_selected_and_failed(repo_dir: Path, base_ref: str, env: dict) -> tuple[int, set[str]]:
    # Output format verified directly against crates/nitro-cli/src/main.rs's
    # `print_response`: a summary line "{selected} selected, {passed} passed,
    # {failed} failed" (the only line containing the word "selected" -- a
    # fallback line, when present, is printed first as "nitro: {reason}" and
    # never contains that word, confirmed against graph.rs's fallback_reason
    # message text), followed by one "  FAIL {id}" line per failure (two
    # leading spaces), with the failure's raw pytest traceback on unprefixed
    # lines after it when --verbose is set. Confirmed against a real `nitro
    # run --base-ref` invocation end-to-end, not just read off the source.
    #
    # `ClientResponse::Error` (worker crash / collection failure / transport
    # error) is a SEPARATE case, printed via `eprintln!` to stderr with a
    # nonzero exit code and NO "selected" line in stdout at all -- confirmed
    # by a real run against pluggy (see README) where a coverage.py config
    # conflict inside nitro_worker's coverage collector, combined with that
    # repo's own `filterwarnings = error` pytest setting, turned a benign
    # CoverageWarning into an unhandled exception and crashed collection
    # entirely. Naively defaulting `selected_count` to 0 and returning it
    # would make that failure mode indistinguishable from "correctly selected
    # nothing" -- silently passing the release gate while Nitro was not
    # actually running at all. Raise instead so the caller must treat it as a
    # hard validation failure, not a quiet 0.
    result = run(["nitro", "run", "--base-ref", base_ref, "--verbose"], cwd=repo_dir, check=False, env=env)
    failed = {line.split()[-1] for line in result.stdout.splitlines() if line.strip().startswith("FAIL")}
    selected_count = None
    for line in result.stdout.splitlines():
        # Match ONLY the summary line ("N selected, P passed, F failed" or
        # "N selected (M executed, K from cache), ..."), not the selection-
        # explainability line ("  selected for changes in: ..."), which also
        # contains the word "selected" but carries no count.
        match = re.match(r"(\d+) selected", line.strip())
        if match:
            selected_count = int(match.group(1))
    if selected_count is None:
        raise NitroRunError(
            f"`nitro run --base-ref {base_ref}` produced no parseable RunResult summary "
            f"(exit code {result.returncode}). stderr: {result.stderr.strip()[:2000]}"
        )
    return selected_count, failed


_PYTEST_SUMMARY_COUNT_RE = re.compile(r"(\d+) (passed|failed|error|errors)")


def testmon_selected_and_failed(repo_dir: Path, env: dict) -> tuple[int, set[str]]:
    """pytest-testmon's own selection, captured purely as comparison/diagnostic
    data (per the design spec and this task's Interfaces section) -- NOT a
    pass/fail gate. The only thing that fails validation is a false negative
    against `full_suite_failures`; testmon disagreeing with Nitro either way is
    reported, never asserted on.

    Verified empirically (not guessed) against a real `pytest-testmon` install:
    unlike `nitro run`, testmon takes no `--base-ref` -- it tracks its own state
    in a `.testmondata` file in the repo's working directory via mtime/hash
    diffing against the *previous* `pytest --testmon` invocation, so it must be
    primed once (a full run at the oldest commit in the walked range, see
    `validate_repo`) and then simply re-invoked at each subsequent commit; it
    picks up the diff against its own last recorded state automatically.

    Parsing notes from that empirical check:
    - The `-ra` short summary's "FAILED <id> - ..." lines are byte-for-byte the
      same format pytest uses everywhere else, so the same parsing logic as
      `full_suite_failures` applies unchanged.
    - The "collecting ... collected N items / M deselected / K selected" line
      is NOT reliably parseable: it's only printed under `-v`, and testmon
      omits the "/ deselected / selected" clause entirely whenever nothing was
      deselected (i.e. exactly "collected N items"). The actually-selected
      count is more reliably read off the final summary line instead --
      "K passed, M deselected, ... in 0.06s" or "no tests ran in 0.00s" -- by
      summing the passed/failed/error counts (deselected and skipped were not
      executed, so they don't count as "selected and run").
    - testmon's own "testmon: changed files: ..." line is unreliable for
      parsing: empirically, when exactly one file's dependency fingerprint
      changed, it prints that file's *name* instead of a count (e.g. "changed
      files: test_foo.py, unchanged files: 1"), but prints a plain integer
      count in every other case. This looks like a genuine testmon formatting
      quirk (singular vs. plural handling), not something safe to depend on --
      not used here for that reason.
    """
    result = run(["pytest", "--testmon", "--tb=no", "-q", "-ra"], cwd=repo_dir, check=False, env=env)
    failed = {
        line.strip()[len("FAILED "):].split(" - ", 1)[0].strip()
        for line in result.stdout.splitlines()
        if line.strip().startswith("FAILED ")
    }
    summary_line = next(
        (l for l in reversed(result.stdout.splitlines()) if re.search(r"\d+(?:\.\d+)?s\b", l)),
        "",
    )
    selected = sum(int(n) for n, _kind in _PYTEST_SUMMARY_COUNT_RE.findall(summary_line))
    return selected, failed


def setup_venv(repo_dir: Path, venv_dir: Path, nitro_python_dir: Path, nitro_release_dir: Path) -> dict:
    """Builds one isolated venv per corpus repo, deliberately OUTSIDE the repo's
    own working tree (under `<corpus-dir>/.venvs/<repo>`, a sibling of the clone,
    never inside it) so it can never show up in that repo's `git diff` /
    `git checkout` -- this script only ever reads the corpus repo's real history,
    it must never risk perturbing it.

    Installs, in this venv: pytest + pytest-testmon (external tools, arms-length
    -- never a runtime dependency of Nitro itself, exactly as the brief
    requires), the corpus repo's own install/test dependencies if it declares
    any (best-effort -- some repos are importable without installation at all,
    so a failure here is not fatal), and this project's `nitro_worker` package
    editable (this one IS required -- without it, `nitrod` cannot spawn a
    worker for this project at all).

    Returns a subprocess `env` with PATH prepended so `python3` (used directly
    by `full_suite_failures` and indirectly by `nitrod`'s own worker spawn),
    `pytest`/`pytest-testmon`, and the `nitro`/`nitrod` binaries this repo's
    workspace just built all resolve correctly for every subprocess call this
    script makes against this repo.
    """
    bin_dir = venv_dir / "bin"
    if not venv_dir.exists():
        run([sys.executable, "-m", "venv", str(venv_dir)])
    run([str(bin_dir / "pip"), "install", "-q", "--upgrade", "pip"])
    run([str(bin_dir / "pip"), "install", "-q", "pytest", "pytest-testmon"])

    if any((repo_dir / f).exists() for f in ("pyproject.toml", "setup.py", "setup.cfg")):
        # Try the test/dev extras first -- a repo whose test suite needs
        # packages beyond its runtime deps (freezegun, trio, ...) otherwise
        # ERRORS at collection in the ground-truth arm, poisoning the gate
        # with environment noise instead of measuring nitro. Each attempt is
        # best-effort: an extra that doesn't exist just falls through to the
        # plain editable install.
        installed = False
        for spec in (".[tests]", ".[test]", ".[dev]"):
            attempt = run([str(bin_dir / "pip"), "install", "-q", "-e", spec], cwd=repo_dir, check=False)
            if attempt.returncode == 0:
                installed = True
                break
        if not installed:
            install = run([str(bin_dir / "pip"), "install", "-q", "-e", "."], cwd=repo_dir, check=False)
            if install.returncode != 0:
                print(f"warning: '{repo_dir.name}' own package failed to install editable, continuing anyway: {install.stderr.strip()[:500]}", file=sys.stderr)
    for req in ("requirements.txt", "requirements-dev.txt", "requirements/dev.txt", "requirements/tests.txt", "requirements/requirements-tests.txt"):
        requirements = repo_dir / req
        if requirements.exists():
            run([str(bin_dir / "pip"), "install", "-q", "-r", str(requirements)], check=False)

    run([str(bin_dir / "pip"), "install", "-q", "-e", str(nitro_python_dir)])

    env = os.environ.copy()
    # pytest-testmon (the comparison arm) crashes with INTERNALERROR on
    # CPython 3.14 under coverage.py's default sysmon core ("Dynamic contexts
    # aren't supported with core=sysmon") -- and a crashed testmon reads as
    # "0 failed", silently poisoning every comparison. Pin it to the ctrace
    # core for every subprocess this harness spawns; nitro's own worker never
    # reads this (it pins its own cores explicitly).
    env.setdefault("COVERAGE_CORE", "ctrace")
    path_parts = [str(bin_dir)]
    if nitro_release_dir.exists():
        path_parts.append(str(nitro_release_dir))
    path_parts.append(env.get("PATH", ""))
    env["PATH"] = os.pathsep.join(path_parts)
    return env


def validate_repo(repo_url: str, corpus_dir: Path, num_commits: int, nitro_python_dir: Path, nitro_release_dir: Path) -> bool:
    repo_name = repo_url.rstrip("/").split("/")[-1].removesuffix(".git")
    repo_dir = corpus_dir / repo_name
    if not repo_dir.exists():
        run(["git", "clone", "--quiet", repo_url, str(repo_dir)])

    venv_dir = corpus_dir / ".venvs" / repo_name
    env = setup_venv(repo_dir, venv_dir, nitro_python_dir, nitro_release_dir)

    commits = run(["git", "log", "--format=%H", "-n", str(num_commits)], cwd=repo_dir).stdout.splitlines()
    if len(commits) < 2:
        print(f"[{repo_name}] fewer than 2 commits available in the walked range -- nothing to validate", file=sys.stderr)
        return True

    # Prime pytest-testmon's `.testmondata` once at the oldest commit in the
    # walked range with a full run, then let it update incrementally at each
    # subsequent commit below -- mirroring how Nitro's own persisted graph
    # (`.nitro/graph.json`) warms up across the same loop. This priming run's
    # results are not used for anything (nothing to compare yet at the very
    # first commit walked), it only seeds testmon's own state file.
    oldest = commits[-1]
    run(["git", "checkout", "--quiet", oldest], cwd=repo_dir)
    print(f"[{repo_name}] priming pytest-testmon baseline at {oldest[:10]}")
    run(["pytest", "--testmon", "--tb=no", "-q"], cwd=repo_dir, check=False, env=env)

    # Wall-clock, purely diagnostic (never part of the pass/fail gate above):
    # real seconds spent in each arm's subprocess call, across the SAME real
    # commit-to-commit diffs this walk is already validating for correctness.
    # Unlike bench/speed's synthetic session simulator (which only ever
    # appends a trailing comment -- a zero-test-impact edit by construction),
    # every diff walked here is a real commit some maintainer actually made,
    # so this is a genuine read on time saved against edits that may or may
    # not require running any tests, not just the best case.
    timings = {"plain pytest": 0.0, "nitro": 0.0, "pytest-testmon": 0.0}

    ok = True
    for i in range(len(commits) - 1, 0, -1):
        base, head = commits[i], commits[i - 1]
        run(["git", "checkout", "--quiet", head], cwd=repo_dir)

        t0 = time.monotonic()
        try:
            full_failures = full_suite_failures(repo_dir, env)
        except GroundTruthUnavailable as e:
            # No arm gets timed or compared at this commit: skipping ONLY the
            # comparison while still adding this commit's time to one arm's
            # total would skew the (diagnostic) wall-clock sums between arms.
            print(
                f"[{repo_name}] {head[:10]} (base {base[:10]}): GROUND TRUTH UNAVAILABLE -- {e} "
                f"-- commit uncertifiable in this environment for every arm equally, skipped",
                file=sys.stderr,
            )
            continue
        timings["plain pytest"] += time.monotonic() - t0
        try:
            t0 = time.monotonic()
            nitro_selected, nitro_failures = nitro_selected_and_failed(repo_dir, base, env)
            timings["nitro"] += time.monotonic() - t0
        except NitroRunError as e:
            # Nitro did not produce a comparable result at all for this commit --
            # cannot certify "no false negative" here either way, so this counts
            # as a release-blocking problem, not a silent pass. See NitroRunError's
            # docstring for why this must not collapse into "0 selected, 0 failed".
            print(f"[{repo_name}] {head[:10]} (base {base[:10]}): NITRO ERROR -- {e}", file=sys.stderr)
            ok = False
            continue
        t0 = time.monotonic()
        testmon_selected, testmon_failures = testmon_selected_and_failed(repo_dir, env)
        timings["pytest-testmon"] += time.monotonic() - t0

        missed = full_failures - nitro_failures
        status = "FALSE NEGATIVE" if missed else "ok"
        print(
            f"[{repo_name}] {head[:10]} (base {base[:10]}): "
            f"full-suite failed={len(full_failures)}, "
            f"nitro selected={nitro_selected} failed={len(nitro_failures)}, "
            f"testmon selected={testmon_selected} failed={len(testmon_failures)} "
            f"-- {status}"
        )
        if missed:
            print(f"FALSE NEGATIVE in {repo_url} at {head}: nitro missed failing tests {missed}", file=sys.stderr)
            ok = False

    print(f"[{repo_name}] wall-clock over {len(commits) - 1} real commit-to-commit diffs:")
    for name, seconds in timings.items():
        print(f"[{repo_name}]   {name:<16}{seconds:>10.2f}s")
    if timings["nitro"] > 0:
        print(f"[{repo_name}]   nitro vs. plain pytest: {timings['plain pytest'] / timings['nitro']:.1f}x")
        print(f"[{repo_name}]   nitro vs. pytest-testmon: {timings['pytest-testmon'] / timings['nitro']:.1f}x")
    return ok


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--corpus-dir", type=Path, required=True)
    parser.add_argument("--repos", nargs="+", required=True)
    parser.add_argument("--commits", type=int, default=20, help="how many of each repo's most recent commits to walk (default 20)")
    args = parser.parse_args()

    args.corpus_dir.mkdir(parents=True, exist_ok=True)
    nitro_python_dir = Path(__file__).resolve().parents[2] / "python"
    nitro_release_dir = Path(__file__).resolve().parents[2] / "target" / "release"

    # A plain `all(generator)` short-circuits on the first `False`, which here
    # would mean the first repo with a problem silently prevents every
    # subsequent repo in `--repos` from ever being validated at all -- the
    # opposite of what a release gate walking a whole corpus should do. Force
    # every repo to be validated regardless of earlier results, then reduce.
    results = [validate_repo(repo, args.corpus_dir, args.commits, nitro_python_dir, nitro_release_dir) for repo in args.repos]
    all_ok = all(results)

    if not all_ok:
        print("CORRECTNESS VALIDATION FAILED -- do not release", file=sys.stderr)
        sys.exit(1)
    print("Correctness validation passed: zero false negatives across corpus")


if __name__ == "__main__":
    main()

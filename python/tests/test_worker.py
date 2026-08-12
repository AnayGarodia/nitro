import json
import subprocess
import sys
import textwrap
from pathlib import Path


def _run_worker(project: Path, command: dict, timeout: int = 30) -> dict:
    proc = subprocess.Popen(
        [sys.executable, "-m", "nitro_worker"],
        cwd=project,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    stdout, stderr = proc.communicate(json.dumps(command) + "\n", timeout=timeout)
    lines = [l for l in stdout.strip().splitlines() if l.strip()]
    assert lines, f"worker produced no stdout output; stderr:\n{stderr}"
    return json.loads(lines[-1])


def test_worker_runs_all_tests_and_reports_coverage(tmp_path: Path):
    project = tmp_path / "proj"
    project.mkdir()
    (project / "foo.py").write_text("def add(a, b):\n    return a + b\n")
    (project / "test_foo.py").write_text(
        textwrap.dedent(
            """
            from foo import add

            def test_add():
                assert add(1, 2) == 3
            """
        )
    )

    proc = subprocess.Popen(
        [sys.executable, "-m", "nitro_worker"],
        cwd=project,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        text=True,
    )
    command = json.dumps({"cmd": "run_tests", "test_ids": None}) + "\n"
    stdout, _ = proc.communicate(command, timeout=30)

    response = json.loads(stdout.strip().splitlines()[-1])
    assert len(response["results"]) == 1
    assert response["results"][0]["passed"] is True
    assert "test_foo.py::test_add" in response["coverage"]
    assert "foo.py" in response["coverage"]["test_foo.py::test_add"]


def test_worker_runs_only_specified_test_ids(tmp_path: Path):
    project = tmp_path / "proj"
    project.mkdir()
    (project / "test_two.py").write_text(
        textwrap.dedent(
            """
            def test_a():
                assert True

            def test_b():
                assert True
            """
        )
    )

    proc = subprocess.Popen(
        [sys.executable, "-m", "nitro_worker"],
        cwd=project,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        text=True,
    )
    command = json.dumps({"cmd": "run_tests", "test_ids": ["test_two.py::test_a"]}) + "\n"
    stdout, _ = proc.communicate(command, timeout=30)

    response = json.loads(stdout.strip().splitlines()[-1])
    assert len(response["results"]) == 1
    assert response["results"][0]["id"] == "test_two.py::test_a"


def test_worker_runs_nothing_when_test_ids_is_explicit_empty_list(tmp_path: Path):
    """`test_ids: []` (an explicit empty list) must mean "run nothing" -- e.g. the
    Rust side determined a diff impacts zero tests -- and must NOT be treated the
    same as `test_ids: null` ("run everything"). Python's `if test_ids:` treats
    `None` and `[]` as equally falsy, so a naive implementation collapses these two
    very different meanings into one and silently runs the whole suite instead of
    nothing.

    To prove pytest never actually ran (not just that the results happened to come
    back empty), the single test here writes a marker file as a side effect
    regardless of pass/fail. If the marker file exists afterward, pytest executed
    it despite test_ids being an explicit empty list.
    """
    project = tmp_path / "proj"
    project.mkdir()
    marker = project / "marker.txt"
    (project / "test_marker.py").write_text(
        textwrap.dedent(
            f"""
            def test_leaves_a_marker():
                with open({str(marker)!r}, "w") as f:
                    f.write("ran")
                assert True
            """
        )
    )

    response = _run_worker(project, {"cmd": "run_tests", "test_ids": []})

    assert response["results"] == []
    assert response["coverage"] == {}
    assert not marker.exists(), "pytest ran despite test_ids being an explicit empty list"


def test_worker_reports_failure_detail_on_failing_test(tmp_path: Path):
    project = tmp_path / "proj"
    project.mkdir()
    (project / "test_fail.py").write_text(
        textwrap.dedent(
            """
            def test_boom():
                assert 1 == 2
            """
        )
    )

    response = _run_worker(project, {"cmd": "run_tests", "test_ids": None})

    assert len(response["results"]) == 1
    result = response["results"][0]
    assert result["passed"] is False
    assert result["failure_detail"] is not None
    assert "assert" in result["failure_detail"]


def test_worker_coverage_is_isolated_per_test_not_accumulated(tmp_path: Path):
    """Each test touches a distinct source file. If coverage were accumulating
    across tests instead of being reset per-test, test_a's reported coverage
    would leak into test_b's (or vice versa) since they run in the same process.
    """
    project = tmp_path / "proj"
    project.mkdir()
    (project / "alpha.py").write_text("def alpha():\n    return 'a'\n")
    (project / "beta.py").write_text("def beta():\n    return 'b'\n")
    (project / "test_iso.py").write_text(
        textwrap.dedent(
            """
            from alpha import alpha
            from beta import beta

            def test_uses_alpha():
                assert alpha() == 'a'

            def test_uses_beta():
                assert beta() == 'b'
            """
        )
    )

    response = _run_worker(project, {"cmd": "run_tests", "test_ids": None})

    assert len(response["results"]) == 2
    coverage = response["coverage"]

    alpha_cov = coverage["test_iso.py::test_uses_alpha"]
    beta_cov = coverage["test_iso.py::test_uses_beta"]

    assert "alpha.py" in alpha_cov
    assert "beta.py" not in alpha_cov

    assert "beta.py" in beta_cov
    assert "alpha.py" not in beta_cov


def test_worker_reports_test_that_errors_during_fixture_setup(tmp_path: Path):
    """A test whose fixture setup raises never reaches pytest's "call" phase. It must
    still show up in the response -- silently dropping it would make the daemon think
    the test doesn't exist, rather than knowing it failed.
    """
    project = tmp_path / "proj"
    project.mkdir()
    (project / "conftest.py").write_text(
        textwrap.dedent(
            """
            import pytest

            @pytest.fixture
            def broken():
                raise RuntimeError("fixture blew up")
            """
        )
    )
    (project / "test_setup_fail.py").write_text(
        textwrap.dedent(
            """
            def test_ok():
                assert True

            def test_uses_broken_fixture(broken):
                assert True

            def test_after():
                assert True
            """
        )
    )

    response = _run_worker(project, {"cmd": "run_tests", "test_ids": None})

    ids = {r["id"]: r for r in response["results"]}
    assert len(response["results"]) == 3
    assert ids["test_setup_fail.py::test_ok"]["passed"] is True
    assert ids["test_setup_fail.py::test_after"]["passed"] is True
    broken_result = ids["test_setup_fail.py::test_uses_broken_fixture"]
    assert broken_result["passed"] is False
    assert broken_result["failure_detail"] is not None
    assert "fixture blew up" in broken_result["failure_detail"]
    # the two healthy tests must not have had their coverage or pass/fail state
    # corrupted by the neighboring setup failure
    assert "test_setup_fail.py::test_uses_broken_fixture" in response["coverage"]


def test_worker_stdout_carries_only_json_across_multiple_commands(tmp_path: Path):
    """The daemon spawns this worker once and talks to it over stdin/stdout for the
    life of the process, sending many commands and reading exactly one JSON line back
    per command (readline-based, not read-until-EOF). If pytest's own console report
    (banner, progress, summary) leaks onto real stdout -- which it does by default --
    it corrupts that line-oriented protocol, even though a test that only calls
    `communicate()` once per process would never notice.
    """
    project = tmp_path / "proj"
    project.mkdir()
    (project / "test_multi.py").write_text(
        textwrap.dedent(
            """
            def test_x():
                assert True

            def test_y():
                assert False
            """
        )
    )

    proc = subprocess.Popen(
        [sys.executable, "-m", "nitro_worker"],
        cwd=project,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        bufsize=1,
    )
    try:
        def send(command):
            proc.stdin.write(json.dumps(command) + "\n")
            proc.stdin.flush()
            line = proc.stdout.readline()
            assert line, "expected exactly one JSON line back from the worker"
            return json.loads(line)

        r1 = send({"cmd": "run_tests", "test_ids": ["test_multi.py::test_x"]})
        assert r1["results"][0]["id"] == "test_multi.py::test_x"
        assert r1["results"][0]["passed"] is True

        r2 = send({"cmd": "run_tests", "test_ids": ["test_multi.py::test_y"]})
        assert r2["results"][0]["id"] == "test_multi.py::test_y"
        assert r2["results"][0]["passed"] is False

        r3 = send({"cmd": "run_tests", "test_ids": None})
        assert len(r3["results"]) == 2
    finally:
        proc.stdin.close()
        proc.wait(timeout=30)
        assert proc.returncode == 0


def test_worker_picks_up_file_edits_between_commands_in_same_process(tmp_path: Path):
    """The whole point of nitro is fast reruns after an edit, through one persistent
    worker process across many commands. Python caches imported modules in
    sys.modules for the life of the process, so without eviction, a second command
    sent to an already-running worker would silently re-test stale, pre-edit code.
    """
    project = tmp_path / "proj"
    project.mkdir()
    foo = project / "foo.py"
    foo.write_text("def val():\n    return 1\n")
    (project / "test_foo.py").write_text(
        textwrap.dedent(
            """
            from foo import val

            def test_val():
                assert val() == 1
            """
        )
    )

    proc = subprocess.Popen(
        [sys.executable, "-m", "nitro_worker"],
        cwd=project,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        bufsize=1,
    )
    try:
        def send(command):
            proc.stdin.write(json.dumps(command) + "\n")
            proc.stdin.flush()
            line = proc.stdout.readline()
            assert line, "expected exactly one JSON line back from the worker"
            return json.loads(line)

        r1 = send({"cmd": "run_tests", "test_ids": ["test_foo.py::test_val"]})
        assert r1["results"][0]["passed"] is True

        foo.write_text("def val():\n    return 2\n")

        r2 = send({"cmd": "run_tests", "test_ids": ["test_foo.py::test_val"]})
        assert r2["results"][0]["passed"] is False, (
            "worker reported stale (pre-edit) result for a file changed between "
            "commands sent to the same running process"
        )
    finally:
        proc.stdin.close()
        proc.wait(timeout=30)


def test_worker_reports_error_when_collection_fails_entirely(tmp_path: Path):
    """A genuine `SyntaxError` in a file under test aborts pytest's collection
    entirely -- `pytest.main()` returns a non-zero exit code and `plugin.results`
    stays empty, with nothing else to distinguish that from "nothing needed to
    run." Without surfacing this, the daemon would report a clean "0 selected, 0
    passed, 0 failed" for what is actually a broken run.
    """
    project = tmp_path / "proj"
    project.mkdir()
    # `//` is not a Python comment (it's the floor-division operator) -- this is a
    # genuine SyntaxError, not a contrived one.
    (project / "foo.py").write_text("def add(a, b):\n    return a + b\n// not a comment\n")
    (project / "test_foo.py").write_text(
        textwrap.dedent(
            """
            from foo import add

            def test_add():
                assert add(1, 2) == 3
            """
        )
    )

    response = _run_worker(project, {"cmd": "run_tests", "test_ids": None})

    assert response["results"] == []
    assert response["error"] is not None, "a collection-aborting SyntaxError must be surfaced, not silently swallowed"


def test_worker_reports_error_when_a_requested_test_id_cannot_be_collected(tmp_path: Path):
    """Mirrors the daemon's selective-run path: it requests specific test IDs the
    graph believes exist. If pytest can't resolve one (e.g. a SyntaxError in a
    file one of them imports), it raises a UsageError ("found no collectors for
    ...") rather than just running the others -- this must be surfaced too, not
    just the "run everything" collection failure above.
    """
    project = tmp_path / "proj"
    project.mkdir()
    (project / "foo.py").write_text("def add(a, b):\n    return a + b\n// not a comment\n")
    (project / "test_foo.py").write_text(
        textwrap.dedent(
            """
            from foo import add

            def test_add():
                assert add(1, 2) == 3
            """
        )
    )

    response = _run_worker(project, {"cmd": "run_tests", "test_ids": ["test_foo.py::test_add"]})

    assert response["results"] == []
    assert response["error"] is not None


def test_worker_error_is_none_on_a_normal_run_with_failures(tmp_path: Path):
    """A run where pytest completes normally but a test fails is NOT the error
    condition this covers -- `error` must stay `None` so a real test failure is
    never misreported as a collection problem.
    """
    project = tmp_path / "proj"
    project.mkdir()
    (project / "test_fail.py").write_text(
        textwrap.dedent(
            """
            def test_boom():
                assert 1 == 2
            """
        )
    )

    response = _run_worker(project, {"cmd": "run_tests", "test_ids": None})

    assert len(response["results"]) == 1
    assert response["results"][0]["passed"] is False
    assert response.get("error") is None


def test_worker_self_heals_when_a_requested_id_no_longer_exists(tmp_path: Path):
    """The real bug this covers: a test gets deleted or renamed in the codebase,
    but the dependency graph on the Rust side still has a stale record of it and
    hands it to the worker as an explicit node ID alongside still-valid IDs.
    pytest treats one unresolvable node ID in a batch as a USAGE_ERROR for the
    *entire* batch, not just the missing one -- so without recovery, a single
    stale ID would permanently break every future selective run that includes
    it. The worker must self-heal: detect that the failure is fully explained
    by IDs that genuinely no longer exist (via a real whole-suite
    `--collect-only` pass, not by parsing pytest's error text), retry with only
    the still-valid IDs, and report back exactly which IDs were confirmed gone
    so the caller can prune them durably.
    """
    project = tmp_path / "proj"
    project.mkdir()
    (project / "test_foo.py").write_text(
        textwrap.dedent(
            """
            def test_add():
                assert 1 + 2 == 3
            """
        )
    )

    # "test_foo.py::test_sub" was never written into the file at all -- from
    # pytest's point of view this is indistinguishable from "used to exist,
    # got deleted": either way, it's an explicit node ID pytest cannot
    # currently resolve.
    response = _run_worker(
        project, {"cmd": "run_tests", "test_ids": ["test_foo.py::test_add", "test_foo.py::test_sub"]}
    )

    assert response["error"] is None, f"a self-healable stale ID must not surface as a hard error: {response}"
    assert response["missing_test_ids"] == ["test_foo.py::test_sub"]
    assert len(response["results"]) == 1
    assert response["results"][0]["id"] == "test_foo.py::test_add"
    assert response["results"][0]["passed"] is True
    assert "test_foo.py::test_add" in response["coverage"]


def test_worker_reports_no_results_and_no_error_when_every_requested_id_is_stale(tmp_path: Path):
    """If EVERY requested ID turns out to be stale, there's nothing left to run
    -- this must behave like the explicit `test_ids: []` case (empty results, no
    error), not like an error and not like "run everything" (an empty arg list
    to pytest.main would do exactly that, which would be a silent, catastrophic
    over-run of an unrelated full suite).
    """
    project = tmp_path / "proj"
    project.mkdir()
    (project / "test_foo.py").write_text(
        textwrap.dedent(
            """
            def test_real():
                assert True
            """
        )
    )

    response = _run_worker(
        project,
        {"cmd": "run_tests", "test_ids": ["test_foo.py::test_gone_one", "test_foo.py::test_gone_two"]},
    )

    assert response["error"] is None
    assert response["results"] == []
    assert response["coverage"] == {}
    assert response["missing_test_ids"] == ["test_foo.py::test_gone_one", "test_foo.py::test_gone_two"]


def test_worker_does_not_treat_a_syntax_error_as_stale_ids(tmp_path: Path):
    """The adversarial case the stale-ID recovery path must get right: a
    requested ID fails not because it's gone, but because a real SyntaxError in
    a file under test blocks collection entirely. The whole-suite
    `--collect-only` recovery pass must ALSO fail in this case (nothing can be
    collected at all), which must be read as "this is not a stale-ID problem,
    something else is genuinely broken" -- falling through to the unchanged
    hard error, not silently swallowing a real bug in the project under test as
    if it were just a deleted test.
    """
    project = tmp_path / "proj"
    project.mkdir()
    # `//` is not a Python comment -- a genuine SyntaxError.
    (project / "foo.py").write_text("def add(a, b):\n    return a + b\n// not a comment\n")
    (project / "test_foo.py").write_text(
        textwrap.dedent(
            """
            from foo import add

            def test_add():
                assert add(1, 2) == 3
            """
        )
    )

    response = _run_worker(project, {"cmd": "run_tests", "test_ids": ["test_foo.py::test_add"]})

    assert response["results"] == []
    assert response["error"] is not None, "a genuine SyntaxError must still surface as a hard error"
    assert response["missing_test_ids"] == [], "a real SyntaxError must never be reported as a pruneable stale ID"


def test_worker_does_not_prune_an_id_when_whole_suite_collection_finds_nothing_at_all(tmp_path: Path):
    """The adversarial case found while hand-tracing the recovery path: a whole-suite
    `--collect-only` pass returning NO_TESTS_COLLECTED (exit code 5, zero items found)
    must NOT be trusted as "every requested ID is confirmed gone," even though a normal
    run treats exit 5 as a legitimate non-error (see the `error` check below in
    `_run_tests`). `mod.py` deliberately does not match pytest's default `python_files`
    discovery glob (`test_*.py` / `*_test.py`), so a whole-suite, no-explicit-IDs
    collection pass finds zero items -- even though `mod.py::test_ok` is a real,
    directly-resolvable, currently-passing test (explicit node IDs bypass the discovery
    glob; whole-suite discovery does not). Confirmed empirically: without this
    exit-code-0-only guard, `test_ok` was reported as "missing" and would have been
    pruned from the graph -- a genuine, real test silently dropped from future
    selection, exactly the failure mode the safety invariant exists to prevent. An
    empty collected set must be treated as "uncertain," not as "confirmed empty":
    fail loud, don't guess.
    """
    project = tmp_path / "proj"
    project.mkdir()
    (project / "mod.py").write_text(
        textwrap.dedent(
            """
            def test_ok():
                assert True
            """
        )
    )

    response = _run_worker(project, {"cmd": "run_tests", "test_ids": ["mod.py::test_ok", "mod.py::test_never_existed"]})

    assert response["error"] is not None, "an empty (NO_TESTS_COLLECTED) whole-suite collection must not confirm anything is stale"
    assert response["missing_test_ids"] == [], "a real, directly-resolvable test must never be pruned off an uncertain collection result"


def test_worker_does_not_prune_a_valid_id_outside_a_configured_testpaths(tmp_path: Path):
    """A second, related adversarial case found during independent review of the
    `python_files`-glob-mismatch fix above: pytest's `testpaths` config only restricts
    *implicit* discovery (per pytest's own documented semantics: "when no specific
    directories, files or test ids are given"). A bare, no-arguments `pytest
    --collect-only` pass respects `testpaths` and silently omits any real, valid,
    currently-passing test that lives outside it -- while still exiting 0, since other
    tests inside `testpaths` were found. That's NOT the NO_TESTS_COLLECTED (exit 5)
    case the previous fix already guards against: this one looks like a complete,
    trustworthy collection by exit code alone, but isn't. An explicit node ID for that
    same outside-`testpaths` test resolves and runs completely fine on its own, exactly
    like the `python_files` case. Without passing an explicit path argument to the
    collect-only pass (bypassing `testpaths` the same way a real selective run's
    explicit IDs already do), `test_outside.py::test_outside` here would be
    incorrectly reported as missing and pruned from the graph -- a real, still-valid
    test silently dropped from future selection.
    """
    project = tmp_path / "proj"
    project.mkdir()
    (project / "pytest.ini").write_text("[pytest]\ntestpaths = subdir\n")
    subdir = project / "subdir"
    subdir.mkdir()
    (subdir / "test_inside.py").write_text(
        textwrap.dedent(
            """
            def test_inside():
                assert True
            """
        )
    )
    (project / "test_outside.py").write_text(
        textwrap.dedent(
            """
            def test_outside():
                assert True
            """
        )
    )

    response = _run_worker(
        project,
        {"cmd": "run_tests", "test_ids": ["test_outside.py::test_outside", "test_outside.py::test_never_existed"]},
    )

    assert response["error"] is None, f"a valid outside-testpaths ID plus one genuinely stale ID should self-heal: {response}"
    assert response["missing_test_ids"] == ["test_outside.py::test_never_existed"], (
        f"the real, outside-testpaths test must never be reported as missing: {response}"
    )
    assert len(response["results"]) == 1
    assert response["results"][0]["id"] == "test_outside.py::test_outside"
    assert response["results"][0]["passed"] is True


def test_worker_reports_empty_missing_test_ids_on_a_normal_selective_run(tmp_path: Path):
    """The common, fast path (a selective run whose IDs are all valid) must not
    even attempt recovery, and must report `missing_test_ids` as an empty list
    (not absent, not null) so the daemon side can treat it uniformly.
    """
    project = tmp_path / "proj"
    project.mkdir()
    (project / "test_two.py").write_text(
        textwrap.dedent(
            """
            def test_a():
                assert True

            def test_b():
                assert True
            """
        )
    )

    response = _run_worker(project, {"cmd": "run_tests", "test_ids": ["test_two.py::test_a"]})

    assert response["missing_test_ids"] == []
    assert response["error"] is None


def test_worker_survives_a_target_repos_strict_filterwarnings_and_coveragerc(tmp_path: Path):
    """Root-caused (see the fix report) against a real fixture shaped like
    `pytest-dev/pluggy`'s actual config: a target repo's own `.coveragerc`
    setting `include=` conflicts with the explicit `source=` this worker's own
    `_CoverageCollectorPlugin` passes to `coverage.Coverage()`. Without
    `config_file=False`, coverage.py auto-discovers that `.coveragerc` (since
    `pytest.main()` runs with CWD = the target project) and warns about the
    conflict from inside `cov.start()`. The target's own `filterwarnings =
    error` (read from ITS OWN pytest.ini) then promotes that warning -- which
    comes from nitro's own instrumentation bookkeeping, not from the test code
    being measured -- into a raised exception, crashing the entire run with
    `INTERNALERROR` before a single test executes. This must not happen: nitro's
    own bookkeeping must be isolated from a target project's strict warning
    policy.
    """
    project = tmp_path / "proj"
    project.mkdir()
    (project / "foo.py").write_text("def add(a, b):\n    return a + b\n")
    (project / "test_foo.py").write_text(
        textwrap.dedent(
            """
            from foo import add

            def test_add():
                assert add(1, 2) == 3
            """
        )
    )
    (project / ".coveragerc").write_text("[run]\ninclude = foo.py\n")
    (project / "pytest.ini").write_text("[pytest]\nfilterwarnings = error\n")

    response = _run_worker(project, {"cmd": "run_tests", "test_ids": None})

    assert response["error"] is None, f"nitro's own instrumentation must not crash under the target's strict config: {response}"
    assert len(response["results"]) == 1
    assert response["results"][0]["passed"] is True
    assert "foo.py" in response["coverage"]["test_foo.py::test_add"]


def test_worker_still_lets_a_real_warning_from_test_code_fail_under_filterwarnings_error(tmp_path: Path):
    """The fix for the strict-`filterwarnings` crash must not change the target
    project's own test semantics -- only isolate NITRO's own instrumentation
    calls (`cov.start()`/`cov.stop()`) from the target's warning policy. A
    warning genuinely raised by the test code itself, under the project's own
    `filterwarnings = error`, must still turn into a real test failure, exactly
    as it would running plain pytest with no nitro involved at all.
    """
    project = tmp_path / "proj"
    project.mkdir()
    (project / "pytest.ini").write_text("[pytest]\nfilterwarnings = error\n")
    (project / "test_warn.py").write_text(
        textwrap.dedent(
            """
            import warnings

            def test_emits_a_warning():
                warnings.warn("a real warning from test code", UserWarning)
                assert True
            """
        )
    )

    response = _run_worker(project, {"cmd": "run_tests", "test_ids": None})

    assert response["error"] is None
    assert len(response["results"]) == 1
    assert response["results"][0]["passed"] is False, (
        "a real warning from the project's own test code under its own filterwarnings=error "
        "must still fail the test -- nitro must not change the target's test semantics"
    )
    assert "UserWarning" in response["results"][0]["failure_detail"]


def test_worker_coverage_paths_are_relative(tmp_path: Path):
    project = tmp_path / "proj"
    project.mkdir()
    (project / "gamma.py").write_text("def gamma():\n    return 1\n")
    (project / "test_gamma.py").write_text(
        textwrap.dedent(
            """
            from gamma import gamma

            def test_gamma():
                assert gamma() == 1
            """
        )
    )

    response = _run_worker(project, {"cmd": "run_tests", "test_ids": None})

    cov = response["coverage"]["test_gamma.py::test_gamma"]
    assert "gamma.py" in cov
    for path in cov:
        assert not path.startswith("/"), f"expected relative path, got {path}"

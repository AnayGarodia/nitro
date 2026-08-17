import json
import os
import subprocess
import sys
import textwrap
from pathlib import Path

import pytest

from nitro_worker import _sysmon_tracer

_THIS_CHECKOUT_PYTHON = str(Path(__file__).resolve().parents[1])


def _worker_env(**overrides) -> dict:
    """Environment for a worker subprocess, pointed at THIS checkout's worker source.

    `python -m nitro_worker` resolves through the ambient environment, which on a
    development machine is an editable install pinned to ONE working copy of this
    repository. Inside a git worktree -- a second working copy -- that is somebody
    else's tree, so these tests would silently exercise a copy of the worker that is
    not the one sitting next to them: a change made here would appear to have no
    effect at all, and a break made elsewhere would fail these tests. (Found the hard
    way, by adding a field to the worker's per-test result and watching it not show
    up.) Prepending this checkout's `python/` directory to PYTHONPATH makes
    `-m nitro_worker` resolve this tree's source ahead of site-packages.
    """
    env = dict(os.environ, **overrides)
    existing = env.get("PYTHONPATH", "")
    env["PYTHONPATH"] = _THIS_CHECKOUT_PYTHON + (os.pathsep + existing if existing else "")
    return env


def _run_worker(project: Path, command: dict, timeout: int = 30, **env_overrides) -> dict:
    proc = subprocess.Popen(
        [sys.executable, "-m", "nitro_worker"],
        cwd=project,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        env=_worker_env(**env_overrides),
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
        env=_worker_env(),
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
        env=_worker_env(),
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
        env=_worker_env(),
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
        env=_worker_env(),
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
    by IDs that genuinely no longer exist (via a real, solo `--collect-only`
    check per originally-requested ID, not by parsing pytest's error text),
    retry with only the still-valid IDs, and report back exactly which IDs
    were confirmed gone so the caller can prune them durably.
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
    """The single-ID version of the adversarial case the stale-ID recovery path
    must get right: the one and only requested ID fails not because it's gone,
    but because a real SyntaxError in a file it imports blocks collection
    entirely. Its own solo `_check_single_id` check must be classified as
    "broken" (via the `pytest_collectreport` `report.failed` signal -- see
    `_check_single_id`'s docstring for why exit code alone can't tell "genuinely
    stale" and "exists but its own collection genuinely errors" apart), not
    "stale" -- falling through to the unchanged hard error, not silently
    swallowing a real bug in the project under test as if it were just a
    deleted test.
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


def test_worker_self_heals_when_a_valid_id_would_have_confused_whole_suite_discovery(tmp_path: Path):
    """History of this exact test, kept in the docstring because it matters for
    understanding the design: an EARLIER version of the recovery path ran one
    whole-suite, no-explicit-IDs `--collect-only` pass and diffed the request
    against it. `mod.py` deliberately does not match pytest's default `python_files`
    discovery glob (`test_*.py` / `*_test.py`), so that whole-suite pass found ZERO
    items (`NO_TESTS_COLLECTED`, exit 5) even though `mod.py::test_ok` is a real,
    directly-resolvable, currently-passing test (explicit node IDs bypass the
    discovery glob; whole-suite discovery does not). That earlier design had to
    special-case exit 5 as "uncertain, don't trust it" to avoid pruning `test_ok` --
    the price of that conservatism was refusing to self-heal at all in this exact
    scenario. The CURRENT design (`_check_single_id`, one solo `--collect-only`
    call per originally-requested ID, each ID as its own explicit target) doesn't
    have this ambiguity in the first place: `mod.py::test_ok`'s own solo check
    resolves it directly (bypassing the glob just like a real selective run would),
    so it's confirmed valid with actual positive evidence, not just "not proven
    stale." This test locks in that the newer, more general mechanism strictly
    improves on the old one here: this case now correctly self-heals instead of
    conservatively refusing to.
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

    assert response["error"] is None, f"mod.py::test_ok is confirmed valid via its own solo check, this should self-heal: {response}"
    assert response["missing_test_ids"] == ["mod.py::test_never_existed"]
    assert len(response["results"]) == 1
    assert response["results"][0]["id"] == "mod.py::test_ok"
    assert response["results"][0]["passed"] is True


def test_worker_does_not_prune_an_id_whose_own_collection_genuinely_errors(tmp_path: Path):
    """The adversarial case the per-ID recovery path must get right, and the reason
    `_check_single_id` cannot rely on exit code alone: confirmed empirically (see the
    fix report) that pytest gives BOTH "this ID genuinely doesn't exist" and "this ID
    exists but its own module has a real collection error" the exact same exit code
    (a UsageError, exit 4) on a solo `--collect-only` check. `bad.py` has a real
    SyntaxError; `bad.py::test_broken_target` genuinely exists as a name in that file
    but can never be collected because the file can't even be imported. Its solo
    check must be classified as "broken" (via the `pytest_collectreport`
    `report.failed` signal), not "stale" -- must NOT be pruned, and must keep the
    whole batch a hard error, even though a DIFFERENT id in the same batch really is
    stale and gets confirmed pruneable regardless (independent, isolated checks).
    """
    project = tmp_path / "proj"
    project.mkdir()
    (project / "test_good.py").write_text(
        textwrap.dedent(
            """
            def test_ok():
                assert True
            """
        )
    )
    (project / "test_broken.py").write_text("def test_broken_target():\n    assert True\n// syntax error\n")

    response = _run_worker(
        project,
        {
            "cmd": "run_tests",
            "test_ids": [
                "test_good.py::test_ok",
                "test_good.py::test_never_existed",
                "test_broken.py::test_broken_target",
            ],
        },
    )

    assert response["error"] is not None, "a genuinely broken (unresolvable-due-to-SyntaxError) ID must keep this a hard error"
    assert response["missing_test_ids"] == ["test_good.py::test_never_existed"], (
        f"the OTHER, genuinely stale ID must still be confirmed and pruned, independent of the broken one: {response}"
    )


def test_worker_does_not_prune_a_valid_id_when_a_broken_conftest_aborts_collection_before_it_starts(tmp_path: Path):
    """A broken `conftest.py` fails during pytest's config/conftest LOADING, before
    the session ever starts -- so none of the collection machinery runs at all: no
    `pytest_collectreport` fires (so there is no `report.failed` to observe), no
    items are collected, and pytest exits 4. That is the EXACT same signal shape a
    genuinely-deleted test ID produces, which means a version of `_check_single_id`
    reading only "was it collected?" and "did a collectreport fail?" reports a real,
    valid, currently-passing test as missing -- and the caller then prunes it out of
    the dependency graph, permanently, with `error: None` and nothing surfaced
    anywhere. That is a silent under-selection, the one failure class this project
    exists to prevent.

    `test_good.py::test_ok` is real, valid, currently-passing, and entirely unrelated
    to the broken conftest. It must never be reported as missing; the run must
    hard-error instead, exactly as it did before the per-ID recovery path existed.
    """
    project = tmp_path / "proj"
    project.mkdir()
    (project / "conftest.py").write_text("import definitely_not_a_real_module_xyz\n")
    (project / "test_good.py").write_text(
        textwrap.dedent(
            """
            def test_ok():
                assert True
            """
        )
    )

    response = _run_worker(project, {"cmd": "run_tests", "test_ids": ["test_good.py::test_ok"]})

    assert response["missing_test_ids"] == [], (
        f"a real, valid test must never be confirmed stale just because a broken conftest.py "
        f"stopped pytest before collection could even begin: {response}"
    )
    assert response["error"] is not None, (
        f"a broken conftest.py is a genuine, unexplained failure and must stay a hard error: {response}"
    )
    assert response["results"] == []


def test_worker_does_not_prune_a_valid_id_hidden_by_a_conftest_that_filters_collected_items(tmp_path: Path):
    """A `conftest.py` that filters `items[:]` in its own `pytest_collection_modifyitems`
    is an ordinary, widely-used pattern. Its implementation can run BEFORE this
    worker's own plugin's `modifyitems` implementation -- pluggy calls every
    registered implementation, but the order is not ours to control -- so a version of
    `_check_single_id` that sourced "was this ID collected?" from `modifyitems` alone
    observed ZERO items for a test that pytest genuinely collected, and confirmed that
    real, valid, currently-passing test as stale.

    `_check_single_id` sources collected IDs from `pytest_itemcollected` instead
    (unioned with `modifyitems`), which fires from pytest's own `genitems` walk before
    any `modifyitems` implementation runs and so cannot be filtered out from under it.

    `test_p.py::test_hidden` is a real test that the conftest filters out of the run;
    `test_p.py::test_gone` is genuinely stale. Only the genuinely stale one may be
    pruned. The filtered-but-real test correctly produces no result (that is what the
    project's own conftest asks for, and exactly what plain pytest would do), but it
    must never be pruned from the graph.
    """
    project = tmp_path / "proj"
    project.mkdir()
    (project / "conftest.py").write_text(
        textwrap.dedent(
            """
            def pytest_collection_modifyitems(config, items):
                items[:] = [i for i in items if "hidden" not in i.nodeid]
            """
        )
    )
    (project / "test_p.py").write_text(
        textwrap.dedent(
            """
            def test_hidden():
                assert True

            def test_vis():
                assert True
            """
        )
    )

    response = _run_worker(
        project, {"cmd": "run_tests", "test_ids": ["test_p.py::test_hidden", "test_p.py::test_gone"]}
    )

    assert "test_p.py::test_hidden" not in response["missing_test_ids"], (
        f"a real test that a conftest merely DESELECTS must never be confirmed stale and pruned: {response}"
    )
    assert response["missing_test_ids"] == ["test_p.py::test_gone"], (
        f"only the genuinely stale ID may be pruned: {response}"
    )


def test_worker_self_heals_when_the_whole_test_file_was_deleted(tmp_path: Path):
    """The other half of the ordinary stale-ID case, and the regression net for
    `_check_single_id`'s "the file does not exist on disk" branch: it isn't only
    single test functions that get deleted, whole test FILES get deleted and renamed
    too, and the graph holds IDs pointing into them just the same.

    When the file is gone, pytest never builds a collector for it at all (it errors
    on the argument itself), so the "pytest collected the containing file" evidence
    `_check_single_id` normally requires is absent -- the file's verified absence
    from disk is what stands in for it. Without that branch this case would fall
    through to a hard error, which is the ORIGINAL bug (a permanently wedged
    selective run) coming back.
    """
    project = tmp_path / "proj"
    project.mkdir()
    (project / "test_kept.py").write_text(
        textwrap.dedent(
            """
            def test_kept():
                assert True
            """
        )
    )
    # test_deleted.py is deliberately never written -- from pytest's point of view
    # identical to a test file that existed when the graph recorded coverage and has
    # since been deleted or renamed.

    response = _run_worker(
        project,
        {"cmd": "run_tests", "test_ids": ["test_kept.py::test_kept", "test_deleted.py::test_gone"]},
    )

    assert response["error"] is None, f"a deleted test FILE must self-heal, not hard-error forever: {response}"
    assert response["missing_test_ids"] == ["test_deleted.py::test_gone"]
    assert len(response["results"]) == 1
    assert response["results"][0]["id"] == "test_kept.py::test_kept"
    assert response["results"][0]["passed"] is True


def test_worker_prunes_only_the_stale_id_when_a_broken_conftest_affects_a_different_subtree(tmp_path: Path):
    """Per-ID isolation, pinned: a broken `conftest.py` in one subdirectory must make
    IDs UNDER that subdirectory inconclusive (never pruned, still a hard error) while
    leaving a genuinely stale ID in a healthy sibling directory independently
    confirmable and pruneable. Confirmed empirically that pytest only preloads the
    conftests along an argument's own path, so a solo check for an ID outside the
    broken subtree reaches collection normally.
    """
    project = tmp_path / "proj"
    project.mkdir()
    (project / "sub").mkdir()
    (project / "sub" / "conftest.py").write_text("import definitely_not_a_real_module_xyz\n")
    (project / "sub" / "test_inside.py").write_text(
        textwrap.dedent(
            """
            def test_inside():
                assert True
            """
        )
    )
    (project / "test_root.py").write_text(
        textwrap.dedent(
            """
            def test_root():
                assert True
            """
        )
    )

    response = _run_worker(
        project,
        {
            "cmd": "run_tests",
            "test_ids": ["sub/test_inside.py::test_inside", "test_root.py::test_gone"],
        },
    )

    assert "sub/test_inside.py::test_inside" not in response["missing_test_ids"], (
        f"an ID blocked by a broken conftest must never be pruned: {response}"
    )
    assert response["missing_test_ids"] == ["test_root.py::test_gone"], (
        f"the genuinely stale ID in the healthy sibling directory is still independently confirmable: {response}"
    )
    assert response["error"] is not None, (
        f"the broken-conftest ID is a real, unresolved problem and must keep this a hard error: {response}"
    )


def test_worker_does_not_prune_a_valid_id_in_a_file_skipped_by_importorskip(tmp_path: Path):
    """`pytest.importorskip("optional_dep")` at module level is one of the most
    common idioms in the Python ecosystem -- it is how a test file that needs an
    optional dependency opts itself out when that dependency isn't installed. It
    raises a module-level `Skipped`, so pytest builds the file's `Module` collector
    (satisfying "pytest reached the file") but the resulting `CollectReport` comes
    back `failed=False, skipped=True`, and no items are collected.

    A classification that only asks "did a collectreport FAIL?" sees no failure, sees
    that the file yielded a collector, and confirms the test stale -- so a real,
    valid test gets pruned out of the dependency graph permanently just because the
    machine running it happens to lack an optional dependency. Nothing about the test
    is gone; only the environment differs. That is inconclusive, and must hard-error.
    """
    project = tmp_path / "proj"
    project.mkdir()
    (project / "test_optional.py").write_text(
        textwrap.dedent(
            """
            import pytest

            dep = pytest.importorskip("definitely_not_a_real_module_xyz")

            def test_uses_optional_dep():
                assert dep is not None
            """
        )
    )

    response = _run_worker(project, {"cmd": "run_tests", "test_ids": ["test_optional.py::test_uses_optional_dep"]})

    assert response["missing_test_ids"] == [], (
        f"a real test in a file skipped for a missing optional dependency must never be "
        f"confirmed stale and pruned: {response}"
    )
    assert response["error"] is not None, (
        f"a module-level skip leaves it genuinely unknown whether the ID exists, so this must "
        f"stay a hard error: {response}"
    )


def test_worker_does_not_prune_a_valid_id_in_a_file_skipped_at_module_level(tmp_path: Path):
    """The explicit form of the same mechanism as the `importorskip` case above:
    `pytest.skip(..., allow_module_level=True)` at the top of a test file. Same
    observable signal shape (Module collector built, `CollectReport.skipped=True`,
    `failed=False`, zero items collected), so it is covered explicitly rather than
    assumed equivalent -- a genuinely stale ID and a module-level-skipped one differ
    ONLY in `report.skipped`.
    """
    project = tmp_path / "proj"
    project.mkdir()
    (project / "test_skipped.py").write_text(
        textwrap.dedent(
            """
            import pytest

            pytest.skip("not supported on this platform", allow_module_level=True)

            def test_real_and_valid():
                assert True
            """
        )
    )

    response = _run_worker(project, {"cmd": "run_tests", "test_ids": ["test_skipped.py::test_real_and_valid"]})

    assert response["missing_test_ids"] == [], (
        f"a real test in a module-level-skipped file must never be confirmed stale: {response}"
    )
    assert response["error"] is not None


def test_worker_still_self_heals_around_an_ordinary_per_test_skip_marker(tmp_path: Path):
    """The other side of the module-level-skip fix, and the reason it is scoped to
    COLLECTION reports rather than to skipping in general: an ordinary
    `@pytest.mark.skip` on a single test is a completely different mechanism. That
    test is still collected normally -- it resolves, `pytest_itemcollected` fires for
    it, and it is classified valid long before any skip signal is consulted; the skip
    only takes effect later, at run time, in its own result.

    So a per-test skip marker must NOT be treated as inconclusive: a genuinely stale
    sibling ID in the same file must still self-heal and prune exactly as it would
    with no skip marker anywhere. Without this test, tightening the skip handling
    could silently disable self-healing for every file that contains a single
    `@pytest.mark.skip`, which is an enormous fraction of real suites.
    """
    project = tmp_path / "proj"
    project.mkdir()
    (project / "test_mark.py").write_text(
        textwrap.dedent(
            """
            import pytest

            @pytest.mark.skip(reason="deliberately skipped, but still a real, collected test")
            def test_marked_skip():
                assert True

            def test_normal():
                assert True
            """
        )
    )

    response = _run_worker(
        project,
        {"cmd": "run_tests", "test_ids": ["test_mark.py::test_marked_skip", "test_mark.py::test_gone"]},
    )

    assert response["error"] is None, (
        f"an ordinary per-test skip marker must not block self-healing: {response}"
    )
    assert response["missing_test_ids"] == ["test_mark.py::test_gone"], (
        f"only the genuinely stale sibling may be pruned; the skip-marked test is real: {response}"
    )
    assert [r["id"] for r in response["results"]] == ["test_mark.py::test_marked_skip"]


def test_worker_self_heals_even_with_an_unrelated_syntax_error_elsewhere_in_the_project(tmp_path: Path):
    """A real improvement over the earlier whole-suite-pass design, confirmed
    empirically and worth locking in with its own test: a genuine SyntaxError in a
    file that is NOT among the requested IDs must no longer block self-healing at
    all. The earlier design's whole-suite collect-only pass would import every file
    in the project to build its collected set, so an unrelated SyntaxError anywhere
    made that whole pass fail and forced a hard error even for IDs that had nothing
    to do with it. Per-ID checking only ever imports what's needed to resolve the
    ONE id being checked, so `test_good.py::test_ok` and
    `test_good.py::test_never_existed` here are checked in complete isolation from
    `test_broken.py`'s unrelated SyntaxError and self-heal cleanly.
    """
    project = tmp_path / "proj"
    project.mkdir()
    (project / "test_good.py").write_text(
        textwrap.dedent(
            """
            def test_ok():
                assert True
            """
        )
    )
    (project / "test_broken.py").write_text("def test_x():\n    assert True\n// syntax error\n")

    response = _run_worker(
        project, {"cmd": "run_tests", "test_ids": ["test_good.py::test_ok", "test_good.py::test_never_existed"]}
    )

    assert response["error"] is None, f"an unrelated SyntaxError elsewhere must not block self-healing: {response}"
    assert response["missing_test_ids"] == ["test_good.py::test_never_existed"]
    assert len(response["results"]) == 1
    assert response["results"][0]["id"] == "test_good.py::test_ok"
    assert response["results"][0]["passed"] is True


def test_worker_self_heals_when_a_valid_id_is_hidden_by_norecursedirs(tmp_path: Path):
    """Same failure class as `testpaths`, found via a further round of adversarial
    review: `norecursedirs` also only restricts *implicit* directory-walk discovery.
    A whole-suite pass would silently omit `hidden/test_inside.py::test_inside`
    while still exiting 0 (other tests are found); its own solo `--collect-only`
    check, with the ID as an explicit target, bypasses `norecursedirs` and resolves
    it directly.
    """
    project = tmp_path / "proj"
    project.mkdir()
    (project / "pytest.ini").write_text("[pytest]\nnorecursedirs = hidden\n")
    hidden = project / "hidden"
    hidden.mkdir()
    (hidden / "test_inside.py").write_text(
        textwrap.dedent(
            """
            def test_inside():
                assert True
            """
        )
    )

    response = _run_worker(
        project, {"cmd": "run_tests", "test_ids": ["hidden/test_inside.py::test_inside", "hidden/test_inside.py::test_gone"]}
    )

    assert response["error"] is None, f"a valid norecursedirs-hidden ID plus one genuinely stale ID should self-heal: {response}"
    assert response["missing_test_ids"] == ["hidden/test_inside.py::test_gone"]
    assert len(response["results"]) == 1
    assert response["results"][0]["id"] == "hidden/test_inside.py::test_inside"
    assert response["results"][0]["passed"] is True


def test_worker_self_heals_when_a_valid_id_is_hidden_by_collect_ignore_glob(tmp_path: Path):
    """Same failure class again, via `conftest.py`'s `collect_ignore_glob` this
    time (a third, independent pytest discovery-config option found to cause it) --
    confirming the per-ID mechanism handles this uniformly too, not via yet another
    special case.
    """
    project = tmp_path / "proj"
    project.mkdir()
    (project / "conftest.py").write_text('collect_ignore_glob = ["hidden2/*"]\n')
    hidden2 = project / "hidden2"
    hidden2.mkdir()
    (hidden2 / "test_inside.py").write_text(
        textwrap.dedent(
            """
            def test_inside():
                assert True
            """
        )
    )

    response = _run_worker(
        project,
        {"cmd": "run_tests", "test_ids": ["hidden2/test_inside.py::test_inside", "hidden2/test_inside.py::test_gone"]},
    )

    assert response["error"] is None, f"a valid collect_ignore_glob-hidden ID plus one genuinely stale ID should self-heal: {response}"
    assert response["missing_test_ids"] == ["hidden2/test_inside.py::test_gone"]
    assert len(response["results"]) == 1
    assert response["results"][0]["id"] == "hidden2/test_inside.py::test_inside"
    assert response["results"][0]["passed"] is True


def test_worker_does_not_prune_a_valid_id_outside_a_configured_testpaths(tmp_path: Path):
    """A second pytest discovery-config option found (after `python_files`) to cause
    the same failure class: pytest's `testpaths` config only restricts *implicit*
    discovery (per pytest's own documented semantics: "when no specific directories,
    files or test ids are given"). A whole-suite, no-explicit-target pass would
    respect `testpaths` and silently omit any real, valid, currently-passing test
    that lives outside it, while still exiting 0 (other tests inside `testpaths`
    were found) -- indistinguishable from a complete, trustworthy collection by exit
    code alone. `test_outside.py::test_outside`'s own solo `_check_single_id` check,
    with the ID as an explicit target, bypasses `testpaths` the same way a real
    selective run's explicit IDs already do (confirmed empirically), and resolves it
    correctly.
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


def test_worker_coexists_with_a_target_repo_that_runs_its_own_coverage(tmp_path: Path):
    """coverage.py keeps ONE global stack of active collectors: starting an instance
    pauses the one beneath it, and `Collector.stop()` asserts that the instance being
    stopped is the one currently on top. So nitro's own coverage instance has to be
    strictly nested inside any other coverage instance alive in the same pytest
    session -- started after it, stopped before it.

    Nitro's own tracer now starts at `pytest_load_initial_conftests` (see that hook's
    docstring in the worker), so this test's target starts its OWN coverage from that
    same early hook too, `tryfirst=True` like nitro's -- matching real pytest-cov
    (7.1.0), which registers its own `pytest_load_initial_conftests` impl the same way
    and starts its collector synchronously inside it. That is the realistic shape this
    test exists to pin: a target repo running `--cov` (or an equally early hand-rolled
    setup) at the same time as nitro.

    The failure mode this actually pins, reproduced by mutating the worker and rerunning
    this test: stopping nitro's instance too late -- after `pytest.main()` returns rather
    than inside the run loop -- leaves it on top when the target stops its own, tripping
    that assertion and turning the entire run into an INTERNALERROR (pytest exit code 3).
    Deleting the `pytest_runtestloop` bracketing from the worker makes this test fail
    exactly that way, both against the conftest below and against a real pytest-cov 7.1.0
    install driving a repo with `--cov=.` in its `pytest.ini`.

    The mirror-image failure -- starting nitro's instance before the target's, leaving
    nitro's PAUSED beneath it so every test comes back touching no files -- is the reason
    this test asserts on per-test coverage CONTENT and not just on `error is None`: that
    one is silent by construction, so an outcome-only assertion would sail straight past
    it. It is guarded against rather than currently reproducible: both this conftest and
    real pytest-cov register their early hookimpl before nitro's own plugin object is
    even constructed by `pytest.main(plugins=[plugin])`, and empirically (both here and
    against real pytest-cov 7.1.0) nitro's tryfirst impl still lands after theirs, which
    is what keeps nitro nested inside rather than the other way around. A target that
    instead starts its own collector LATER than this hook (e.g. from `pytest_configure`)
    is a different, now-unsupported shape -- see
    `test_worker_aborts_cleanly_rather_than_silently_reporting_incomplete_coverage`
    for what happens to it, deliberately.
    """
    project = tmp_path / "proj"
    project.mkdir()
    (project / "conftest.py").write_text(
        textwrap.dedent(
            """
            import coverage
            import pytest

            _target_own_cov = coverage.Coverage(data_file=None, config_file=False)

            @pytest.hookimpl(tryfirst=True)
            def pytest_load_initial_conftests(early_config, parser, args):
                _target_own_cov.start()

            @pytest.hookimpl(hookwrapper=True)
            def pytest_runtestloop(session):
                yield
                _target_own_cov.stop()
            """
        )
    )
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

    assert response["error"] is None, (
        f"a target repo running its own coverage must not break nitro's run: {response}"
    )
    assert len(response["results"]) == 2
    coverage_map = response["coverage"]
    alpha_cov = coverage_map["test_iso.py::test_uses_alpha"]
    beta_cov = coverage_map["test_iso.py::test_uses_beta"]
    assert "alpha.py" in alpha_cov, (
        f"nitro recorded nothing for this test -- its collector was almost certainly "
        f"paused by the target's own coverage instance: {coverage_map}"
    )
    assert "beta.py" not in alpha_cov
    assert "beta.py" in beta_cov
    assert "alpha.py" not in beta_cov


def test_worker_aborts_cleanly_rather_than_silently_reporting_incomplete_coverage(tmp_path: Path):
    """A target that starts its OWN coverage.py collector LATER than
    `pytest_load_initial_conftests` -- from `pytest_configure`, here -- becomes the
    new top of coverage.py's collector stack and pauses nitro's, which started
    earlier (see that hook's docstring in the worker for why nitro now starts there).
    Nitro's own `.stop()` call at the end of the run then finds it is no longer on
    top and gets a plain `AssertionError` from `Collector.stop()`, which
    `_stop_coverage` catches and turns into `core_error` rather than letting it
    propagate into an opaque INTERNALERROR.

    The whole run must abort with a clear message, not report per-test coverage as if
    it were complete: the tests still ran and passed, but everything nitro would have
    measured while paused is simply missing, which is the exact silent
    under-attribution this project exists to prevent, so it is surfaced as `error`
    rather than as (wrong) `coverage`/`results` data.

    This is a real, intentional trade-off from moving nitro's tracer earlier to fix
    conftest-imported modules (`test_worker_reports_import_time_code_a_conftest_module_import_executes`):
    a target with its own EARLY (pytest-cov-shaped) coverage setup still coexists fine
    (the test above); one with a LATER, unusual setup now gets a clean abort instead of
    silent data loss.
    """
    project = tmp_path / "proj"
    project.mkdir()
    (project / "conftest.py").write_text(
        textwrap.dedent(
            """
            import coverage
            import pytest

            _target_own_cov = coverage.Coverage(data_file=None, config_file=False)

            def pytest_configure(config):
                _target_own_cov.start()

            @pytest.hookimpl(hookwrapper=True)
            def pytest_runtestloop(session):
                yield
                _target_own_cov.stop()
            """
        )
    )
    (project / "test_iso.py").write_text(
        textwrap.dedent(
            """
            def test_passes():
                assert True
            """
        )
    )

    # Under the default sys.monitoring tracer this shape simply coexists:
    # nitro is not on coverage.py's collector stack at all, so the target's
    # collector cannot pause it, and the run completes with full data. Only
    # true when the interpreter has sys.monitoring at all (3.12+) -- below
    # that, "default" already means the ctrace fallback exercised below.
    if _sysmon_tracer.available():
        fast = _run_worker(project, {"cmd": "run_tests", "test_ids": None})
        assert fast["error"] is None, (
            f"the sys.monitoring tracer must coexist with a late-starting external "
            f"collector rather than conflict with it: {fast}"
        )
        assert fast["coverage"]["test_iso.py::test_passes"], fast["coverage"]

    # The coverage.py fallback path IS on that stack, and a later-starting
    # collector pauses it for the whole run -- there the clean abort is the
    # only honest answer.
    response = _run_worker(
        project, {"cmd": "run_tests", "test_ids": None}, NITRO_TRACER="ctrace"
    )
    assert response["error"] is not None, (
        f"a later-starting external collector must abort the ctrace-path run, not "
        f"silently report incomplete coverage: {response}"
    )
    assert response["results"] == []
    assert response["coverage"] == {}


def test_worker_reports_import_time_code_in_import_coverage(tmp_path: Path):
    """Pins the `pytest_sessionstart` fix: tracing must start before collection,
    so a function CALLED from module-level code (not just the module-level
    statement itself) is measured and reported back under `import_coverage`,
    keyed by file, even though no test's coverage context was ever open while
    it ran. Before that fix, tracing only started at `pytest_runtestloop` --
    after collection -- so this line was never recorded anywhere at all, and
    `import_coverage` for this file would come back without it (or absent
    entirely).
    """
    project = tmp_path / "proj"
    project.mkdir()
    (project / "helper.py").write_text(
        textwrap.dedent(
            """
            def compute():
                return 1 + 1

            RESULT = compute()  # runs at import/collection time, in no test's context
            """
        )
    )
    (project / "test_uses_helper.py").write_text(
        textwrap.dedent(
            """
            from helper import RESULT

            def test_result():
                assert RESULT == 2
            """
        )
    )

    response = _run_worker(project, {"cmd": "run_tests", "test_ids": None})

    assert response["error"] is None
    assert len(response["results"]) == 1
    assert response["results"][0]["passed"] is True
    import_coverage = response["import_coverage"]
    assert "helper.py" in import_coverage, (
        f"helper.py's import-time execution was not recorded at all: {import_coverage}"
    )
    # Line 2 is `return 1 + 1`, inside `compute()` -- only reachable if tracing
    # was active before collection ran `RESULT = compute()`.
    assert 2 in import_coverage["helper.py"], (
        f"compute()'s body must be measured as import-time-executed: {import_coverage}"
    )


def test_worker_reports_import_time_code_a_conftest_module_import_executes(tmp_path: Path):
    """Pins the `pytest_load_initial_conftests` fix: tracing must start before
    conftest.py itself loads, not merely before collection.

    `conftest.py` importing project code at its own module level -- to build a
    fixture from it, here -- is an ordinary shape, and pytest loads every
    conftest.py via `pytest_load_initial_conftests`, which fires BEFORE
    `pytest_configure`/`pytest_sessionstart`. Before this fix, nitro's tracer
    started at `pytest_sessionstart`, so `helper.py`'s module-level `compute()`
    call -- executed while `conftest.py` itself is being imported -- ran with no
    tracer active at all, and `import_coverage` for `helper.py` came back
    without it, or absent entirely: the exact shape that made a real fixture
    (arrow) reselect all 306 tests covering `arrow/arrow.py` on a no-op trailing
    comment, because `file_import_regions` absence is treated as "uncertain"
    (see `graph.rs`), forcing full-file-granularity fallback forever.
    """
    project = tmp_path / "proj"
    project.mkdir()
    (project / "helper.py").write_text(
        textwrap.dedent(
            """
            def compute():
                return 1 + 1

            RESULT = compute()  # runs while conftest.py is being imported
            """
        )
    )
    (project / "conftest.py").write_text(
        textwrap.dedent(
            """
            import pytest
            import helper

            @pytest.fixture
            def result():
                return helper.RESULT
            """
        )
    )
    (project / "test_uses_result.py").write_text(
        textwrap.dedent(
            """
            def test_result(result):
                assert result == 2
            """
        )
    )

    response = _run_worker(project, {"cmd": "run_tests", "test_ids": None})

    assert response["error"] is None
    assert len(response["results"]) == 1
    assert response["results"][0]["passed"] is True
    import_coverage = response["import_coverage"]
    assert "helper.py" in import_coverage, (
        f"helper.py's import-time execution via conftest.py was not recorded: {import_coverage}"
    )
    assert 2 in import_coverage["helper.py"], (
        f"compute()'s body must be measured as import-time-executed: {import_coverage}"
    )


def test_worker_attributes_a_shared_helper_to_every_test_that_uses_it(tmp_path: Path):
    """Two tests that both call the SAME helper must BOTH report the helper's file.

    Every other coverage-asserting test in this suite gives each test its own exclusive
    source file, which left this entire bug class unreachable: "the first and only test
    to touch a file gets credit for it" is a strictly weaker property than "every test
    that touches a file gets credit for it", and only the weaker one was ever asserted.
    A shared helper is the overwhelmingly common shape in a real repo.

    The gap was not hypothetical. Per-test attribution is collected via coverage.py's
    dynamic contexts, and on CPython >= 3.14 coverage.py defaults to `core=sysmon`,
    which does not support them: `sysmon_line_lines()` records a line and then returns
    DISABLE, permanently stopping LINE events for it, so the first test to run a line
    gets credit and every later test running the same line records nothing. On this
    repo's own dev venv (3.14.6) that made `test_b` below come back WITHOUT `helper.py`
    while `test_a` had it -- `error` None, nothing logged, 33/33 tests still green.

    That direction is what makes it serious rather than merely inaccurate. The daemon
    adds every reported file to `known_files`, so the helper is "known" via `test_a`;
    the graph's "changed file has no coverage data, run everything" fallback therefore
    never fires, and editing the helper selects only `test_a`. `test_b` is silently
    dropped from a run reported to the user as a normal selective run.

    The worker now pins the core to a context-capable one and verifies the capability
    rather than trusting it. This test is what keeps that honest: it is red against the
    default core on 3.14+ and green with the pin.
    """
    project = tmp_path / "proj"
    project.mkdir()
    (project / "helper.py").write_text(
        textwrap.dedent(
            """
            def shared(x):
                y = x + 1
                return y
            """
        )
    )
    (project / "test_shared.py").write_text(
        textwrap.dedent(
            """
            from helper import shared

            def test_a():
                assert shared(1) == 2

            def test_b():
                assert shared(2) == 3
            """
        )
    )

    response = _run_worker(project, {"cmd": "run_tests", "test_ids": None})

    assert response["error"] is None, response
    assert len(response["results"]) == 2
    coverage_map = response["coverage"]
    for nodeid in ("test_shared.py::test_a", "test_shared.py::test_b"):
        assert "helper.py" in coverage_map[nodeid], (
            f"{nodeid} did not report the shared helper it calls. Per-test attribution "
            f"is silently incomplete -- editing helper.py would not select this test: "
            f"{coverage_map}"
        )


def test_worker_attributes_a_shared_helper_even_if_the_target_env_forces_sysmon(tmp_path: Path):
    """The context-capable core must win over a target environment that exports
    `COVERAGE_CORE=sysmon`.

    nitro runs inside whatever environment the target repo is developed in, and
    `COVERAGE_CORE` is an ordinary thing for a repo to set (it is how you opt into the
    faster `sys.monitoring` backend on 3.12/3.13, where it is not yet the default). If
    that variable could still steer nitro's own bookkeeping onto a core that cannot
    record dynamic contexts, the fix in `_ensure_coverage_started` would hold only for
    environments that happen not to set it.

    Setting `cov.config.core` after `Coverage()` is constructed is what makes this work:
    it lands after coverage.py has already read the environment, so it overrides rather
    than races it. This test pins that ordering, which is otherwise invisible.
    """
    project = tmp_path / "proj"
    project.mkdir()
    (project / "helper.py").write_text("def shared(x):\n    y = x + 1\n    return y\n")
    (project / "test_shared.py").write_text(
        textwrap.dedent(
            """
            from helper import shared

            def test_a():
                assert shared(1) == 2

            def test_b():
                assert shared(2) == 3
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
        env=_worker_env(COVERAGE_CORE="sysmon"),
    )
    stdout, stderr = proc.communicate(
        json.dumps({"cmd": "run_tests", "test_ids": None}) + "\n", timeout=60
    )
    lines = [l for l in stdout.strip().splitlines() if l.strip()]
    assert lines, f"worker produced no stdout output; stderr:\n{stderr}"
    response = json.loads(lines[-1])

    assert response["error"] is None, response
    coverage_map = response["coverage"]
    for nodeid in ("test_shared.py::test_a", "test_shared.py::test_b"):
        assert "helper.py" in coverage_map[nodeid], (
            f"COVERAGE_CORE=sysmon in the target environment defeated nitro's core "
            f"pin, so {nodeid} lost the helper it calls: {coverage_map}"
        )


def test_worker_attributes_coverage_correctly_on_every_command_in_one_process(tmp_path: Path):
    """Per-test coverage must stay correct on the SECOND and THIRD command sent to an
    already-running worker, not just the first.

    This covers the seam that the switch to one long-lived `Coverage()` per invocation
    moved. A tracer now outlives every individual test in a run and is torn down once
    per command rather than once per test, so "is a fresh, correctly-scoped measurement
    established for each new command in this persistent process?" became a property of
    the per-invocation teardown rather than something each test re-established for
    itself. The two existing multi-command tests drive several commands through one
    worker but assert only on pass/fail and on stdout framing -- neither one looks at
    the coverage map at all, so per-command attribution had no test.

    Deliberately not claimed here: that this catches a *leaked* tracer. It doesn't.
    Removing both `_stop_coverage()` calls and driving eight consecutive commands
    through one worker was measured to produce correct attribution and a clean exit
    every time -- coverage.py's collector stack simply tolerates the leak, with each
    newly-started instance on top recording correctly for its own run. The stops are
    right, but they are hygiene, not the thing under test here.
    """
    project = tmp_path / "proj"
    project.mkdir()
    (project / "one.py").write_text("def one():\n    return 1\n")
    (project / "two.py").write_text("def two():\n    return 2\n")
    (project / "test_pair.py").write_text(
        textwrap.dedent(
            """
            from one import one
            from two import two

            def test_one():
                assert one() == 1

            def test_two():
                assert two() == 2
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
        env=_worker_env(),
    )
    try:
        def send(command):
            proc.stdin.write(json.dumps(command) + "\n")
            proc.stdin.flush()
            line = proc.stdout.readline()
            assert line, "expected exactly one JSON line back from the worker"
            return json.loads(line)

        r1 = send({"cmd": "run_tests", "test_ids": ["test_pair.py::test_one"]})
        assert r1["error"] is None
        assert "one.py" in r1["coverage"]["test_pair.py::test_one"]
        assert "two.py" not in r1["coverage"]["test_pair.py::test_one"]

        r2 = send({"cmd": "run_tests", "test_ids": ["test_pair.py::test_two"]})
        assert r2["error"] is None
        assert "two.py" in r2["coverage"]["test_pair.py::test_two"], (
            "second command in the same worker process lost per-test coverage -- the "
            f"first command's tracer was probably never stopped: {r2['coverage']}"
        )
        assert "one.py" not in r2["coverage"]["test_pair.py::test_two"]

        r3 = send({"cmd": "run_tests", "test_ids": None})
        assert r3["error"] is None
        assert len(r3["results"]) == 2
        assert "one.py" in r3["coverage"]["test_pair.py::test_one"]
        assert "two.py" not in r3["coverage"]["test_pair.py::test_one"]
        assert "two.py" in r3["coverage"]["test_pair.py::test_two"]
        assert "one.py" not in r3["coverage"]["test_pair.py::test_two"]
    finally:
        proc.stdin.close()
        proc.wait(timeout=30)
        assert proc.returncode == 0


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


def test_worker_reports_whether_each_test_actually_executed(tmp_path: Path):
    """`passed` alone cannot distinguish "ran and passed" from "never ran".

    A skipped test produces no failed report, so it is reported as passing -- which is
    the right answer for the run summary and the wrong one for nitro's result cache,
    which may only ever suppress a future run on evidence that the test really
    executed and passed. `executed` is that evidence. Without it, a test skipped for a
    missing optional dependency would be cached as a confirmed pass, and installing
    that dependency -- a change no content hash can see -- would leave nitro reporting
    it as passing without ever running it.

    Covers all three shapes at once: a real pass, a real failure (which did execute),
    and the skip forms that did not. `xfail` is included because pytest reports an
    expected failure as skipped at the call phase, and it likewise never produced a
    genuine verdict.
    """
    project = tmp_path / "proj"
    project.mkdir()
    (project / "test_shapes.py").write_text(
        textwrap.dedent(
            """
            import pytest

            def test_real_pass():
                assert True

            def test_real_failure():
                assert False

            @pytest.mark.skip(reason="never runs")
            def test_marked_skip():
                assert True

            @pytest.mark.skipif(True, reason="never runs either")
            def test_conditional_skip():
                assert True

            @pytest.mark.xfail
            def test_expected_failure():
                assert False
            """
        )
    )

    response = _run_worker(project, {"cmd": "run_tests", "test_ids": None})
    by_id = {r["id"]: r for r in response["results"]}

    assert by_id["test_shapes.py::test_real_pass"]["executed"] is True
    assert by_id["test_shapes.py::test_real_pass"]["passed"] is True

    assert by_id["test_shapes.py::test_real_failure"]["executed"] is True, (
        "a test that ran and failed did execute -- `executed` is about whether the body ran, "
        f"not about the verdict: {by_id['test_shapes.py::test_real_failure']}"
    )
    assert by_id["test_shapes.py::test_real_failure"]["passed"] is False

    for skipped_id in (
        "test_shapes.py::test_marked_skip",
        "test_shapes.py::test_conditional_skip",
        "test_shapes.py::test_expected_failure",
    ):
        result = by_id[skipped_id]
        assert result["passed"] is True, f"a skipped test reports as passing: {result}"
        assert result["executed"] is False, (
            f"a test that never ran its body must not be reported as having executed, or nitro's "
            f"result cache would treat a skip as a confirmed pass: {result}"
        )


def test_worker_reports_the_line_numbers_each_test_executed_not_just_the_file(tmp_path: Path):
    """Per-test coverage must carry LINE NUMBERS, per file, not merely file names.

    This is what lets the daemon tell "this file changed" apart from "this file
    changed somewhere this test can reach". Without it, appending a comment to a
    module re-runs every test that has ever executed a line in it -- which is
    exactly what nitro used to do, and what made it benchmark several times slower
    than pytest-testmon on a session of inert edits.

    The assertions are on the EXACT lines, not on "some lines were reported": a
    plausible-but-wrong implementation (reporting every executable line in the
    file rather than the ones this test's own context executed) would satisfy any
    weaker check while destroying the per-test attribution the whole graph is
    built on. `alpha` and `beta` live in one file precisely so that a test calling
    only `alpha` must come back with only `alpha`'s lines.
    """
    project = tmp_path / "proj"
    project.mkdir()
    # 1 def alpha(n):
    # 2     total = n + 1
    # 3     return total
    # 4
    # 5
    # 6 def beta(n):
    # 7     return n - 1
    (project / "lib.py").write_text(
        "def alpha(n):\n    total = n + 1\n    return total\n\n\ndef beta(n):\n    return n - 1\n"
    )
    (project / "test_lib.py").write_text(
        textwrap.dedent(
            """
            from lib import alpha

            def test_alpha():
                assert alpha(1) == 2
            """
        )
    )

    response = _run_worker(project, {"cmd": "run_tests", "test_ids": None})

    assert response["error"] is None, response
    covered = response["coverage"]["test_lib.py::test_alpha"]
    assert isinstance(covered, dict), (
        f"coverage must map each file to its executed lines, got {covered!r}"
    )
    assert covered["lib.py"] == [2, 3], (
        "only the body of the function this test actually called may be reported -- "
        f"the def lines run at import, and beta is never called: {covered}"
    )
    # The test file itself is covered too, and its own lines must be reported the
    # same way, since a test file is just another file the graph tracks.
    assert covered["test_lib.py"], covered


def _find_pyc_files(root: Path):
    return [p for p in root.rglob("*.pyc")]


def test_worker_writes_bytecode_cache_under_dot_nitro_not_the_target_tree(tmp_path: Path):
    """The whole point of `sys.pycache_prefix` pointing at `.nitro/pycache`: this
    worker's own bytecode caching must never write a `__pycache__` into the target
    project's own working tree (a repo nitro doesn't own), and nitro's cache must land
    somewhere the target project can trivially keep out of its own commits.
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

    response = _run_worker(project, {"cmd": "run_tests", "test_ids": None})
    assert response["results"][0]["passed"] is True

    assert not list(project.rglob("__pycache__")), (
        "this worker must never write a __pycache__ directory into the target "
        "project's own tree"
    )

    pycache_dir = project / ".nitro" / "pycache"
    assert pycache_dir.is_dir(), "expected nitro's own bytecode cache directory to exist"
    assert (pycache_dir / ".gitignore").read_text() == "*\n", (
        "the cache directory must self-gitignore so it can never be accidentally "
        "committed by the target project"
    )

    pyc_files = _find_pyc_files(pycache_dir)
    assert any(p.name.startswith("foo.") for p in pyc_files), (
        f"expected a cached bytecode file for foo.py (a plain source module) under "
        f".nitro/pycache: found {pyc_files}"
    )
    # test_foo.py goes through pytest's own assertion-rewrite hook, not plain
    # SourceFileLoader, and that hook is never turned on (sys.dont_write_bytecode
    # stays True) -- so it must NOT show up in nitro's own hash-based cache.
    assert not any(p.name.startswith("test_foo.") for p in pyc_files), (
        f"test files go through pytest's own assertion-rewrite cache, not this "
        f"worker's CHECKED_HASH cache, and that cache must stay off: found {pyc_files}"
    )


def test_worker_reuses_cached_bytecode_across_invocations_with_no_source_changes(tmp_path: Path):
    """Not just "still correct" -- actually reused. A second `run_tests` command sent
    to the same persistent worker, with nothing edited in between, must leave the
    cached bytecode file's inode and mtime untouched, proving the second invocation
    took the validate-and-reuse fast path rather than rewriting the cache.

    Comparing the file's CONTENT (bytes) instead would not prove this: recompiling
    unchanged source deterministically produces byte-identical bytecode, so an
    implementation that recompiles on every single invocation regardless of staleness
    would pass a bytes-equality check too, without actually reusing anything. Inode and
    mtime, by contrast, only stay put if the file was never rewritten at all --
    `importlib`'s own cache write path (`_write_atomic`) writes to a temp file and
    `os.replace()`s it into place, which always produces a NEW inode, so any rewrite,
    even one that happens to produce identical bytes, is observable here.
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

    proc = subprocess.Popen(
        [sys.executable, "-m", "nitro_worker"],
        cwd=project,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        bufsize=1,
        env=_worker_env(),
    )
    try:
        def send(command):
            proc.stdin.write(json.dumps(command) + "\n")
            proc.stdin.flush()
            line = proc.stdout.readline()
            assert line, "expected exactly one JSON line back from the worker"
            return json.loads(line)

        r1 = send({"cmd": "run_tests", "test_ids": ["test_foo.py::test_add"]})
        assert r1["results"][0]["passed"] is True

        pyc_files = _find_pyc_files(project / ".nitro" / "pycache")
        foo_pyc = next(p for p in pyc_files if p.name.startswith("foo."))
        stat_after_first_run = foo_pyc.stat()

        r2 = send({"cmd": "run_tests", "test_ids": ["test_foo.py::test_add"]})
        assert r2["results"][0]["passed"] is True

        stat_after_second_run = foo_pyc.stat()
        assert stat_after_second_run.st_ino == stat_after_first_run.st_ino, (
            "the cached bytecode file was replaced (new inode) even though foo.py's "
            "source did not change -- it should have been reused, not rewritten"
        )
        assert stat_after_second_run.st_mtime_ns == stat_after_first_run.st_mtime_ns, (
            "the cached bytecode file's mtime changed even though foo.py's source did "
            "not -- it should have been reused, not rewritten"
        )
    finally:
        proc.stdin.close()
        proc.wait(timeout=30)


def test_worker_bytecode_cache_recompiles_after_a_same_second_edit(tmp_path: Path):
    """The single most important test in this feature: the exact bug the surrounding
    code (`sys.dont_write_bytecode`'s docstring, `_pyc_is_fresh`) is written to avoid.

    CPython's default .pyc validation truncates the source mtime to whole seconds. Two
    edits landing in the same wall-clock second -- pinned here explicitly with
    `os.utime`, rather than hoping for a race, so this test is not flaky -- produce an
    identical truncated-mtime (and, since both file bodies are the same length here,
    identical size) cache key under TIMESTAMP-mode validation, which would fool a
    naive bytecode cache into serving the pre-edit code. This asserts the NEW content's
    behavior is what actually executes, proving the cache is keyed on source content
    (via CHECKED_HASH), not on mtime/size.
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
        env=_worker_env(),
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

        mtime_before_edit = foo.stat().st_mtime

        # Same length body -- "1" vs "2" -- so size is identical too, and the mtime is
        # pinned to the exact same value the pre-edit file had. Under TIMESTAMP-mode
        # validation this is indistinguishable from "unchanged".
        foo.write_text("def val():\n    return 2\n")
        os.utime(foo, (mtime_before_edit, mtime_before_edit))
        assert foo.stat().st_mtime == mtime_before_edit
        assert foo.stat().st_size == len("def val():\n    return 1\n")

        r2 = send({"cmd": "run_tests", "test_ids": ["test_foo.py::test_val"]})
        assert r2["results"][0]["passed"] is False, (
            "worker served stale (pre-edit) bytecode after a same-second, same-size "
            "edit -- the exact mtime-collision bug this cache must be immune to"
        )
    finally:
        proc.stdin.close()
        proc.wait(timeout=30)


def test_worker_precompile_helper_never_trusts_a_same_second_mtime_collision(tmp_path: Path):
    """Unit-level companion to the end-to-end test above, exercising
    `_pyc_is_fresh`/`_precompile_if_stale` directly rather than through a whole worker
    subprocess -- pins down the exact mechanism, not just the observable end result.

    Runs `_precompile_if_stale`/`_pyc_is_fresh` in a SEPARATE subprocess rather than
    importing `nitro_worker.__main__` into this test process directly: that module
    globally monkeypatches `importlib.machinery.SourceFileLoader.get_code` and derives
    `sys.pycache_prefix` from `os.getcwd()` as a side effect of being imported at all
    (see the top of `__main__.py`) -- importing it here, in the same process running
    the rest of this test suite, would leak both of those into every other test that
    runs afterward in this session.
    """
    project = tmp_path / "proj"
    project.mkdir()
    mod = project / "modx.py"
    pinned_mtime = 1_700_000_000
    mod.write_text("def val():\n    return 1\n")
    os.utime(mod, (pinned_mtime, pinned_mtime))

    script = textwrap.dedent(
        """
        import importlib.util, marshal, os, sys
        from nitro_worker import __main__ as worker_main

        mod = sys.argv[1]
        cache_path = importlib.util.cache_from_source(mod)

        worker_main._precompile_if_stale(mod)
        assert os.path.exists(cache_path)
        assert worker_main._pyc_is_fresh(mod, cache_path)

        with open(mod, "w") as f:
            f.write("def val():\\n    return 2\\n")
        os.utime(mod, ({pinned_mtime}, {pinned_mtime}))
        assert int(os.stat(mod).st_mtime) == {pinned_mtime}

        assert not worker_main._pyc_is_fresh(mod, cache_path), (
            "a same-second, content-changed edit must never be reported as fresh"
        )

        worker_main._precompile_if_stale(mod)
        assert worker_main._pyc_is_fresh(mod, cache_path)

        # And the recompiled cache actually reflects the NEW content when executed --
        # marshal.load here is safe: `cache_path` is a .pyc this SAME process just
        # wrote a few lines above via `_precompile_if_stale` -> `py_compile.compile`,
        # in a throwaway pytest tmp_path directory, not data from any untrusted
        # source. This is exactly what `importlib` itself does internally to load any
        # .pyc.
        namespace = {{}}
        with open(cache_path, "rb") as f:
            f.read(16)  # skip the pyc header (magic + flags + hash)
            code = marshal.load(f)
        exec(code, namespace)
        assert namespace["val"]() == 2
        print("OK")
        """.format(pinned_mtime=pinned_mtime)
    )
    result = subprocess.run(
        [sys.executable, "-c", script, str(mod)],
        cwd=project,
        capture_output=True,
        text=True,
        env=_worker_env(),
        timeout=30,
    )
    assert result.returncode == 0 and "OK" in result.stdout, (
        f"stdout:\n{result.stdout}\nstderr:\n{result.stderr}"
    )


def test_worker_prunes_orphaned_pycs_but_keeps_live_ones_on_startup(tmp_path: Path):
    """The cache must track the set of LIVE source paths: a pyc whose source file no
    longer exists gets swept on the next worker spawn, while a pyc for a source that
    still exists -- and anything the sweep cannot positively map back to a source
    path -- survives untouched. The orphan here is planted by hand (a copy of a real
    pyc under a name whose mirrored source never existed) rather than by deleting a
    module the test suite imports, so run 2 exercises the sweep and a passing test
    run in the same spawn.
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

    response = _run_worker(project, {"cmd": "run_tests", "test_ids": None})
    assert response["results"][0]["passed"] is True

    pycache_dir = project / ".nitro" / "pycache"
    foo_pyc = next(p for p in _find_pyc_files(pycache_dir) if p.name.startswith("foo."))

    # An orphan in foo's own directory: same conforming name shape, but the
    # mirrored source ("ghost.py" next to foo.py) never existed.
    ghost_pyc = foo_pyc.with_name(foo_pyc.name.replace("foo.", "ghost.", 1))
    ghost_pyc.write_bytes(foo_pyc.read_bytes())
    # An orphan in a directory the sweep will empty out entirely: both the pyc
    # and its now-useless directory chain must be gone afterwards.
    nested_dir = pycache_dir / "no" / "such" / "tree"
    nested_dir.mkdir(parents=True)
    nested_orphan = nested_dir / foo_pyc.name
    nested_orphan.write_bytes(foo_pyc.read_bytes())
    # A file the sweep cannot map back to a source path: not ours to judge, stays.
    unmapped = foo_pyc.parent / "not-a-cache-name.pyc"
    unmapped.write_bytes(b"junk")

    response = _run_worker(project, {"cmd": "run_tests", "test_ids": None})
    assert response["results"][0]["passed"] is True

    assert not ghost_pyc.exists(), "orphaned pyc (source never existed) must be swept"
    assert not nested_dir.exists(), (
        "a directory emptied by the sweep must be removed, not left as litter"
    )
    assert foo_pyc.exists(), "pyc whose source still exists must survive the sweep"
    assert unmapped.exists(), (
        "a file source_from_cache cannot map back must be left alone"
    )
    assert (pycache_dir / ".gitignore").exists(), (
        "the sweep must never eat the cache's own .gitignore"
    )


# ---------------------------------------------------------------------------
# The `collect_only` probe: what a "run everything" fallback would execute.
#
# The probe exists so the daemon can partition a full-suite safety-fallback run
# across a pool instead of running it on one worker. Its whole value rests on one
# property -- the list it returns is exactly what a `test_ids: None` run would
# execute -- and on one safety rule: when it cannot establish that, it says so,
# and the caller runs sequentially instead of partitioning on a bad list.
# ---------------------------------------------------------------------------


def _collect(project: Path, timeout: int = 60) -> dict:
    return _run_worker(project, {"cmd": "run_tests", "test_ids": None, "collect_only": True}, timeout)


def test_collect_only_returns_exactly_what_a_full_run_executes(tmp_path: Path):
    """THE property the whole feature rests on, asserted against ground truth --
    the real result set of a real `test_ids: null` run of the same project, not a
    hand-written expectation.

    The fixture is deliberately awkward in the ways that break naive collection:
    tests spread over several files, a parametrized test (node IDs full of regex
    metacharacters), a class-based test, and a nested package.
    """
    project = tmp_path / "proj"
    (project / "pkg").mkdir(parents=True)
    (project / "pkg" / "__init__.py").write_text("VALUE = 1\n")
    (project / "test_plain.py").write_text(
        textwrap.dedent(
            """
            import pytest

            def test_a():
                assert True

            @pytest.mark.parametrize("n", [1, 2, 3])
            def test_param(n):
                assert n

            class TestGroup:
                def test_method(self):
                    assert True
            """
        )
    )
    (project / "pkg" / "test_nested.py").write_text(
        textwrap.dedent(
            """
            from pkg import VALUE

            def test_nested():
                assert VALUE == 1
            """
        )
    )

    collected = _collect(project)
    assert collected["error"] is None, collected
    executed = _run_worker(project, {"cmd": "run_tests", "test_ids": None}, timeout=60)

    assert sorted(collected["collected_test_ids"]) == sorted(r["id"] for r in executed["results"]), (
        "the probe must report exactly the tests a full run executes -- an ID missing here is a "
        "test that a partitioned fallback would silently never run"
    )
    assert len(collected["collected_test_ids"]) == 6


def test_collect_only_reports_an_error_when_a_module_cannot_be_collected(tmp_path: Path):
    """A file pytest cannot even read makes the whole collected list untrustworthy,
    so the probe must say so rather than hand back the tests it did manage to find.

    Handing back the partial list would be the exact failure this feature must not
    introduce: the caller would partition it and never run whatever the broken file
    was hiding. The caller's response to an error here is to run sequentially --
    pytest's own proven behaviour, which will report the same breakage itself.
    """
    project = tmp_path / "proj"
    project.mkdir()
    (project / "test_fine.py").write_text("def test_fine():\n    assert True\n")
    (project / "test_broken.py").write_text("def test_broken(:\n    pass\n")

    collected = _collect(project)

    assert collected["error"] is not None, (
        f"a syntax error in a collected file must make the probe report an untrustworthy "
        f"collection, not a partial list: {collected}"
    )
    assert collected["collected_test_ids"] == [], (
        "an untrustworthy probe must not offer a list at all -- but the field must still be "
        f"present, since its ABSENCE means something else entirely: {collected}"
    )


def test_collect_only_reports_an_error_when_a_broken_conftest_aborts_collection(tmp_path: Path):
    """A `conftest.py` that fails to import aborts pytest before the session even
    starts, so no collection phase runs at all. That produces an empty item list
    that looks exactly like "this project has no tests" -- which is why the probe
    checks that a collection phase genuinely started AND finished rather than
    trusting an empty list.
    """
    project = tmp_path / "proj"
    project.mkdir()
    (project / "conftest.py").write_text("import a_module_that_does_not_exist\n")
    (project / "test_fine.py").write_text("def test_fine():\n    assert True\n")

    collected = _collect(project)

    assert collected["error"] is not None, (
        f"a broken conftest means nothing was established about the suite: {collected}"
    )
    assert collected["collected_test_ids"] == []


def test_collect_only_excludes_a_module_that_skips_itself_at_import(tmp_path: Path):
    """A module-level skip is the one collect-report outcome the probe deliberately
    accepts rather than treating as ambiguous, and this pins why that is correct:
    the real run does not execute those tests either.

    `_check_single_id` treats the same signal as inconclusive, because it is asking
    a different question ("does this ID exist?" -- and pytest never looked inside
    the module, so its silence proves nothing). The probe asks "what would run?",
    and both the probe and the run perform the identical no-argument discovery from
    the same directory, so the module opting itself out is a definite exclusion in
    both. Asserted against the real run's own results, so if that symmetry ever
    breaks this fails.
    """
    project = tmp_path / "proj"
    project.mkdir()
    (project / "test_optional.py").write_text(
        textwrap.dedent(
            """
            import pytest

            pytest.importorskip("a_dependency_that_is_not_installed")

            def test_needs_optional():
                assert True
            """
        )
    )
    (project / "test_normal.py").write_text("def test_normal():\n    assert True\n")

    collected = _collect(project)
    executed = _run_worker(project, {"cmd": "run_tests", "test_ids": None}, timeout=60)

    assert collected["error"] is None, (
        f"a module opting itself out is not a collection failure: {collected}"
    )
    assert collected["collected_test_ids"] == ["test_normal.py::test_normal"]
    assert sorted(collected["collected_test_ids"]) == sorted(r["id"] for r in executed["results"]), (
        "the probe and the real run must agree about the skipped module -- neither runs it"
    )


def test_collect_only_excludes_items_the_project_deselects(tmp_path: Path):
    """Deselected tests must NOT appear in the probe's list.

    This is why the probe reads `session.items` at `pytest_collection_finish`
    rather than unioning `pytest_itemcollected`, which fires before
    `pytest_collection_modifyitems` has had its say. Naming a deselected ID
    explicitly on pytest's command line RUNS it, so a probe built on the earlier
    signal would make a pooled fallback execute strictly MORE tests than the
    sequential run it replaces -- a different answer, not a faster one.
    """
    project = tmp_path / "proj"
    project.mkdir()
    (project / "pytest.ini").write_text(
        textwrap.dedent(
            """
            [pytest]
            addopts = -m "not slow"
            markers =
                slow: marked slow
            """
        )
    )
    (project / "test_marked.py").write_text(
        textwrap.dedent(
            """
            import pytest

            def test_quick():
                assert True

            @pytest.mark.slow
            def test_slow():
                assert True
            """
        )
    )

    collected = _collect(project)
    executed = _run_worker(project, {"cmd": "run_tests", "test_ids": None}, timeout=60)

    assert collected["error"] is None, collected
    assert collected["collected_test_ids"] == ["test_marked.py::test_quick"], (
        f"a deselected test must not be offered for partitioning: {collected}"
    )
    assert sorted(collected["collected_test_ids"]) == sorted(r["id"] for r in executed["results"])


def test_collect_only_reports_an_empty_list_for_a_project_with_no_tests(tmp_path: Path):
    """Zero tests is a legitimate answer, not a failure -- pytest exits 5
    (NO_TESTS_COLLECTED) and the probe must not read that as a broken collection.
    The list is empty and present, which the caller reads as "nothing to
    partition" and handles on the ordinary sequential path.
    """
    project = tmp_path / "proj"
    project.mkdir()
    (project / "just_code.py").write_text("VALUE = 1\n")

    collected = _collect(project)

    assert collected["error"] is None, collected
    assert collected["collected_test_ids"] == []


def test_collect_only_does_not_execute_anything(tmp_path: Path):
    """The probe must be a discovery pass, not a run: it reports no results and no
    coverage, and -- proved by a test whose body writes a file -- never executes a
    test body. If it did, a pooled fallback would run the whole suite twice.
    """
    project = tmp_path / "proj"
    project.mkdir()
    (project / "test_side_effect.py").write_text(
        textwrap.dedent(
            """
            from pathlib import Path

            def test_writes_a_file():
                Path("ran.txt").write_text("yes")
                assert True
            """
        )
    )

    collected = _collect(project)

    assert collected["collected_test_ids"] == ["test_side_effect.py::test_writes_a_file"]
    assert collected["results"] == []
    assert collected["coverage"] == {}
    assert not (project / "ran.txt").exists(), "the probe must not have run the test body"


def test_a_normal_run_carries_no_collected_test_ids_field(tmp_path: Path):
    """The ABSENCE of `collected_test_ids` is meaningful on the Rust side: it is how
    a worker predating this feature is recognised (it ignores `collect_only`, runs
    the whole suite, and its response has no such field). So an ordinary run must
    never emit the field, or a future reader could not tell the two apart.
    """
    project = tmp_path / "proj"
    project.mkdir()
    (project / "test_one.py").write_text("def test_one():\n    assert True\n")

    response = _run_worker(project, {"cmd": "run_tests", "test_ids": None})

    assert "collected_test_ids" not in response, (
        f"an ordinary run must not look like a collection probe: {response}"
    )
    assert len(response["results"]) == 1


# ---------------------------------------------------------------------------
# Addressability: a collected node ID is only usable as a target if it resolves
# from the worker's working directory.
#
# Node IDs are relative to pytest's ROOTDIR, and rootdir is resolved by walking
# the working directory's ANCESTORS for an inifile anchor. So in a monorepo
# sub-package -- or any repo whose packaging config lives at the root while nitro
# runs inside a package -- the IDs come back prefixed and none of them resolve.
# Dispatching them makes pytest exit 4, which sends the stale-ID self-heal down
# the whole list and gets every single test "confirmed gone", which prunes the
# graph and reports a clean run with zero tests. The probe must refuse first.
# ---------------------------------------------------------------------------


# Every file that was verified, empirically, to pull pytest's rootdir above the
# working directory and so make node IDs come back prefixed. Note the two that need
# their pytest section to do it: a BARE `tox.ini` or `setup.cfg` (no `[pytest]` /
# `[tool:pytest]`) is not an inifile and does NOT anchor -- measured, not assumed,
# on pytest 9.0.3 -- whereas a bare `pyproject.toml` with no pytest config at all
# does. Getting that backwards would leave two of these five cases silently
# testing the ordinary layout instead of the broken one.
ROOTDIR_ANCHORS = {
    "pyproject.toml": '[project]\nname = "outer"\nversion = "0.1"\n',
    "setup.py": "from setuptools import setup\n\nsetup(name='outer')\n",
    "pytest.ini": "[pytest]\n",
    "tox.ini": "[pytest]\n",
    "setup.cfg": "[tool:pytest]\n",
}


def _monorepo_subpackage(tmp_path: Path, anchor: str) -> Path:
    """A project directory with a rootdir anchor one level ABOVE it -- the layout
    that makes pytest report node IDs prefixed with the subdirectory name."""
    (tmp_path / anchor).write_text(ROOTDIR_ANCHORS[anchor])
    project = tmp_path / "sub"
    project.mkdir()
    (project / "test_x.py").write_text(
        textwrap.dedent(
            """
            def test_a():
                assert True

            def test_b():
                assert False
            """
        )
    )
    return project


@pytest.mark.parametrize("anchor", sorted(ROOTDIR_ANCHORS))
def test_collect_only_normalizes_monorepo_ids_to_cwd_relative(tmp_path: Path, anchor: str):
    """With a rootdir anchor in a parent directory, raw `session.items` node IDs
    arrive as `sub/test_x.py::test_a` while the worker's cwd is `sub/`. This
    used to make the probe REFUSE the whole collection (forcing sequential
    fallback); `_cwd_relative_nodeid` now normalizes every boundary instead,
    so the probe answers with cwd-relative, directly dispatchable IDs and
    monorepos get pooled fallbacks like everyone else (task #147).

    Parametrized over every anchor file that was verified to pull rootdir above
    cwd, because the trigger is the LAYOUT, not any one packaging tool.
    """
    project = _monorepo_subpackage(tmp_path, anchor)

    collected = _collect(project)

    assert collected["error"] is None, (
        f"with a {anchor} above the project directory, normalized IDs are perfectly "
        f"addressable and the probe must say so: {collected}"
    )
    assert sorted(collected["collected_test_ids"]) == [
        "test_x.py::test_a",
        "test_x.py::test_b",
    ], f"IDs must be cwd-relative, never rootdir-prefixed: {collected}"

    # And full runs report the same id space.
    executed = _run_worker(project, {"cmd": "run_tests", "test_ids": None}, timeout=60)
    assert sorted(r["id"] for r in executed["results"]) == [
        "test_x.py::test_a",
        "test_x.py::test_b",
    ], executed
    assert executed["missing_test_ids"] == []


def test_the_unfixed_dispatch_really_would_have_confirmed_every_test_deleted(tmp_path: Path):
    """Dispatching ROOTDIR-relative ids (the poisoned id space the pre-#147
    graph accumulated) confirms them missing -- which is now the HEALING path,
    not the hazard it used to be. A graph written by a pre-fix nitro carries
    ids like `sub/test_x.py::test_a`; confirming those missing prunes the
    stale id space, and the next fallback re-learns every test under the
    normalized cwd-relative ids that dispatch correctly. The confirmation is
    also genuinely true in the only sense the worker can check: no such file
    exists relative to the working directory.
    """
    project = _monorepo_subpackage(tmp_path, "pyproject.toml")

    response = _run_worker(
        project,
        {"cmd": "run_tests", "test_ids": ["sub/test_x.py::test_a", "sub/test_x.py::test_b"]},
        timeout=60,
    )

    assert response["results"] == []
    assert response["error"] is None
    assert sorted(response["missing_test_ids"]) == [
        "sub/test_x.py::test_a",
        "sub/test_x.py::test_b",
    ], (
        "this is the silent catastrophe the probe's addressability check exists to prevent: an "
        f"errorless response that declares the entire suite deleted: {response}"
    )


def test_collect_only_still_trusts_an_ordinary_project_whose_rootdir_is_its_own_directory(
    tmp_path: Path,
):
    """The other half of the check: it must not fire on the ordinary layout.

    A project with its OWN `pyproject.toml` has rootdir == cwd, IDs are
    cwd-relative, and the probe must keep working -- otherwise the addressability
    check would have quietly disabled pooled fallbacks everywhere.
    """
    project = tmp_path / "proj"
    project.mkdir()
    (project / "pyproject.toml").write_text('[project]\nname = "inner"\nversion = "0.1"\n')
    (project / "test_x.py").write_text("def test_a():\n    assert True\n")

    collected = _collect(project)

    assert collected["error"] is None, collected
    assert collected["collected_test_ids"] == ["test_x.py::test_a"]


def test_worker_sysmon_and_ctrace_tracers_attribute_identically(tmp_path: Path):
    """The sys.monitoring fast path must produce EXACTLY the per-test and
    import-time attribution the coverage.py path produces -- not "roughly", not
    "a superset": the dependency graph is built from these maps, and any
    divergence is either wasted reruns (extra entries) or silent under-selection
    (missing entries). The fixture deliberately exercises every attribution
    shape the tracers must agree on: a helper shared by two tests (each must be
    credited independently -- the restart_events() re-arm is what makes that
    work under sys.monitoring's DISABLE), a helper only one test touches, code
    executed at import time inside no test's context, and parametrized cases.
    """
    project = tmp_path / "proj"
    project.mkdir()
    (project / "shared.py").write_text(
        textwrap.dedent(
            """
            def shared():
                return 1

            def only_a():
                return 2

            IMPORT_TIME = shared()
            """
        )
    )
    (project / "test_x.py").write_text(
        textwrap.dedent(
            """
            import pytest
            from shared import shared, only_a, IMPORT_TIME

            def test_a():
                assert shared() == 1
                assert only_a() == 2

            def test_b():
                assert shared() == 1
                assert IMPORT_TIME == 1

            @pytest.mark.parametrize("n", [1, 2])
            def test_c(n):
                assert shared() == n or n == 2
            """
        )
    )

    fast = _run_worker(project, {"cmd": "run_tests", "test_ids": None})
    slow = _run_worker(project, {"cmd": "run_tests", "test_ids": None}, NITRO_TRACER="ctrace")

    assert fast["error"] is None and slow["error"] is None
    assert fast["coverage"] == slow["coverage"], (
        f"per-test attribution diverged between tracers:\nsysmon: {fast['coverage']}\nctrace: {slow['coverage']}"
    )
    assert fast["import_coverage"] == slow["import_coverage"], (
        f"import-time attribution diverged:\nsysmon: {fast['import_coverage']}\nctrace: {slow['import_coverage']}"
    )
    # And the shared helper really is credited to every test on the fast path
    # (the exact under-attribution failure DISABLE-without-restart would cause).
    for test_id in ("test_x.py::test_a", "test_x.py::test_b"):
        assert "shared.py" in fast["coverage"][test_id], fast["coverage"]


def _two_commands_one_worker(project: Path, edit=None, timeout: int = 60):
    """Send run_tests twice to ONE worker process, applying `edit()` between
    them, and return both parsed responses."""
    proc = subprocess.Popen(
        [sys.executable, "-m", "nitro_worker"],
        cwd=project,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        env=_worker_env(),
    )
    command = json.dumps({"cmd": "run_tests", "test_ids": None}) + "\n"
    proc.stdin.write(command)
    proc.stdin.flush()
    first = json.loads(proc.stdout.readline())
    if edit is not None:
        edit()
    proc.stdin.write(command)
    proc.stdin.flush()
    second = json.loads(proc.stdout.readline())
    proc.stdin.close()
    proc.wait(timeout=timeout)
    return first, second


def test_unchanged_project_modules_stay_imported_across_commands(tmp_path: Path):
    """The point of the hash-gated purge: a project module whose file did NOT
    change between two commands keeps its imported module object, so the second
    run pays no re-import for it. Observable from outside the process because
    import-time code runs once per actual import: the module appends a line to
    a side file at import, and two no-edit runs must leave exactly ONE line --
    under the old blanket purge this file ends with two.
    """
    project = tmp_path / "proj"
    project.mkdir()
    marker = project / "imports.log"
    (project / "lib.py").write_text(
        "with open('imports.log', 'a') as f:\n    f.write('imported\\n')\n\nVALUE = 1\n"
    )
    (project / "test_lib.py").write_text(
        "import lib\n\ndef test_value():\n    assert lib.VALUE == 1\n"
    )

    first, second = _two_commands_one_worker(project)

    assert first["error"] is None and second["error"] is None
    assert first["results"][0]["passed"] and second["results"][0]["passed"]
    imports = marker.read_text().splitlines()
    assert len(imports) == 1, (
        f"lib.py was re-imported on the second, no-edit command -- the warm worker "
        f"is not actually warm: {len(imports)} import(s) recorded"
    )


def test_editing_a_module_also_evicts_its_from_import_importers(tmp_path: Path):
    """THE case a naive hash-gated purge gets wrong: `from lib import helper`
    binds the function object directly into mid.py's namespace, so evicting
    only the changed lib.py would leave an UNCHANGED mid.py holding the old
    function -- a stale result reported as fresh, the unsafe direction. The
    reverse-import closure must evict mid.py too. The assertion is on observed
    BEHAVIOR after the edit, end to end, not on which modules were evicted.
    """
    project = tmp_path / "proj"
    project.mkdir()
    (project / "lib.py").write_text("def helper():\n    return 1\n")
    (project / "mid.py").write_text(
        "from lib import helper\n\ndef through():\n    return helper()\n"
    )
    (project / "test_mid.py").write_text(
        "import mid\n\ndef test_through():\n    assert mid.through() == 1\n"
    )

    def edit():
        (project / "lib.py").write_text("def helper():\n    return 2\n")

    first, second = _two_commands_one_worker(project, edit=edit)

    assert first["error"] is None and first["results"][0]["passed"] is True
    assert second["error"] is None
    assert second["results"][0]["passed"] is False, (
        "after editing lib.py, mid.py's `from lib import helper` binding must be "
        "re-imported too -- a passing second run means the worker served the "
        f"pre-edit function through an unevicted importer: {second}"
    )
    assert "assert 2 == 1" in (second["results"][0]["failure_detail"] or ""), second["results"][0]


def test_module_cache_leak_canary_mutated_state_in_unchanged_files(tmp_path: Path):
    """The #133-shape canary for the hash-gated module cache: module-level
    MUTABLE state in an UNCHANGED file persists across commands by design
    (documented in _module_cache -- one long session, like state already
    persists across tests within one pytest run). This test pins the exact
    boundary of that semantic so a regression on either side is loud:

    - A test that mutates module state and ASSERTS ON THE MUTATION COUNT
      still passes across runs, because the test file itself is always
      purged and re-imported fresh -- its own module-level state resets.
    - Library-module state persists (the append shows up), and editing the
      library file resets it -- eviction restores a fresh import.
    """
    project = tmp_path / "proj"
    project.mkdir()
    (project / "registry.py").write_text("ITEMS = []\n\n\ndef count():\n    return len(ITEMS)\n")
    (project / "test_registry.py").write_text(
        textwrap.dedent(
            """
            import registry

            def test_append_once():
                registry.ITEMS.append("x")
                # >= 1, not == 1: with the module cache, a warm registry.py
                # accumulates across nitro invocations exactly as it would
                # across tests within one pytest session.
                assert registry.count() >= 1
            """
        )
    )

    first, second = _two_commands_one_worker(project)
    assert first["error"] is None and first["results"][0]["passed"] is True
    assert second["error"] is None and second["results"][0]["passed"] is True, (
        f"unchanged-file state persistence must not turn a passing test failing: {second}"
    )

    # Editing the library file must evict it: a fresh import resets ITEMS.
    def edit():
        (project / "registry.py").write_text(
            "ITEMS = []\n\n\ndef count():\n    return len(ITEMS) + 0\n"
        )

    proc = subprocess.Popen(
        [sys.executable, "-m", "nitro_worker"],
        cwd=project,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        env=_worker_env(),
    )
    command = json.dumps({"cmd": "run_tests", "test_ids": None}) + "\n"
    proc.stdin.write(command)
    proc.stdin.flush()
    json.loads(proc.stdout.readline())  # run 1 appends to ITEMS
    edit()
    (project / "test_registry.py").write_text(
        textwrap.dedent(
            """
            import registry

            def test_fresh_after_edit():
                # A fresh import of the edited registry.py must start empty --
                # if the pre-edit module object leaked through, ITEMS would
                # still hold run 1's append.
                assert registry.count() == 0
            """
        )
    )
    proc.stdin.write(command)
    proc.stdin.flush()
    response = json.loads(proc.stdout.readline())
    proc.stdin.close()
    proc.wait(timeout=60)
    assert response["error"] is None
    assert response["results"][0]["passed"] is True, (
        f"an edited library file must be re-imported fresh, resetting its module state: {response}"
    )


def test_fork_isolation_gives_each_run_a_pristine_process(tmp_path: Path):
    """NITRO_ISOLATE=fork: the library-module state that PERSISTS across
    commands by design in warm mode (see the leak-canary test above) must NOT
    persist in fork mode -- every command runs in a fresh copy of a parent
    that has imported no project code, so `ITEMS` starts empty every time.

    The assertion is the strict `== 1` the warm mode cannot satisfy on its
    second run: if fork mode ever silently stopped forking, this fails loudly
    rather than degrading into the warm semantics.
    """
    project = tmp_path / "proj"
    project.mkdir()
    (project / "registry.py").write_text("ITEMS = []\n\n\ndef count():\n    return len(ITEMS)\n")
    (project / "test_registry.py").write_text(
        textwrap.dedent(
            """
            import registry

            def test_append_once():
                registry.ITEMS.append("x")
                assert registry.count() == 1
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
        env=_worker_env(NITRO_ISOLATE="fork"),
    )
    command = json.dumps({"cmd": "run_tests", "test_ids": None}) + "\n"
    responses = []
    for _ in range(3):
        proc.stdin.write(command)
        proc.stdin.flush()
        responses.append(json.loads(proc.stdout.readline()))
    proc.stdin.close()
    proc.wait(timeout=60)

    for n, response in enumerate(responses, start=1):
        assert response["error"] is None, f"run {n}: {response}"
        assert response["results"][0]["passed"] is True, (
            f"run {n} must see a pristine registry module: {response}"
        )
        assert response["results"][0]["executed"] is True
        assert "registry.py" in response["coverage"]["test_registry.py::test_append_once"], (
            f"coverage must flow back from the forked child: {response}"
        )


def test_monorepo_rootdir_above_cwd_keeps_ids_cwd_relative(tmp_path: Path):
    """Task #147, the root cause pinned: a parent pyproject.toml makes pytest's
    rootdir an ANCESTOR of the project directory, so raw node ids arrive
    rootdir-prefixed (`pkg/test_x.py::t`). Unnormalized, those ids poisoned the
    graph: they fail as dispatch targets from the project directory, exit 4,
    read as deleted tests, and the prune collapsed selection to zero forever.

    Every boundary must speak cwd-relative: reported result ids, coverage keys,
    discovery ids -- and a requested cwd-relative id must actually execute.
    """
    root = tmp_path / "mono"
    (root / "pkg").mkdir(parents=True)
    # An ini-less [tool] table is enough for pytest to anchor rootdir here.
    (root / "pyproject.toml").write_text("[tool.pytest.ini_options]\n")
    (root / "pkg" / "foo.py").write_text("def add(a, b):\n    return a + b\n")
    (root / "pkg" / "test_foo.py").write_text(
        "from foo import add\n\n\ndef test_add():\n    assert add(1, 2) == 3\n"
    )

    proc = subprocess.Popen(
        [sys.executable, "-m", "nitro_worker"],
        cwd=root / "pkg",
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        env=_worker_env(),
    )

    def send(command):
        proc.stdin.write(json.dumps(command) + "\n")
        proc.stdin.flush()
        return json.loads(proc.stdout.readline())

    # Full run: ids and coverage keys must be pkg-relative, never pkg-prefixed.
    full = send({"cmd": "run_tests", "test_ids": None})
    assert full["error"] is None, full
    assert [r["id"] for r in full["results"]] == ["test_foo.py::test_add"], full
    assert "test_foo.py::test_add" in full["coverage"], full
    assert "foo.py" in full["coverage"]["test_foo.py::test_add"], full

    # Discovery: same id space.
    collected = send({"cmd": "run_tests", "test_ids": None, "collect_only": True})
    assert collected["error"] is None, collected
    assert collected["collected_test_ids"] == ["test_foo.py::test_add"], collected

    # Selective dispatch by the cwd-relative id -- the exact call that used to
    # exit 4 and trigger the misprune -- must execute the test.
    selective = send({"cmd": "run_tests", "test_ids": ["test_foo.py::test_add"]})
    assert selective["error"] is None, selective
    assert selective["missing_test_ids"] == [], (
        f"a live test must never be confirmed missing: {selective}"
    )
    assert selective["results"][0]["id"] == "test_foo.py::test_add", selective
    assert selective["results"][0]["passed"] is True, selective
    assert selective["results"][0]["executed"] is True, selective

    proc.stdin.close()
    proc.wait(timeout=60)


def test_extra_args_k_expression_filters_within_targets(tmp_path: Path):
    """Target passthrough (agent behavior study): a targeted `nitro run
    tests/... -k EXPR` reaches the worker as test_ids (the targets) plus
    extra_args (["-k", EXPR]), and the worker must run exactly the matching
    subset -- never error on the extra arguments, never ignore the filter."""
    project = tmp_path / "proj"
    project.mkdir()
    (project / "test_filter.py").write_text(
        textwrap.dedent(
            """
            def test_alpha_one():
                assert True

            def test_alpha_two():
                assert True

            def test_beta():
                assert True
            """
        )
    )

    response = _run_worker(
        project,
        {
            "cmd": "run_tests",
            "test_ids": ["test_filter.py"],
            "extra_args": ["-k", "alpha"],
        },
    )

    assert response["error"] is None, response
    ids = sorted(r["id"] for r in response["results"])
    assert ids == [
        "test_filter.py::test_alpha_one",
        "test_filter.py::test_alpha_two",
    ], f"-k must filter within the targeted file: {ids}"
    assert all(r["passed"] for r in response["results"])


def test_extra_args_on_a_full_suite_run(tmp_path: Path):
    """`nitro run -k EXPR` with no targets: test_ids is None (whole suite) and
    the filter still applies across everything pytest discovers."""
    project = tmp_path / "proj"
    project.mkdir()
    (project / "test_one.py").write_text("def test_match_me():\n    assert True\n")
    (project / "test_two.py").write_text("def test_other():\n    assert True\n")

    response = _run_worker(
        project,
        {"cmd": "run_tests", "test_ids": None, "extra_args": ["-k", "match_me"]},
    )

    assert response["error"] is None, response
    ids = [r["id"] for r in response["results"]]
    assert ids == ["test_one.py::test_match_me"], ids


def test_a_test_that_walks_its_own_call_stack_still_runs(tmp_path: Path):
    """A test is entitled to introspect its own frames.

    `inspect.stack()` reaches `inspect.getmodule`, which reads
    `sys.modules["__main__"]` with no guard. The worker materializes itself
    INSIDE the project it tests (`.nitro/embedded-worker/`), so the
    "evict every module living under the project directory" pass used to
    delete nitro's own `__main__` -- and every stack-walking test in the
    target repo died on `KeyError: '__main__'` instead of running. colorlog
    reported 13 such failures on a suite plain pytest passes clean; its
    conftest names each logger after `inspect.stack()[1][3]`.
    """
    project = tmp_path / "proj"
    project.mkdir()
    (project / "test_stack.py").write_text(
        textwrap.dedent(
            """
            import inspect

            def test_names_itself_from_the_stack():
                # Exactly colorlog's conftest shape.
                caller = inspect.stack()[0][3]
                assert caller == "test_names_itself_from_the_stack"

            def test_getmodule_on_every_frame():
                for frame in inspect.stack():
                    inspect.getmodule(frame[0])
            """
        )
    )

    response = _run_worker(project, {"cmd": "run_tests", "test_ids": None})

    assert response["error"] is None, response
    failed = [r for r in response["results"] if not r["passed"]]
    assert not failed, f"stack introspection must survive the module purge: {failed}"
    assert len(response["results"]) == 2, response["results"]


def test_nitro_does_not_leave_itself_on_the_pythonpath_tests_observe(tmp_path: Path):
    """Nitro's own PYTHONPATH entry is startup scaffolding, not part of the
    environment under test.

    `sys.path` is built from it before any test runs, so removing it changes
    nothing about what the worker can import -- but a test (or a subprocess it
    spawns) sees a clean environment. reorder-python-imports prints
    "$PYTHONPATH set, import order may be unexpected" to stderr whenever the
    variable is set and asserts on its own exact stderr, so nitro's presence
    alone turned a passing test red. A PYTHONPATH the user set is theirs and
    survives verbatim.
    """
    project = tmp_path / "proj"
    project.mkdir()
    (project / "test_env.py").write_text(
        textwrap.dedent(
            """
            import os

            def test_worker_dir_is_not_on_pythonpath():
                entries = os.environ.get("PYTHONPATH", "").split(os.pathsep)
                assert not any(e.endswith("/python") and "nitro" in e for e in entries), entries

            def test_a_user_set_entry_survives():
                assert "/tmp/user-put-this-here" in os.environ.get("PYTHONPATH", "")

            def test_imports_still_work_without_the_variable():
                import nitro_worker  # the worker's own sys.path is already built
                assert nitro_worker is not None
            """
        )
    )

    response = _run_worker(
        project,
        {"cmd": "run_tests", "test_ids": None},
        PYTHONPATH="/tmp/user-put-this-here",
    )

    assert response["error"] is None, response
    failed = [(r["id"], r["failure_detail"]) for r in response["results"] if not r["passed"]]
    assert not failed, failed


def test_purge_never_evicts_interpreter_environment_modules(tmp_path: Path):
    """A virtualenv that lives INSIDE the project directory (`<project>/.venv`,
    the layout `python -m venv .venv` produces) puts every installed package --
    pytest and pluggy included -- under the project directory, where the blanket
    purge used to evict them. Evicting pytest mid-worker-lifetime splits it into
    two generations of class objects, so a `UsageError` raised by the fresh
    import escapes the captured `pytest.main`'s own handler and kills the worker
    (reproduced end to end on marshmallow). Installed packages are never the
    code under test, so the purge must skip them.

    Runs in a separate subprocess for the same reason as
    `test_worker_precompile_helper_never_trusts_a_same_second_mtime_collision`:
    importing `nitro_worker.__main__` has process-global side effects.
    """
    project = tmp_path / "proj"
    site = project / ".venv" / "lib" / "python3.x" / "site-packages"
    site.mkdir(parents=True)
    (site / "fake_installed_pkg.py").write_text("MARKER = object()\n")
    (project / "projmod.py").write_text("VALUE = 1\n")

    script = textwrap.dedent(
        """
        import os, sys
        sys.path.insert(0, os.path.join(os.getcwd(), ".venv", "lib", "python3.x", "site-packages"))
        from nitro_worker import __main__ as worker_main

        import fake_installed_pkg
        import projmod
        assert "fake_installed_pkg" in sys.modules and "projmod" in sys.modules

        # pytest is imported by worker_main itself; on a machine whose venv is
        # the project dir this is the module whose eviction crashed the worker.
        assert "pytest" in sys.modules

        worker_main._purge_project_modules()

        assert "projmod" not in sys.modules, "project modules must still be purged"
        assert "fake_installed_pkg" in sys.modules, (
            "an installed package under an in-project site-packages must survive the purge"
        )
        assert "pytest" in sys.modules, "the interpreter's own pytest must survive the purge"

        # And the direct predicate, both directions:
        assert worker_main._is_interpreter_environment_file(
            os.path.join(os.getcwd(), ".venv", "lib", "python3.x", "site-packages", "x.py")
        )
        assert worker_main._is_interpreter_environment_file(sys.prefix + os.sep + "lib" + os.sep + "x.py")
        assert not worker_main._is_interpreter_environment_file(
            os.path.join(os.getcwd(), "projmod.py")
        )
        print("OK")
        """
    )
    result = subprocess.run(
        [sys.executable, "-c", script],
        cwd=project,
        capture_output=True,
        text=True,
        env=_worker_env(),
        timeout=30,
    )
    assert result.returncode == 0 and "OK" in result.stdout, (
        f"stdout:\n{result.stdout}\nstderr:\n{result.stderr}"
    )


def test_worker_self_heals_even_when_pytest_main_raises_instead_of_returning(tmp_path: Path):
    """`pytest.main` is documented to return an exit code, but an exception can
    still escape it (observed in the wild: a stale-ID `UsageError` raised as a
    different class generation after the module purge evicted an in-project
    venv's pytest). A raise on the run path must be treated exactly like exit 4
    -- the stale-ID self-heal still runs -- never allowed to kill the worker.

    Same subprocess pattern as the precompile-helper test above.
    """
    project = tmp_path / "proj"
    project.mkdir()
    (project / "test_ok.py").write_text("def test_ok():\n    assert True\n")

    script = textwrap.dedent(
        """
        import json
        from nitro_worker import __main__ as worker_main

        real_main = worker_main.pytest.main
        state = {"raised": False}

        def raising_main(args, plugins=None):
            if not state["raised"]:
                state["raised"] = True
                raise worker_main.pytest.UsageError("not found: test_ok.py::test_gone")
            return real_main(args, plugins=plugins)

        worker_main.pytest.main = raising_main
        response = worker_main._run_tests(["test_ok.py::test_ok", "test_ok.py::test_gone"])
        worker_main.pytest.main = real_main

        assert response["error"] is None, response
        assert response["missing_test_ids"] == ["test_ok.py::test_gone"], response
        assert [r["id"] for r in response["results"]] == ["test_ok.py::test_ok"], response
        assert response["results"][0]["passed"] is True
        print("OK")
        """
    )
    result = subprocess.run(
        [sys.executable, "-c", script],
        cwd=project,
        capture_output=True,
        text=True,
        env=_worker_env(),
        timeout=60,
    )
    assert result.returncode == 0 and "OK" in result.stdout, (
        f"stdout:\n{result.stdout}\nstderr:\n{result.stderr}"
    )

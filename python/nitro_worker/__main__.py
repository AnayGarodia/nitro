import importlib
import json
import os
import shutil
import sys
import warnings

import coverage
import pytest
from coverage.exceptions import CoverageWarning

# CPython's default .pyc bytecode cache is validated against the source file's mtime
# truncated to whole seconds (plus size). Two edits to the same file landing in the
# same wall-clock second -- entirely plausible for an agent doing rapid edit/rerun
# cycles through this persistent worker -- produce an identical (mtime, size) cache
# key even though the file's *content* changed, so the loader would silently hand
# back stale, pre-edit bytecode. Confirmed empirically: writing "return 1" then
# "return 2" to the same file within one second produced two different high-precision
# os.stat() mtimes but the same truncated-to-seconds pyc-header mtime. Disabling
# bytecode writing means every import in this process compiles straight from the
# live source text on disk instead of trusting a cache that can be wrong.
sys.dont_write_bytecode = True


class _CoverageCollectorPlugin:
    """A pytest plugin that starts/stops a fresh Coverage() measurement around each
    individual test, so coverage can be attributed per-test rather than only for the
    whole run -- that per-test attribution is exactly what the dependency graph needs.

    Coverage is bracketed around the *entire* per-item protocol (setup, call, and
    teardown) using a hookwrapper on `pytest_runtest_protocol`, not just the "call"
    phase. This matters for two reasons, discovered by testing this against a real
    pytest run rather than assuming the naive approach works:

    1. A test whose fixture setup raises (or that gets skipped) never reaches a
       "call" phase report at all. An implementation that only reacts to
       `report.when == "call"` silently drops that test from the response entirely
       -- no result, no coverage, nothing -- which is worse than reporting it
       wrong, since the daemon has no way to know the test was even collected.
       Bracketing the whole protocol guarantees exactly one result per collected
       item regardless of which phase it failed in.
    2. Wrapping the whole protocol also means coverage is always cleanly stopped,
       even when setup errors -- the naive version would leave that Coverage()
       instance's trace function still installed (never stopped) when the next
       test's protocol started a brand new one.
    """

    def __init__(self):
        self.results = []
        self.coverage_by_test = {}
        self._current_reports = []

    @pytest.hookimpl(hookwrapper=True)
    def pytest_runtest_protocol(self, item, nextitem):
        self._current_reports = []
        # Restrict measurement to the project directory. Without `source=`, coverage.py
        # traces every Python file that executes while tracing is active -- including
        # pytest's own internals, coverage.py's own machinery, and this worker's own
        # module code. That pollutes per-test coverage with framework files, and worse,
        # with absolute paths outside the project that can never match the Rust side's
        # git-diff-derived relative paths.
        #
        # `config_file=False` is load-bearing, not cosmetic. Without it, coverage.py's
        # `Coverage()` auto-discovers and loads whatever `.coveragerc`/`pyproject.toml`
        # `[tool.coverage.*]`/`setup.cfg` config exists in the TARGET repo's own CWD --
        # a documented coverage.py foot-gun when embedding it as a library inside
        # another tool. Confirmed empirically against a real fixture (a `.coveragerc`
        # with `include = foo.py` plus a `pytest.ini` with `filterwarnings = error`,
        # the same shape found against a real `pytest-dev/pluggy` checkout during
        # Task 11's corpus smoke test): the target's `include=` conflicts with our
        # explicit `source=` above, coverage.py reports that via
        # `warnings.warn(category=CoverageWarning)` from inside `cov.start()`, and the
        # target's own `filterwarnings = error` (read from ITS OWN pytest.ini, since
        # `pytest.main()` runs with CWD = the target project) promotes that warning to
        # a raised exception -- crashing the whole run with `INTERNALERROR` before a
        # single test even executes. `config_file=False` stops that auto-discovery
        # outright, so nitro's own coverage bookkeeping can never inherit a conflicting
        # setting from the project it's instrumenting in the first place.
        #
        # The `warnings.catch_warnings()` filters below are defense in depth for the
        # same class of problem from a different angle: they're scoped narrowly around
        # `cov.start()`/`cov.stop()` specifically -- nitro's own instrumentation calls,
        # never around the `yield` that runs the actual test code. That's deliberate:
        # real warnings from the actual test/project code must stay governed entirely
        # by the target project's own `filterwarnings` config, exactly as they would
        # running plain pytest. Nitro must not change a project's own test semantics,
        # only avoid crashing from its own instrumentation overhead.
        cov = coverage.Coverage(data_file=None, source=[os.getcwd()], config_file=False)
        with warnings.catch_warnings():
            warnings.simplefilter("ignore", category=CoverageWarning)
            cov.start()
        try:
            yield  # runs the real setup/call/teardown protocol and its logreports
        finally:
            with warnings.catch_warnings():
                warnings.simplefilter("ignore", category=CoverageWarning)
                cov.stop()
            data = cov.get_data()
            touched = set()
            for measured_file in data.measured_files():
                # With `source=` set, measured_files() includes every file coverage.py
                # *discovered* under that source tree for reporting completeness -- not
                # just files this test actually executed a line in. Left unfiltered, a
                # sibling module this test never called into would show up as "touched"
                # by every single test in the run, destroying per-test attribution. Only
                # count files with at least one recorded line hit.
                if data.lines(measured_file):
                    touched.add(measured_file)
            self.coverage_by_test[item.nodeid] = sorted(_relativize(touched))
            self._record_result(item.nodeid)

    def pytest_runtest_logreport(self, report):
        self._current_reports.append(report)

    def _record_result(self, nodeid):
        reports = self._current_reports
        failed_report = next((r for r in reports if r.failed), None)
        call_report = next((r for r in reports if r.when == "call"), None)
        duration = call_report.duration if call_report else sum(r.duration for r in reports)

        failure_detail = None
        if failed_report is not None:
            failure_detail = str(failed_report.longrepr)

        self.results.append(
            {
                "id": nodeid,
                "passed": failed_report is None,
                "duration_ms": int(duration * 1000),
                "failure_detail": failure_detail,
            }
        )


class _CollectOnlyPlugin:
    """A minimal pytest plugin used only for a whole-suite `--collect-only` pass
    (no explicit test IDs) -- captures exactly which node IDs pytest actually
    collected, via the same hook pytest itself uses to build its run list, so
    the daemon never has to parse pytest's human-readable error text (not a
    stable API across pytest versions) to find out which IDs are real.
    """

    def __init__(self):
        self.ids = []

    def pytest_collection_modifyitems(self, items):
        self.ids = [item.nodeid for item in items]


def _collect_all_node_ids():
    """Runs a full collection pass and returns `(exit_code, collected_ids)`. Used
    only on the stale-ID recovery path, triggered by a *selective* run
    (`Some(ids)`) that failed -- collecting the whole suite can only fail from
    something like a genuine SyntaxError in a file under test, never from "a
    specific ID doesn't exist," since no specific test ID is being requested
    here. That's what makes this a reliable signal for "is the original
    failure explained by stale IDs, or is it a real, different problem."

    Passes the project's own root (`os.getcwd()`, since the worker always runs
    with CWD = the project directory) as an explicit path argument, rather
    than calling `pytest.main(["--collect-only", ...])` with no path at all.
    This is load-bearing, not cosmetic -- confirmed empirically (see the fix
    report) against a real fixture with `testpaths = subdir` set in
    `pytest.ini`: a BARE `pytest --collect-only` (no path argument) applies
    `testpaths` and silently omits any real, valid, currently-passing test
    that lives outside it, while still exiting 0 -- indistinguishable from "a
    complete, trustworthy collection" by exit code alone. An explicit node ID
    for that same outside-`testpaths` test resolves and runs completely fine
    on its own (per pytest's own documented semantics: `testpaths` only
    restricts *implicit* discovery, when no specific directories, files, or
    test IDs are given). Passing the project root as an explicit path argument
    here makes this collect-only pass use that same "explicit target given"
    discovery mode pytest already uses for real selective runs, so `testpaths`
    gets bypassed exactly the way a real selective run's explicit IDs bypass
    it -- confirmed empirically to make the outside-`testpaths` test reappear
    in the collected set. Confirmed this does NOT reintroduce the earlier
    `python_files`-glob-mismatch problem: passing an explicit path does not
    make pytest ignore `python_files` (only `testpaths`), so a file that
    doesn't match the discovery glob still isn't found and the exit code stays
    5 in that case, correctly still refusing to be trusted below.
    """
    _purge_project_modules()
    plugin = _CollectOnlyPlugin()
    exit_code = pytest.main(["--collect-only", "-q", "-p", "no:terminalreporter", os.getcwd()], plugins=[plugin])
    return int(exit_code), plugin.ids


def _relativize(paths):
    cwd = os.getcwd()
    for p in paths:
        if p.startswith(cwd):
            yield os.path.relpath(p, cwd)
        else:
            yield p


def _purge_project_modules():
    """Evict every already-imported module that lives under the project directory.

    This worker is a persistent process: the daemon sends many `run_tests` commands
    over its lifetime, with the agent editing source files between them -- that's the
    entire point of nitro (fast reruns after an edit). Python caches imported modules
    in `sys.modules` for the life of the process, so without this, a second command in
    the same process would re-run a test against the module object imported on the
    *first* command, silently reporting facts about stale code. Confirmed empirically:
    edit foo.py between two commands sent to one already-running worker, and the
    second command's result reflects the pre-edit file unless project modules are
    forcibly evicted first.
    """
    cwd = os.getcwd()
    prefix = cwd + os.sep
    to_delete = []
    for name, module in sys.modules.items():
        file = getattr(module, "__file__", None)
        if file and (file == cwd or file.startswith(prefix)):
            to_delete.append(name)
            continue
        path = getattr(module, "__path__", None)  # namespace/regular packages
        if path:
            try:
                paths = list(path)
            except TypeError:
                paths = []
            if any(p == cwd or p.startswith(prefix) for p in paths):
                to_delete.append(name)
    for name in to_delete:
        del sys.modules[name]
    importlib.invalidate_caches()


def _run_tests(test_ids):
    # test_ids is Option<Vec<String>> on the Rust side, and the three states it can
    # carry are NOT interchangeable: None means "run everything" (no test-id args to
    # pytest), Some([]) means "the diff affects zero tests, run nothing", and
    # Some([...]) means "run exactly these". `list(test_ids) if test_ids else []`
    # collapses the first two into one branch, because Python treats `None` and `[]`
    # as equally falsy -- an explicit empty list would silently run the *entire*
    # suite instead of nothing. Once the Rust daemon can determine a diff impacts no
    # tests, it will send exactly Some(vec![]) for that case, so this has to be
    # handled correctly, not just for None/non-empty.
    if test_ids is not None and len(test_ids) == 0:
        return {"results": [], "coverage": {}, "error": None, "missing_test_ids": []}

    _purge_project_modules()
    plugin = _CoverageCollectorPlugin()
    # This worker is a long-lived subprocess that the daemon talks to over stdin/stdout,
    # one JSON response per line, possibly across many commands in the same process
    # lifetime. pytest's built-in terminal reporter writes its banner/progress/summary
    # straight to real stdout by default, which would interleave arbitrary non-JSON text
    # with our protocol -- fine for a single request/response `communicate()` call, but
    # it corrupts a persistent line-oriented stdout stream. Disable it so stdout carries
    # nothing but our own JSON line.
    args = ["-p", "no:terminalreporter"] + (list(test_ids) if test_ids is not None else [])
    exit_code = pytest.main(args, plugins=[plugin])

    # pytest.main()'s return value is an ExitCode/int the caller normally ignores --
    # but silently ignoring it here would be exactly the bug this exists to prevent.
    # A genuine test *failure* still returns TESTS_FAILED (1) with `plugin.results`
    # populated as usual, which is not an error condition worth reporting specially.
    # INTERRUPTED (2), INTERNAL_ERROR (3), and USAGE_ERROR (4) all mean pytest could
    # not complete a normal collect-and-run pass at all -- e.g. a genuine SyntaxError
    # in a file under test (collection aborts entirely), or a requested test ID
    # pytest can't resolve ("found no collectors for ..."). In every one of those
    # cases `plugin.results` stays empty (or partial) with nothing to indicate why,
    # so without this check the daemon would report a clean "0 selected, 0 passed, 0
    # failed" for what is actually a broken run -- silently indistinguishable from
    # "nothing needed to run." NO_TESTS_COLLECTED (5) is deliberately excluded: a
    # project with zero test files, or a selection that legitimately matches
    # nothing, is not an error.
    if int(exit_code) in (2, 3, 4) and test_ids is not None:
        # A *selective* run failed. Before surfacing a hard error, find out
        # whether the failure is fully explained by requested IDs that no
        # longer exist in the codebase (a test deleted or renamed since the
        # dependency graph last recorded coverage for it -- entirely ordinary
        # across real commit history) versus some other, unrelated problem
        # (e.g. a genuine SyntaxError in a file under test) that must remain a
        # hard error exactly as before.
        #
        # Deliberately does NOT parse pytest's human-readable error text (e.g.
        # "not found: ..." / "found no collectors for ...") -- that's not a
        # stable API and could silently break across pytest versions. Instead:
        # run a full, unfiltered `--collect-only` pass (no explicit IDs) and
        # see which of the originally-requested IDs are actually in the real,
        # current collected set. See `_collect_all_node_ids`'s docstring for
        # why that pass itself failing (2/3/4) means "not a stale-ID problem,
        # something else is genuinely broken" and must fall through to the
        # unchanged hard-error path below.
        #
        # Only a *successful, item-yielding* collection (exit code 0) is
        # trusted. NO_TESTS_COLLECTED (exit 5) -- the whole-suite walk finding
        # literally zero items -- is deliberately NOT treated as "confirmed
        # empty" here, even though it's excluded from the *error* check
        # elsewhere in this file for a normal run. Confirmed empirically why
        # this distinction matters: a project file that doesn't match
        # pytest's default `python_files` discovery glob (e.g. `mod.py`
        # instead of `test_mod.py`) makes a whole-suite `--collect-only` find
        # zero items (exit 5) even though an explicit node ID pointing at a
        # real, currently-passing test in that same file (`mod.py::test_ok`)
        # resolves and runs completely fine on its own -- explicit node IDs
        # bypass the discovery glob, whole-suite discovery does not. Trusting
        # exit 5 here would have reported that genuinely-real, still-running
        # test as "missing" and pruned it -- exactly the silent
        # under-selection this whole recovery path exists to prevent, not
        # produce. The graph only ever learns an ID via pytest's own
        # discovery in the first place (a full run or a prior successful
        # selective run), so under a *stable* discovery config this can't
        # happen -- but discovery config (`testpaths`/`python_files`/rootdir
        # inference) can itself change between commits in a repo's real
        # history, and an empty collected set gives no way to tell "config
        # drift" apart from "everything really is gone." That is exactly the
        # brief's "uncertain" case: fail loud, don't guess.
        collect_exit_code, collected_ids = _collect_all_node_ids()
        if collect_exit_code == 0:
            collected = set(collected_ids)
            requested = list(test_ids)
            missing = sorted(t for t in requested if t not in collected)
            if missing:
                valid_ids = [t for t in requested if t in collected]
                if not valid_ids:
                    # every requested ID was stale -- nothing left to run, and
                    # that's not an error condition (mirrors the explicit
                    # `Some([])` "run nothing" case above).
                    return {"results": [], "coverage": {}, "error": None, "missing_test_ids": missing}

                _purge_project_modules()
                retry_plugin = _CoverageCollectorPlugin()
                retry_args = ["-p", "no:terminalreporter"] + valid_ids
                retry_exit_code = pytest.main(retry_args, plugins=[retry_plugin])
                retry_error = None
                if int(retry_exit_code) in (2, 3, 4):
                    # The still-valid IDs hit a real, different problem on
                    # retry (e.g. a SyntaxError elsewhere in the project that
                    # the original batch's stale ID happened to mask). This is
                    # NOT the self-healable case -- surface it as a hard error
                    # same as always, but still report the confirmed-stale IDs
                    # so the caller can prune those regardless; they were
                    # genuinely confirmed absent from a real, successful
                    # whole-suite collection above, independent of this retry
                    # failing.
                    retry_error = (
                        f"pytest exited with code {int(retry_exit_code)} on retry "
                        f"after pruning {len(missing)} stale test ID(s) that no "
                        "longer exist -- a different problem remains"
                    )
                return {
                    "results": retry_plugin.results,
                    "coverage": retry_plugin.coverage_by_test,
                    "error": retry_error,
                    "missing_test_ids": missing,
                }
            # missing is empty: every requested ID does still exist in the real,
            # current collected set, so the original failure is a real,
            # different problem (e.g. a genuine SyntaxError) -- fall through to
            # the unchanged hard-error path below rather than swallowing it.
        # collect_exit_code != 0 (2/3/4 the collect-only pass itself failed, or
        # 5 it found nothing at all): the collected set can't be trusted
        # either way -- fall through to the unchanged hard-error path below
        # rather than guessing.

    error = None
    if int(exit_code) in (2, 3, 4):
        error = (
            f"pytest exited with code {int(exit_code)} without completing a normal "
            "run -- collection likely failed (e.g. a SyntaxError in a file under "
            "test, or a requested test ID that no longer exists)"
        )
    return {"results": plugin.results, "coverage": plugin.coverage_by_test, "error": error, "missing_test_ids": []}


def _clear_stale_bytecode_cache():
    """Remove any __pycache__ directories already on disk under the project directory
    before this worker starts running tests. `sys.dont_write_bytecode` (set above)
    stops *this* process from writing new .pyc files, but it doesn't stop it from
    reading ones that already existed on disk -- e.g. left over from the agent's own
    earlier manual `pytest` run -- which could carry the same same-second-mtime
    staleness risk described above.
    """
    cwd = os.getcwd()
    for root, dirs, _files in os.walk(cwd):
        if "__pycache__" in dirs:
            shutil.rmtree(os.path.join(root, "__pycache__"), ignore_errors=True)
            dirs.remove("__pycache__")


def main():
    _clear_stale_bytecode_cache()
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        command = json.loads(line)
        if command.get("cmd") == "run_tests":
            response = _run_tests(command.get("test_ids"))
            sys.stdout.write(json.dumps(response) + "\n")
            sys.stdout.flush()


if __name__ == "__main__":
    main()

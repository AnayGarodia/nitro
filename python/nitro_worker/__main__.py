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


class _SingleIdCollectPlugin:
    """Used only by `_check_single_id`'s solo `--collect-only` call for exactly one
    test ID at a time. Records several independent signals via pytest's own hooks
    -- never by parsing pytest's human-readable error text, which is not a stable
    API across versions.

    Every hook used here (`pytest_sessionstart`, `pytest_collectstart`,
    `pytest_itemcollected`, `pytest_collectreport`,
    `pytest_collection_modifyitems`, `pytest_collection_finish`) is an old,
    stable, NON-`firstresult` pytest hook, so every registered implementation is
    always invoked and no other plugin can short-circuit ours. That matters
    because this worker runs under whatever pytest the *target repo* has
    installed, not the one nitro was developed against. `pytest_collection` was
    deliberately NOT used for the "did collection begin" signal even though it
    reads more directly: it IS `firstresult`, so another plugin returning
    non-None could stop our implementation ever running, which would silently
    turn a legitimate self-heal into a hard error.

    The signals:

    1. `pytest_itemcollected` + `pytest_collection_modifyitems` (unioned into
       `ids`) -- did the requested ID actually get collected? `itemcollected` is
       the load-bearing one: it fires from pytest's own `genitems` walk, BEFORE
       any `pytest_collection_modifyitems` implementation runs. Sourcing `ids`
       from `modifyitems` alone was a real defect (see the fix report): a
       `conftest.py` that filters `items[:]` -- an ordinary, widely-used pattern
       -- registers its own `modifyitems` implementation that can run BEFORE this
       plugin's, so a real, valid, currently-passing test would be observed as
       "not collected" and wrongly confirmed stale. `modifyitems` is still
       unioned in rather than dropped, so an ID *injected* by some other plugin's
       `modifyitems` (and which therefore never fired `itemcollected`) still
       counts as resolved -- the union only ever widens `_VALID`, which is the
       safe direction.
    2. `pytest_collectreport` -- did any collection genuinely FAIL, or get
       SKIPPED, as opposed to simply "no node matched this ID"? Load-bearing,
       not redundant: pytest gives BOTH "this ID doesn't exist" and "this ID
       exists but its own module has a real collection error (e.g. a genuine
       SyntaxError)" the *same* exit code -- a UsageError, exit 4 -- confirmed
       empirically (see the fix report). `pytest_collectreport` fires for every
       collection attempt, including failed and skipped ones, and only fires
       with `report.failed = True` when something genuinely broke during
       collection -- never for "this specific ID just doesn't resolve to
       anything."

       `report.skipped` is tracked separately and treated identically, because a
       `CollectReport` has THREE outcomes, not two. A module skipped at import
       time -- `pytest.skip(..., allow_module_level=True)`, and therefore also
       the extremely common `pytest.importorskip("optional_dep")` idiom -- comes
       back `failed=False, skipped=True` with zero items collected, while pytest
       still builds the file's `Module` collector. Reading only `failed` sees no
       failure, sees the file was reached, and concludes the ID is gone: a real,
       valid test pruned from the graph permanently just because the machine
       running it lacks an optional dependency. Nothing about the test changed;
       only the environment did. Confirmed empirically -- a genuinely stale ID
       and a module-level-skipped one differ in NOTHING else, not exit code, not
       collected items, not collector nodeids.

       This is scoped to COLLECTION reports specifically, never to skipping in
       general: an ordinary `@pytest.mark.skip` on a single test is a different
       mechanism entirely -- that test is collected normally, fires
       `pytest_itemcollected`, and is classified valid before any skip signal is
       consulted; its skip only takes effect later, at run time. Treating
       per-test skips as inconclusive would disable self-healing for the very
       large fraction of real test files that contain one.
    3. `pytest_sessionstart` + `pytest_collection_finish` -- did pytest actually
       reach and complete a collection phase at all? Also load-bearing, and also
       not inferable from the exit code: a broken `conftest.py` (an `ImportError`
       or `SyntaxError` in it) fails during config/conftest loading, BEFORE the
       session ever starts, so NO collection machinery runs -- no
       `pytest_collectreport`, no collected items -- producing the exact same
       (not resolved, no collection error) signal shape as a genuinely deleted
       test, while also exiting 4. Confirmed empirically for a broken conftest at
       the project root and in an ancestor directory of the target, for both
       `ImportError` and `SyntaxError`: both hooks stay unfired. In every
       genuinely-stale case measured, both fire.
    4. `pytest_collectstart` (`collector_ids`) -- which collectors pytest
       actually built. Used for positive confirmation that pytest genuinely got
       as far as collecting the target's own containing FILE before failing to
       find this specific name inside it.
    """

    def __init__(self):
        self.ids = set()
        self.collector_ids = set()
        self.collection_error = False
        self.collection_skipped = False
        self.session_started = False
        self.collection_finished = False

    def pytest_sessionstart(self, session):
        self.session_started = True

    def pytest_collectstart(self, collector):
        nodeid = getattr(collector, "nodeid", None)
        if nodeid is not None:
            self.collector_ids.add(str(nodeid))

    def pytest_itemcollected(self, item):
        self.ids.add(item.nodeid)

    def pytest_collection_modifyitems(self, items):
        for item in items:
            self.ids.add(item.nodeid)

    def pytest_collectreport(self, report):
        if report.failed:
            self.collection_error = True
        if report.skipped:
            self.collection_skipped = True

    def pytest_collection_finish(self, session):
        self.collection_finished = True


_VALID = "valid"
_STALE = "stale"
_INCONCLUSIVE = "inconclusive"


def _check_single_id(test_id):
    """Classifies exactly one test ID as `_VALID`, `_STALE`, or `_INCONCLUSIVE`, via
    its own solo `--collect-only` call naming that ID directly as an explicit
    target.

    Naming the ID as its own explicit target is the general fix for a whole class
    of "whole-suite discovery can be narrower than explicit-ID resolution" bugs
    found empirically while developing this fix (see the fix report): pytest's
    `python_files`, `testpaths`, `norecursedirs`, and
    `collect_ignore`/`collect_ignore_glob` all restrict only *implicit*,
    no-target-given directory walks -- none of them apply once a specific target
    (a file, directory, or exact node ID) is named directly, which is exactly what
    a real selective run's explicit IDs already do. An earlier version of this
    recovery path ran one whole-suite, no-explicit-IDs `--collect-only` pass and
    diffed the requested IDs against what it found; that approach was falsified in
    round after round of adversarial review -- first `python_files`, then
    `testpaths`, then `norecursedirs`/`collect_ignore` all turned out to make a
    whole-suite pass silently omit some real, valid, currently-passing test.
    Checking one ID at a time, each as its own explicit target, is structurally
    immune to the entire class: it never performs a directory walk that any of
    those options (current or future) could prune, so it can't be fooled by
    whichever one a project happens to set.

    `_STALE` is the only classification that lets an ID be pruned from the
    dependency graph, so it is returned ONLY on positive evidence that pytest
    really did look for this ID in a working session and simply did not find it.
    Everything else -- including every way of failing to establish that -- is
    `_INCONCLUSIVE`, which keeps today's hard-error behavior. A false `_STALE` is a
    silently-skipped test, the one failure this project exists to prevent; a false
    `_INCONCLUSIVE` is only a missed self-heal opportunity, which surfaces loudly.

    The positive evidence required for `_STALE`, all of it from pytest's own
    hooks:

    - pytest reached AND completed a collection phase (`pytest_sessionstart` and
      `pytest_collection_finish` both fired). A broken `conftest.py`, a bad
      plugin, or any other setup-level failure aborts before this, and is
      otherwise indistinguishable from a genuinely deleted test.
    - no collection genuinely failed OR was skipped (`pytest_collectreport`
      never fired with `report.failed` or `report.skipped`), i.e. the ID isn't
      merely unreachable because its own module (or something that module
      imports) is broken, or because that module opted itself out at import
      time via `pytest.skip(..., allow_module_level=True)` /
      `pytest.importorskip(...)`. In both of those cases pytest never looked
      inside the module for names at all, so its silence about this ID says
      nothing about whether the ID exists.
    - AND one of:
      - pytest actually built a collector for the target's own containing file
        (so the file was reached, imported, and walked -- pytest looked inside it
        and this specific name wasn't there), or
      - that file does not exist on disk at all (the ordinary "the whole test
        file was deleted" case, where there is nothing left for pytest to build a
        collector from; the absence is verified directly rather than inferred).

      Requiring one of these two is what keeps any *future* variant of the
      silent-exclusion class -- some not-yet-known way for a real, existing file
      to be skipped without pytest reporting a failure -- landing on the hard
      error rather than on a wrong prune.
    """
    _purge_project_modules()
    plugin = _SingleIdCollectPlugin()
    try:
        pytest.main(["--collect-only", "-q", "-p", "no:terminalreporter", test_id], plugins=[plugin])
    except Exception:
        # `pytest.main` normally converts failures into an exit code, but it can
        # still raise straight through the caller -- confirmed empirically with an
        # unimportable plugin named in the target repo's own `addopts` (`-p
        # no_such_plugin`), which propagates an ImportError out of
        # `pytest.main`. Whatever the cause, an exception here means this check
        # established nothing at all about the ID, which is the definition of
        # inconclusive. Never let it read as "confirmed stale", and never let it
        # kill this long-lived worker process mid-classification.
        return _INCONCLUSIVE

    if test_id in plugin.ids:
        return _VALID
    if plugin.collection_error or plugin.collection_skipped:
        return _INCONCLUSIVE
    if not (plugin.session_started and plugin.collection_finished):
        return _INCONCLUSIVE

    file_part = test_id.split("::")[0]
    if file_part in plugin.collector_ids or not os.path.exists(file_part):
        return _STALE
    return _INCONCLUSIVE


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
        # Checks each originally-requested ID individually via its own solo
        # `--collect-only` call (`_check_single_id`) rather than one
        # whole-suite pass diffed against the request. See `_check_single_id`'s
        # docstring for why: a whole-suite pass (an earlier version of this
        # function) can itself be narrower than what a specific explicit ID
        # resolves to, for any of several independent pytest discovery-config
        # reasons (`python_files`, `testpaths`, `norecursedirs`,
        # `collect_ignore`/`collect_ignore_glob` were each found, empirically,
        # to cause exactly this) -- checking one ID at a time as its own
        # explicit target is structurally immune to all of them at once,
        # rather than needing a special case matched to each. Also never parses
        # pytest's human-readable error text (e.g. "not found: ..." / "found no
        # collectors for ...") -- not a stable API across pytest versions.
        #
        # An ID only ever lands in `stale_ids` on positive evidence that pytest
        # genuinely looked for it and did not find it. Every other outcome --
        # including every way the check itself failed to establish anything --
        # lands in `broken_ids`, which cannot be pruned and keeps the run's
        # existing hard-error behavior.
        valid_ids = []
        stale_ids = []
        broken_ids = []
        for requested_id in test_ids:
            classification = _check_single_id(requested_id)
            if classification == _VALID:
                valid_ids.append(requested_id)
            elif classification == _STALE:
                stale_ids.append(requested_id)
            else:
                # _INCONCLUSIVE: this specific ID's own solo check either hit a
                # real, different collection problem (e.g. a genuine
                # SyntaxError in a file it needs to import) or never got far
                # enough to establish anything at all (e.g. a broken
                # `conftest.py` that aborts pytest before collection even
                # begins). Uncertain, not gone: must not be pruned.
                broken_ids.append(requested_id)

        if stale_ids and not broken_ids:
            # Every requested ID is either confirmed valid or confirmed
            # stale -- the clean self-healable case.
            if not valid_ids:
                # every requested ID was stale -- nothing left to run, and
                # that's not an error condition (mirrors the explicit
                # `Some([])` "run nothing" case above).
                return {"results": [], "coverage": {}, "error": None, "missing_test_ids": sorted(stale_ids)}

            _purge_project_modules()
            retry_plugin = _CoverageCollectorPlugin()
            retry_args = ["-p", "no:terminalreporter"] + valid_ids
            retry_exit_code = pytest.main(retry_args, plugins=[retry_plugin])
            retry_error = None
            if int(retry_exit_code) in (2, 3, 4):
                # The still-valid IDs hit a real, different problem on retry
                # (rare: each was individually confirmed collectible on its
                # own moments ago, so this would mean something changed, or a
                # batch-level interaction the individual checks couldn't see).
                # This is NOT the self-healable case -- surface it as a hard
                # error same as always, but still report the confirmed-stale
                # IDs so the caller can prune those regardless; they were
                # genuinely confirmed absent via their own isolated checks,
                # independent of this retry failing.
                retry_error = (
                    f"pytest exited with code {int(retry_exit_code)} on retry "
                    f"after pruning {len(stale_ids)} stale test ID(s) that no "
                    "longer exist -- a different problem remains"
                )
            return {
                "results": retry_plugin.results,
                "coverage": retry_plugin.coverage_by_test,
                "error": retry_error,
                "missing_test_ids": sorted(stale_ids),
            }
        elif stale_ids and broken_ids:
            # Some IDs are confirmed stale (safe to prune), but at least one
            # OTHER id hit a genuine, different collection problem on its own
            # solo check. This is NOT the clean self-healable case: a real,
            # unresolved problem remains, so this must still surface as a
            # hard error, unchanged -- but the confirmed-stale IDs were
            # established via their own completely independent, isolated
            # checks, so it's still safe (and correct) to prune those
            # regardless of the unrelated broken one.
            return {
                "results": plugin.results,
                "coverage": plugin.coverage_by_test,
                "error": (
                    f"pytest exited with code {int(exit_code)} without completing a normal "
                    "run -- collection likely failed (e.g. a SyntaxError in a file under "
                    "test, or a requested test ID that no longer exists)"
                ),
                "missing_test_ids": sorted(stale_ids),
            }
        # No stale IDs found at all -- every requested ID is either genuinely
        # valid or genuinely broken. Nothing here is confirmed stale, so this
        # isn't the self-healable case at all: fall through to the unchanged
        # hard-error path below rather than swallowing a real problem.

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

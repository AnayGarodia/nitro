import importlib
import importlib.machinery
import importlib.util
import json
import os
import py_compile
import sys
import warnings

import pytest

# coverage.py is only needed on the ctrace fallback path (interpreters without
# sys.monitoring, or NITRO_TRACER=ctrace); the sys.monitoring fast path is pure
# stdlib. Importing it lazily is what lets the daemon's EMBEDDED copy of this
# worker (materialized into .nitro/ by nitrod, no pip install anywhere) run on
# a machine that has pytest but not coverage.py. When coverage.py is absent,
# `coverage` stays None -- `_ensure_coverage_started` raises a structured error
# if the fallback path is actually reached -- and CoverageWarning becomes a
# stand-in Warning subclass nothing ever raises, so the narrow
# `warnings.simplefilter` guards around nitro's own instrumentation calls keep
# working unchanged.
try:
    import coverage
    from coverage.exceptions import CoverageWarning
except ImportError:  # pragma: no cover -- exercised via the embedded worker

    coverage = None

    class CoverageWarning(Warning):
        pass

from nitro_worker import _module_cache, _sysmon_tracer

# CPython's default .pyc bytecode cache is validated against the source file's mtime
# truncated to whole seconds (plus size). Two edits to the same file landing in the
# same wall-clock second -- entirely plausible for an agent doing rapid edit/rerun
# cycles through this persistent worker -- produce an identical (mtime, size) cache
# key even though the file's *content* changed, so the loader would silently hand
# back stale, pre-edit bytecode. Confirmed empirically: writing "return 1" then
# "return 2" to the same file within one second produced two different high-precision
# os.stat() mtimes but the same truncated-to-seconds pyc-header mtime.
#
# `sys.dont_write_bytecode = True` stays on, unconditionally, for exactly the reason
# above -- but it now protects only ONE remaining consumer of mtime-based caching, not
# all of them. pytest's own assertion-rewrite machinery
# (`_pytest.assertion.rewrite.AssertionRewritingHook`, which is what actually compiles
# every TEST file and every `conftest.py` -- never plain `importlib`/
# `SourceFileLoader`) maintains its own, separate .pyc cache with its own hand-rolled
# validity check (`_read_pyc`/`_write_pyc` in that module), and that check is
# hard-coded to timestamp+size only: it rejects any pyc whose header flags aren't
# exactly `b"\x00\x00\x00\x00"`, i.e. it doesn't understand -- and actively refuses --
# a hash-based pyc at all. Confirmed by reading `_pytest/assertion/rewrite.py` in a
# real pytest>=7 install: `_read_pyc` logs that as "invalid pyc (unsupported flags)"
# and discards it. There is no way to make THAT cache safe against the same-second-edit
# collision short of not using it, and `write = not sys.dont_write_bytecode` in
# `AssertionRewritingHook.exec_module` is precisely pytest's own on/off switch for it.
# Leaving this flag on keeps test files and conftest.py exactly as safe -- and exactly
# as uncached, recompiled from source on every import -- as they were before this
# change.
#
# What follows adds hash-based caching for the OTHER, usually much larger category
# this flag also used to block entirely: every module loaded through plain
# `SourceFileLoader` -- ordinary project source modules (application/library code the
# tests import) AND their own dependencies (pytz, dateutil, pytest's own plugins,
# ...) -- none of which ever touch pytest's rewrite hook at all. See
# `_patched_source_get_code`'s docstring below for why this deliberately isn't scoped
# to project files only.
# `sys.dont_write_bytecode` only gates the NATIVE write-on-cache-miss path inside
# `SourceFileLoader.get_code` -- it does NOT gate `py_compile.compile()` (an explicit,
# direct write) and does NOT gate reading back an already-valid pyc. Confirmed
# empirically: with `dont_write_bytecode = True` left on, `py_compile.compile()`
# still writes a pyc to disk, and a subsequent plain `import` of that module still
# finds and reuses it -- pyc mtime provably unchanged across the import, proof it was
# read rather than rewritten -- right up until the source content actually changes,
# at which point the reused pyc's own stored hash stops matching and it's
# transparently recompiled instead of silently trusted.
sys.dont_write_bytecode = True

# Route every pyc this process writes -- the explicit CHECKED_HASH writes below, and
# also the *location* pytest's own (mtime-based, still switched off by the flag above)
# rewrite cache would use if it were ever turned on -- to nitro's own state directory
# instead of the target project's tree. `.nitro/` is already the established
# convention for nitro's own per-project state (see `.nitro/graph.json`); putting the
# bytecode cache next to it keeps this worker from ever writing a `__pycache__` into a
# repo nitro doesn't own, and -- since `.nitro` is already hardcoded into nitro-core's
# `NEVER_SCANNED_COMPONENTS` on the Rust side -- means this cache can never be
# mistaken for a changed project file by the diff scanner, even in a project that
# hasn't gitignored `.nitro/` itself. Being nested under the TARGET project's own
# `.nitro/` (rather than some shared global cache) also makes this automatically safe
# across the different projects this worker binary serves over its lifetime: two
# projects can never collide on a cache key because they are never in the same
# directory tree.
#
# `os.getcwd()` here, at module import time rather than per-call, is deliberate and
# matches the existing assumption throughout this file (see `_purge_project_modules`,
# `_relativize`): this worker is spawned with its cwd already set to the target
# project's root -- confirmed by every test in this suite, which pass `cwd=project` to
# `Popen` -- and that cwd never changes for the life of the process, so it is safe to
# capture once, this early, before any project module has ever been imported.
_PROJECT_ROOT = os.getcwd()
_PYCACHE_DIR = os.path.join(_PROJECT_ROOT, ".nitro", "pycache")
sys.pycache_prefix = _PYCACHE_DIR


def _pyc_is_fresh(source_path, cache_path):
    """True only if `cache_path` is a CHECKED_HASH pyc whose stored source hash
    matches `source_path`'s CURRENT on-disk content -- never trusts mtime or size.

    Reading is cheap (open two files, hash one), which is the whole point: it lets
    `_precompile_if_stale` skip the far more expensive `py_compile.compile()` call for
    every file that hasn't actually changed, while still reading the ACTUAL bytes on
    disk every single time -- so a same-second edit (identical truncated mtime,
    identical size, different content) is caught exactly as intended, unlike the
    default TIMESTAMP-mode check this whole file exists to avoid.

    Any doubt at all -- missing file, truncated header, wrong magic number (e.g. a pyc
    from a different Python version or a corrupt write), not hash-based, or hash-based
    but not CHECKED (i.e. UNCHECKED_HASH, which this worker never writes but a foreign
    tool theoretically could leave behind) -- returns False. That only ever costs one
    redundant recompile; it never risks treating something as fresh that might not be.
    """
    try:
        with open(source_path, "rb") as f:
            source_bytes = f.read()
        with open(cache_path, "rb") as f:
            header = f.read(16)
    except OSError:
        return False
    if len(header) < 16 or header[:4] != importlib.util.MAGIC_NUMBER:
        return False
    flags = int.from_bytes(header[4:8], "little")
    hash_based = flags & 0b1 != 0
    checked = flags & 0b10 != 0
    if not (hash_based and checked):
        return False
    return header[8:16] == importlib.util.source_hash(source_bytes)


def _precompile_if_stale(source_path):
    """Ensure `source_path` has a CHECKED_HASH pyc that matches its CURRENT content,
    (re)compiling one if the existing cache -- if any -- doesn't verifiably match.

    Called from `_patched_source_get_code` below, immediately before the real
    `SourceFileLoader.get_code` runs for a project source file, so that by the time
    that original, un-reimplemented method looks for a cached pyc, one that is either
    already known-fresh or has just been freshly (re)written is waiting for it, and it
    takes its own fast validate-and-reuse path instead of a full AST compile.

    `py_compile.compile(..., doraise=False)` degrades safely on a genuine SyntaxError
    in the target's own file: it prints a warning and writes nothing, rather than
    raising -- so a broken file simply falls through with no cache, and the ORIGINAL
    `get_code` call right after this one hits that exact same SyntaxError and raises it
    exactly as it would have without this function existing at all (see
    `test_worker_reports_error_when_collection_fails_entirely`). Any other failure here
    (e.g. the file being deleted out from under this call by a concurrent edit) is
    swallowed for the same reason: this whole function is a best-effort SPEED
    optimization layered in front of behavior that is already correct on its own, so a
    failure in it must never be allowed to break -- or even change the error message
    of -- a run that would otherwise have worked.
    """
    try:
        cache_path = importlib.util.cache_from_source(source_path)
        if _pyc_is_fresh(source_path, cache_path):
            return
        py_compile.compile(
            source_path,
            cfile=cache_path,
            doraise=False,
            invalidation_mode=py_compile.PycInvalidationMode.CHECKED_HASH,
        )
    except Exception:
        pass


_ORIGINAL_SOURCE_GET_CODE = importlib.machinery.SourceFileLoader.get_code


def _patched_source_get_code(self, fullname):
    """Seed a fresh CHECKED_HASH pyc before delegating to the real
    `SourceFileLoader.get_code`, which then transparently validates and reuses it (or,
    on a genuine hash mismatch, recompiles) using its own unmodified logic -- this
    patch never re-implements that validation itself, only ensures a hash-based cache
    exists for it to find.

    Deliberately NOT scoped to files under `_PROJECT_ROOT`, even though the ONLY files
    `_purge_project_modules` ever needs recompiled-from-fresh-content are project
    files: `sys.pycache_prefix` (set above) redirects pyc lookups for EVERY import in
    this process, project file or not, away from wherever that dependency's own
    `__pycache__` would normally be -- including a third-party package's already-warm,
    pip-install-time-populated cache. With `sys.dont_write_bytecode` left on and this
    patch scoped only to project files, every dependency the target's test suite
    imports (pytz, dateutil, pytest's own plugins, ...) would silently lose the free
    caching it already had before this change, and pay a full recompile on every
    single worker process for the rest of this worker's life -- confirmed
    empirically: importing three real third-party packages with `sys.pycache_prefix`
    set to an empty directory and `dont_write_bytecode = True` took ~7.4s against
    ~1.7s for the same import with neither set, on this machine. Handling every file
    `SourceFileLoader` loads, not just project ones, restores that caching (and, since
    it is now hash-verified rather than trusted from a pre-existing timestamp-based
    pyc, makes it MORE robust than what dependencies had before) at the cost of a
    one-time-per-project seed pass the first time each dependency is imported by any
    worker process for that project -- amortized across every later worker process
    this daemon spawns for the same project, since `.nitro/pycache` persists on disk
    across process restarts, not just within one process's lifetime.

    This function only ever decides whether to WRITE a candidate cache; deciding
    whether to TRUST what ends up on disk is left entirely to the untouched original
    `get_code` immediately after. So even if `_precompile_if_stale` had a bug and
    wrongly believed some file's cache was fresh, `get_code`'s own logic still
    independently reads the pyc header, recomputes the source hash from the CURRENT
    file content, and compares -- that comparison is what CHECKED_HASH means -- and it
    only ever executes bytecode that passed it. Confirmed empirically, both directions:
    a file precompiled once and then edited with its mtime pinned to the exact same
    truncated-second value as before the edit is correctly detected as changed and
    recompiled through this patch; and, separately, even with this patch never running
    a second time at all for that file, plain `import` alone still detects that same
    same-second edit and serves the new content -- because a pyc seeded as CHECKED_HASH
    once stays CHECKED_HASH (and therefore hash-verified) on every subsequent write and
    load from then on, not just the first. That guarantee has nothing to do with which
    file it is, which is exactly why widening this patch beyond the project root has
    no correctness cost: CHECKED_HASH is hash-verified on every load regardless of
    whose file it is.
    """
    path = getattr(self, "path", None)
    if path and path.endswith(".py"):
        _precompile_if_stale(path)
    return _ORIGINAL_SOURCE_GET_CODE(self, fullname)


importlib.machinery.SourceFileLoader.get_code = _patched_source_get_code


class _CoverageCollectorPlugin:
    """A pytest plugin that attributes coverage to each individual test rather than
    only to the run as a whole -- that per-test attribution is exactly what the
    dependency graph needs.

    It does that with coverage.py's *dynamic context* feature: ONE long-lived
    `Coverage()` instance for the whole `pytest.main()` invocation, with
    `cov.switch_context(item.nodeid)` labelling every line recorded from that
    point on as belonging to that test. Per-test file/line attribution is then
    extracted once, after the whole run, by querying the accumulated
    `CoverageData` one context at a time (see `finalize`).

    An earlier version instead constructed a brand-new `Coverage()` and called
    `start()`/`stop()`/`get_data()` around every single test. That is where this
    worker's measured per-test overhead came from, and it was the reason nitro
    benchmarked SLOWER than plain pytest -- the exact opposite of the point of
    this project. `Coverage.start()` builds an `InOrOut` matcher, which re-derives
    `sysconfig.get_paths()` from scratch (~30 calls, each doing regex-based path
    template substitution) every time an instance is constructed -- a cost that
    only needs paying once per process, but was being paid once per test. Profiled
    against a real 1902-test suite, that single line of setup was 38% of total run
    time, and `sysconfig._extend_dict` was the largest `tottime` entry in the whole
    profile. Switching to one instance plus `switch_context()` cut the
    worker-vs-bare-pytest ratio by roughly 70-80% on two independent real repos,
    and was verified to produce byte-for-byte identical per-test attribution on
    the full suite of both (1902/1902 and 981/981 tests, zero mismatches) --
    it changes only HOW coverage is orchestrated, never WHAT is measured.

    Each test's context still spans its *entire* per-item protocol (setup, call,
    and teardown), because the `switch_context()` labelling it and the result
    recording for it both live in a hookwrapper on `pytest_runtest_protocol`
    rather than reacting to the "call" phase alone -- so this plugin still
    produces exactly one result per collected item. That matters because a test whose
    fixture setup raises (or that gets skipped) never reaches a "call" phase
    report at all: an implementation that only reacts to `report.when == "call"`
    silently drops that test from the response entirely -- no result, no coverage,
    nothing -- which is worse than reporting it wrong, since the daemon has no way
    to know the test was even collected. Bracketing the whole protocol guarantees
    exactly one result per collected item regardless of which phase it failed in.

    Tracing now spans the gaps *between* consecutive protocols too (it is started
    once and stopped once, instead of being torn down and rebuilt around each
    test). Anything the target project executes in such a gap -- e.g. its own
    `conftest.py` hook implementations reacting to a just-finished test, or
    session-scoped fixture teardown after the final test -- is therefore labelled
    with the preceding test's context instead of with no test at all. That is
    over-attribution, never under-attribution: the direction that can only cause a
    test to be re-run when it need not have been, never the silent under-selection
    this project exists to prevent. Measured against the full suites of both
    fixtures above -- under a core that supports dynamic contexts, which
    `_ensure_coverage_started` now forces and then verifies -- it produced zero
    attribution differences in practice. That scoping is load-bearing, not a
    caveat: under a core that does NOT support contexts the same code
    under-attributes badly, which is why the core is no longer left to default.
    """

    def __init__(self):
        self.results = []
        self.coverage_by_test = {}
        # file -> lines executed with NO test context open, i.e. during collection
        # and import. See `pytest_sessionstart` and `finalize`.
        self.import_coverage = {}
        self._current_reports = []
        self._cov = None
        # The sys.monitoring fast path (see `_sysmon_tracer`'s module doc for
        # why it exists and why its attribution is set-identical to the
        # coverage.py path). Exactly one of `_sysmon`/`_cov` is ever non-None.
        self._sysmon = None
        self._cov_running = False
        # Set only if coverage.py hands back a core that can't record dynamic
        # contexts. Read by `_run_tests` so that aborted run surfaces as its own
        # precise error rather than as the generic "collection likely failed" text
        # that pytest's INTERNAL_ERROR exit code would otherwise map to.
        self.core_error = None

    @pytest.hookimpl(tryfirst=True)
    def pytest_load_initial_conftests(self, early_config, parser, args):
        """Start tracing BEFORE any conftest.py loads, so a project module a
        conftest imports at its own module level is measured too.

        `pytest_load_initial_conftests` is the hook pytest's own core plugin
        uses to actually import every `conftest.py` under the rootdir, and it
        fires before `pytest_configure`, which fires before `pytest_sessionstart`
        -- where this tracer used to start (see the historical note on that hook
        below). A `conftest.py` that does `import lib` at module level -- an
        ordinary way to expose a fixture built from project code -- runs `lib`'s
        module-level statements right there, before collection, before
        `pytest_sessionstart`, and (previously) before tracing had even started.
        Nothing recorded that execution, so `lib` never got an entry in
        `file_import_regions`, and absence there is deliberately treated as
        "uncertain" (see `graph.rs`'s `impacted_tests_with_regions`): every test
        covering `lib` fell back to full-file granularity on every future edit to
        it, forever, even a no-op trailing comment. Confirmed end to end against
        a real fixture (`arrow`, whose `tests/conftest.py` imports `arrow.arrow`
        at module level): before this fix, appending a trailing comment to
        `arrow/arrow.py` reselected all 306 tests that cover it, even though the
        file's own block/preamble hashes were verified byte-identical
        before and after. That is over-selection, not the unsafe direction this
        project exists to prevent, but it defeats nitro's own selectivity for
        every project whose conftest imports its own source at module level --
        an extremely ordinary shape, not a corner case.

        `tryfirst=True` on this specific hook, not a hookwrapper and not plain:
        pytest-cov (7.1.0) registers its own `pytest_load_initial_conftests` as
        `tryfirst=True` too, and starts ITS collector synchronously inside it
        (`CovPlugin.__init__` -> `self.start(...)`) before returning -- so by the
        time nitro's own tryfirst hookimpl runs, pytest-cov's collector, if
        present, is already active and on top of coverage.py's collector stack.
        Nitro's `_ensure_coverage_started()` call here then becomes the new top,
        pausing pytest-cov's -- the same "nitro nested inside any other
        collector" invariant `pytest_runtestloop` below relies on for the rest
        of the run, just established one hook earlier. A plain (non-tryfirst)
        hookimpl here would run AFTER pytest's own core conftest-loading
        implementation on this same hook (which is unprioritized, i.e. strictly
        later than any `tryfirst`), which is exactly the too-late timing this
        fix exists to move away from.
        """
        self._ensure_coverage_started()

    def pytest_sessionstart(self, session):
        """Fallback start, for the case this plugin was not passed to
        `pytest.main()` early enough for `pytest_load_initial_conftests` to
        fire on it -- see that hook (above) for where tracing now starts in the
        ordinary case, and for why: it needs to run before conftest.py loads,
        which is before this hook fires. `_ensure_coverage_started` is
        idempotent (guarded by `self._cov is not None`), so calling it again
        here when the earlier hook already ran is a no-op, not a double-start.
        """
        self._ensure_coverage_started()

    @pytest.hookimpl(hookwrapper=True, trylast=True)
    def pytest_runtestloop(self, session):
        """Bracket the whole run loop -- start tracing before the first test, stop
        it after the last one.

        Using this hook -- rather than starting in `__init__` and stopping after
        `pytest.main()` returns -- is load-bearing. coverage.py keeps a single
        global STACK of active collectors: starting one *pauses* the one beneath
        it, and `Collector.stop()` asserts that the instance being stopped is the
        one on top, so nitro's instance has to be strictly nested inside any other
        coverage instance alive in the same session.

        A target repo with `--cov=...` in its own `addopts` (an ordinary thing to
        have) is exactly that case: pytest-cov starts its collector from
        `pytest_configure` and stops it from its OWN `pytest_runtestloop` wrapper.
        Bracketing the run loop here puts nitro's instance strictly inside that.
        Verified against a real pytest-cov install (pytest-cov 7.1.0, pytest
        9.1.1) driving a repo with `--cov=.` in its `pytest.ini`: as written, the
        run completes clean with correct per-test attribution, while deleting this
        bracketing (leaving the tracer to be stopped only after `pytest.main()`
        returns) trips pytest-cov's own `stop()` assertion and turns the whole run
        into an INTERNALERROR -- reproduced, and pinned by
        `test_worker_coexists_with_a_target_repo_that_runs_its_own_coverage`.

        `trylast=True` is deliberate insurance rather than a fix for an observed
        failure, and is honestly labelled as such: it forces this wrapper to be
        the innermost one no matter what else is registered, which is always the
        safe position for a nested collector. Dropping it was measured NOT to
        break either the pytest-cov repo above or that test -- with today's
        registration order nitro already lands innermost on its own. It is kept
        because that ordering is incidental, and the failure it would cause if it
        ever changed (nitro's collector paused for the whole run, recording
        nothing, every test coming back touching no files) is a SILENT
        under-selection, the one class of bug this project exists to prevent.
        """
        self._ensure_coverage_started()
        try:
            yield
        finally:
            self._stop_coverage()

    def _ensure_coverage_started(self):
        """Start the tracer, on first use: the sys.monitoring fast path when the
        interpreter has it and the COVERAGE tool slot is free, the coverage.py
        path otherwise (or under `NITRO_TRACER=ctrace`, the fast path's escape
        hatch). See `_sysmon_tracer`'s module doc for the speed/equivalence
        argument; `test_worker_sysmon_and_ctrace_tracers_attribute_identically`
        pins the two paths producing the same attribution.

        Also called from `pytest_runtest_protocol` as a fallback, so a test that
        somehow runs without this plugin's `pytest_runtestloop` wrapper having
        fired is still measured rather than silently reported as touching nothing.
        """
        if self._sysmon is not None:
            return
        if self._cov is None and (
            os.environ.get("NITRO_TRACER", "").strip() != "ctrace"
            and _sysmon_tracer.available()
        ):
            tracer = _sysmon_tracer.SysMonitoringTracer(os.getcwd())
            try:
                tracer.start()
            except ValueError:
                # The COVERAGE tool slot is taken -- a target repo's own
                # coverage tooling is running coverage.py's sysmon core in this
                # process. Not an error: fall through to the coverage.py path,
                # which nests inside other collectors the proven way.
                pass
            else:
                self._sysmon = tracer
                self._cov_running = True
                return
        if self._cov is not None:
            # Restart a stopped instance rather than building a new one: `start()`
            # on an existing `Coverage` keeps the `CoverageData` it already
            # accumulated, whereas replacing `self._cov` would silently discard
            # every context recorded so far. Not reachable through pytest's current
            # control flow (the run-loop wrapper only stops after the last
            # protocol), but `switch_context()` raises on a stopped instance, so the
            # guard is one condition away from being complete and is cheap to close.
            if not self._cov_running:
                with warnings.catch_warnings():
                    warnings.simplefilter("ignore", category=CoverageWarning)
                    self._cov.start()
                self._cov_running = True
            return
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
        # The `warnings.catch_warnings()` filters here and around `switch_context()`
        # and `cov.stop()` are defense in depth for the same class of problem from a
        # different angle: they're scoped narrowly around nitro's OWN instrumentation
        # calls, never around the `yield` that runs the actual test code. That's
        # deliberate: real warnings from the actual test/project code must stay
        # governed entirely by the target project's own `filterwarnings` config,
        # exactly as they would running plain pytest. Nitro must not change a
        # project's own test semantics, only avoid crashing from its own
        # instrumentation overhead.
        if coverage is None:
            self.core_error = (
                "nitro cannot collect per-test coverage: this interpreter has no "
                "sys.monitoring COVERAGE slot available (Python < 3.12, or "
                "NITRO_TRACER=ctrace was set) and coverage.py is not installed. "
                "Install coverage (`pip install coverage`) or run under "
                "Python 3.12+."
            )
            raise RuntimeError(self.core_error)
        cov = coverage.Coverage(data_file=None, source=[os.getcwd()], config_file=False)
        # Force a tracer core that can actually record dynamic contexts. This whole
        # plugin attributes coverage per test via `switch_context()`, and NOT every
        # coverage.py core supports that.
        #
        # On CPython >= 3.14 coverage.py defaults to `core=sysmon`
        # (`env.SYSMON_DEFAULT = CPYTHON and PYVERSION >= (3, 14)`), the
        # `sys.monitoring` backend, whose `Core` sets `supports_dynamic_contexts =
        # False`. Worse than merely ignoring contexts: `sysmon_line_lines()` records a
        # line and then returns `DISABLE`, which tells `sys.monitoring` to stop
        # delivering LINE events for that line permanently. So the FIRST test to
        # execute a given line gets credit and every later test that runs the same
        # line records nothing. Two tests calling one shared helper -- the
        # overwhelmingly common shape in a real repo -- come back with the helper
        # attributed to only one of them.
        #
        # That is silent UNDER-attribution, the one failure direction this project
        # exists to prevent. It defeats the daemon's safety net rather than tripping
        # it: the helper still lands in `known_files` via the first test, so
        # `impacted_tests`' "unknown file -> run everything" fallback never fires, and
        # the second test is silently dropped from a run reported as normal. Confirmed
        # end to end through the real JSON protocol on this repo's own dev venv
        # (CPython 3.14.6, coverage 7.15.4): the pre-context implementation reported
        # the helper for both tests, the context-based one for only the first.
        #
        # coverage.py cannot infer the intent for us -- it decides whether contexts
        # are needed from the `dynamic_context` CONFIG setting and context-switcher
        # plugins (`dynamic_contexts=(should_start_context is not None)`), neither of
        # which nitro uses, since it switches contexts through the runtime API. And
        # `Coverage.__init__` takes no `core` argument, so this has to be set on the
        # config object after construction -- which also, deliberately, overrides a
        # target environment that exports `COVERAGE_CORE=sysmon`.
        #
        # `ctrace` rather than a hardcoded `pytrace`: coverage.py's own `core.py`
        # falls back to `pytrace` by itself when the C extension is unavailable, and
        # both of those support dynamic contexts. So this is correct on any
        # interpreter, not a 3.14-specific patch.
        cov.config.core = "ctrace"
        with warnings.catch_warnings():
            warnings.simplefilter("ignore", category=CoverageWarning)
            cov.start()
        self._cov = cov
        self._cov_running = True

        # Verify the capability instead of trusting it. The bug above was a SILENT
        # capability mismatch, and the only signal coverage.py offers for it is a
        # `CoverageWarning` that this plugin deliberately swallows (that filter has to
        # stay -- it is what stops nitro's own instrumentation from crashing a target
        # repo configured with `filterwarnings = error`). Un-swallowing it would only
        # be loud for the few targets that turn warnings into errors, so it is not an
        # adequate substitute for checking directly.
        #
        # This aborts on POSITIVE identification of a context-incapable core, never on
        # mere absence of proof, and the difference is not pedantic -- nitro is
        # pip-installed into the TARGET repo's environment and spawned as plain
        # `python3 -m nitro_worker`, so the coverage.py version here is whatever that
        # repo pinned, not one nitro chooses. Both attributes consulted below are
        # relatively recent private internals: `Coverage._core` does not exist at all in
        # early 7.x, and `Core.supports_dynamic_contexts` is newer still (absent as late
        # as 7.10). Treating "attribute missing" as failure would hard-abort every run
        # against those versions -- a total outage on environments whose only core is
        # CTracer, which supports contexts perfectly well. Aborting on absence trades a
        # silent wrong answer for a loud wrong answer, not for a right one.
        #
        # THREE independent danger signals, because coverage.py has moved where this
        # information lives twice, and each signal is blind outside its own era. The
        # windows were established by installing each version and reading all three
        # under `COVERAGE_CORE=sysmon`, not inferred from changelogs:
        #
        #   version | supports_dynamic_contexts | _core.tracer_class | _collector._trace_class
        #   7.4-7.6 | absent                    | absent             | "SysMonitor"
        #   7.7-7.8 | absent                    | "SysMonitor"       | absent
        #   7.9+    | absent until ~7.15, then published | (pin wins: "CTracer")   | absent
        #
        #   - `supports_dynamic_contexts is False` -- the explicit capability flag, on
        #     versions new enough to publish one.
        #   - `_core.tracer_class` naming SysMonitor -- covers 7.7-7.8, where the sysmon
        #     core existed and was selectable via the `COVERAGE_CORE` env var but the
        #     `config.core` setting used above to override it did not yet exist.
        #   - `_collector._trace_class` naming SysMonitor -- covers 7.4-7.6, where
        #     `Coverage._core` does not exist at all, so BOTH of the above read as
        #     "nothing to see". Verified by reproducing the original bug end to end on
        #     coverage 7.5.0 / CPython 3.12 with `COVERAGE_CORE=sysmon`: without this
        #     third signal the run completes with `error: None` and the shared helper
        #     silently missing from the second test.
        #
        # Those versions are below the `coverage>=7.9` floor in pyproject.toml, but that
        # floor is declarative: it constrains a fresh install and does nothing about an
        # environment that already has, or later downgrades to, an older coverage. A
        # floor is not a runtime guarantee, so the guard does not lean on it.
        #
        # If coverage.py ever renames these internals AND adds another context-incapable
        # core, this check goes quiet. That residual risk is carried by
        # `test_worker_attributes_a_shared_helper_to_every_test_that_uses_it`, which
        # asserts the actual end-to-end property rather than any internal's name.
        core = getattr(cov, "_core", None)
        collector = getattr(cov, "_collector", None)
        tracer_names = [
            getattr(getattr(core, "tracer_class", None), "__name__", ""),
            getattr(getattr(collector, "_trace_class", None), "__name__", ""),
        ]
        incapable_tracer = next((n for n in tracer_names if "sysmon" in n.lower()), "")
        if getattr(core, "supports_dynamic_contexts", None) is False or incapable_tracer:
            self.core_error = (
                "nitro cannot collect per-test coverage: coverage.py selected a tracer "
                "core that does not support dynamic contexts "
                f"({incapable_tracer or tracer_names[0] or core!r}). Per-test attribution "
                "would be silently incomplete, which can cause tests to be skipped, so "
                "this run was aborted instead."
            )
            raise RuntimeError(self.core_error)

    def _stop_coverage(self):
        """Stop tracing, keeping the collected data for `finalize` to query.

        A no-op if tracing was never started (no test ever ran, e.g. collection
        failed outright) or has already been stopped -- `Coverage.stop()` on a
        never-started instance asserts inside coverage.py, which would kill this
        long-lived worker mid-command on exactly the error paths that most need a
        clean response.
        """
        if not self._cov_running:
            return
        self._cov_running = False
        if self._sysmon is not None:
            self._sysmon.stop()
            return
        with warnings.catch_warnings():
            warnings.simplefilter("ignore", category=CoverageWarning)
            try:
                self._cov.stop()
            except AssertionError:
                # Some OTHER coverage.py collector -- started after nitro's own,
                # e.g. a target project's hand-rolled `coverage.Coverage()`, or an
                # unusual pytest-cov timing this worker does not otherwise expect
                # -- took over the top of coverage.py's collector stack and never
                # yielded it back before this call. `Collector.stop()` asserts the
                # instance being stopped is on top and raises a plain
                # `AssertionError` otherwise (see `coverage/collector.py`).
                #
                # Starting nitro's own tracer at `pytest_load_initial_conftests`
                # (see that hook above) is what makes this reachable: it is now
                # nitro's OWN tracer that starts first, before conftest.py loads,
                # so any target collector that starts later -- at
                # `pytest_configure` or after -- becomes the new top and pauses
                # nitro's for the rest of the run, the mirror image of the
                # nesting `pytest_runtestloop` above otherwise guarantees against
                # pytest-cov specifically (which starts at this SAME early hook,
                # so the ordinary case is unaffected).
                #
                # Per-test coverage recorded while paused is missing, not merely
                # imprecise -- exactly the silent-under-selection failure mode
                # this project exists to prevent, so this aborts the whole run
                # rather than letting `finalize` report incomplete data as if it
                # were a normal result.
                self.core_error = (
                    "nitro's coverage collector was no longer the active one when "
                    "it tried to stop -- another coverage.py collector in this "
                    "process started after it and never yielded control back. "
                    "Per-test coverage recorded during that window cannot be "
                    "trusted, so this run was aborted instead of reporting it."
                )

    @pytest.hookimpl(hookwrapper=True)
    def pytest_runtest_protocol(self, item, nextitem):
        self._current_reports = []
        self._ensure_coverage_started()
        # Normalized ONCE here and used for both the coverage context label and
        # the reported result, so `finalize`'s per-id context queries and the
        # daemon's graph always speak the same (cwd-relative) id -- see
        # `_cwd_relative_nodeid` for why rootdir-relative ids collapsed
        # monorepo selection permanently.
        nodeid = _cwd_relative_nodeid(
            item.nodeid, getattr(item.config, "rootpath", None)
        )
        if self._sysmon is not None:
            self._sysmon.switch_context(nodeid)
        else:
            with warnings.catch_warnings():
                warnings.simplefilter("ignore", category=CoverageWarning)
                # Everything traced from here until the next test's switch_context
                # is labelled with this test's node ID. No tracer is installed or
                # torn down here -- that happens once per run, in the wrapper above.
                self._cov.switch_context(nodeid)
        try:
            yield  # runs the real setup/call/teardown protocol and its logreports
        finally:
            self._record_result(nodeid)

    def finalize(self):
        """Extract per-test coverage from the accumulated data, stopping tracing
        first if the run-loop wrapper above didn't get to (e.g. `pytest.main()`
        raised straight through).

        MUST be called after `pytest.main()` returns and before anything reads
        `coverage_by_test` -- `_run_pytest_with_coverage` does both in a `finally`.
        """
        self._stop_coverage()
        if self._sysmon is not None:
            tracer, self._sysmon = self._sysmon, None
            for rel_file, lines in tracer.contexts.get("", {}).items():
                if lines:
                    self.import_coverage[rel_file] = sorted(lines)
            for result in self.results:
                context = tracer.contexts.get(result["id"], {})
                self.coverage_by_test[result["id"]] = {
                    rel_file: sorted(lines) for rel_file, lines in context.items() if lines
                }
            self._reconcile_warm_import_coverage()
            return
        cov, self._cov = self._cov, None
        if cov is None or self.core_error is not None:
            # `_stop_coverage` can set `core_error` (a collector-stack conflict --
            # see its own comment) on its way through above. `cov.get_data()`
            # against a collector that was paused mid-run by something else is
            # exactly the untrustworthy state that error exists to abort, so this
            # must not proceed to extract and report it as if it were normal.
            return
        data = cov.get_data()
        # Hoisted out of the per-test loop deliberately: measured_files() is NOT
        # filtered by the query context (it lists every file present in the data),
        # so it returns the same set on every iteration.
        measured_files = data.measured_files()

        # Lines executed with NO test context open. coverage.py records those under
        # the empty context, which is what everything traced before the first
        # `switch_context()` call lands in -- i.e. all of collection and import.
        # Queried with the same exact-match `set_query_context` the per-test loop
        # uses, so this is genuinely "no context" and not a catch-all.
        data.set_query_context("")
        for measured_file in measured_files:
            lines = data.lines(measured_file)
            if lines:
                self.import_coverage[_relativize(measured_file)] = sorted(lines)

        for result in self.results:
            nodeid = result["id"]
            # Singular `set_query_context`, which matches a context name EXACTLY.
            # Not `set_query_contexts` (plural), which regex-matches: a parametrized
            # node ID like `test_x.py::test_y[a-b]` is full of regex metacharacters
            # and would match the wrong tests, or none.
            data.set_query_context(nodeid)
            touched = {}
            for measured_file in measured_files:
                # With `source=` set, measured_files() includes every file coverage.py
                # *discovered* under that source tree for reporting completeness -- not
                # just files this test actually executed a line in. Left unfiltered, a
                # sibling module this test never called into would show up as "touched"
                # by every single test in the run, destroying per-test attribution. Only
                # count files with at least one recorded line hit -- and `lines()`, unlike
                # `measured_files()`, IS filtered by the query context set above, so this
                # is what makes the attribution per-test.
                #
                # The line numbers themselves are reported, not just the fact that the
                # file was touched. They are what lets the daemon tell "this file
                # changed" apart from "this file changed somewhere this test can reach"
                # -- without them, appending a comment to a module re-runs every test
                # that has ever executed a line in it. This is the same
                # context-filtered `lines()` call that already decided membership, so
                # it costs nothing extra and measures nothing new: only the result is
                # kept in full instead of being reduced to a boolean.
                lines = data.lines(measured_file)
                if lines:
                    touched[_relativize(measured_file)] = sorted(lines)
            self.coverage_by_test[nodeid] = touched
        self._reconcile_warm_import_coverage()

    def _reconcile_warm_import_coverage(self):
        """Two halves of keeping `import_coverage` truthful under the module
        cache (`_module_cache`'s doc has the full argument). Freshly measured
        entries are REMEMBERED, keyed to the imported content's hash, so a
        later run that keeps the module warm can still answer for it. And
        modules that stayed warm THIS run -- imported earlier, unchanged, no
        import-time code re-executed for the tracer to see -- get their
        remembered lines merged back in, because to the daemon an absent entry
        means "never measured", which erases this file's selectivity for every
        future edit. `setdefault`, never overwrite: a fresh measurement always
        beats a memory."""
        root = os.getcwd()
        for rel_file, lines in self.import_coverage.items():
            _module_cache.remember_import_lines(os.path.join(root, rel_file), lines)
        for abs_file, lines in _module_cache.warm_import_lines(root).items():
            self.import_coverage.setdefault(_relativize(abs_file), list(lines))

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

        # Did the test's body actually run to a verdict, or was it merely collected?
        # `passed` alone cannot answer that: a skipped test produces no failed report,
        # so it reports as passing -- which is the right thing to tell the run summary
        # and the wrong thing to tell nitro's result cache, which must only ever
        # suppress a future run on evidence that the test really executed and passed.
        # Any `skipped` report in the protocol means the body did not run to a
        # verdict: `skip`/`skipif`/`importorskip` skip at setup, and an `xfail` is
        # reported as skipped at call. Checked across the whole protocol rather than
        # the call phase alone, because a setup-time skip has no call report at all.
        executed = failed_report is not None or not any(r.skipped for r in reports)

        self.results.append(
            {
                "id": nodeid,
                "passed": failed_report is None,
                "duration_ms": int(duration * 1000),
                "failure_detail": failure_detail,
                "executed": executed,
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
        # Captured at sessionstart so every recorded id can be normalized to
        # the cwd-relative space the REQUESTED id lives in -- without this, a
        # monorepo rootdir made a perfectly alive test unfindable by name and
        # the "is it gone" comparison below said yes (task #147).
        self._rootpath = None

    def pytest_sessionstart(self, session):
        self.session_started = True
        self._rootpath = str(getattr(session.config, "rootpath", "") or "")

    def pytest_collectstart(self, collector):
        nodeid = getattr(collector, "nodeid", None)
        if nodeid is not None:
            self.collector_ids.add(_cwd_relative_nodeid(str(nodeid), self._rootpath))

    def pytest_itemcollected(self, item):
        self.ids.add(_cwd_relative_nodeid(item.nodeid, self._rootpath))

    def pytest_collection_modifyitems(self, items):
        for item in items:
            self.ids.add(_cwd_relative_nodeid(item.nodeid, self._rootpath))

    def pytest_collectreport(self, report):
        if report.failed:
            self.collection_error = True
        if report.skipped:
            self.collection_skipped = True

    def pytest_collection_finish(self, session):
        self.collection_finished = True


class _WholeSuiteCollectPlugin:
    """Used only by `_collect_tests`: records what a no-explicit-targets
    `pytest --collect-only` pass actually resolved to, plus the signals needed to
    decide whether that answer can be trusted.

    The list itself comes from `session.items` at `pytest_collection_finish`, and
    the choice of that hook over the `pytest_itemcollected` /
    `pytest_collection_modifyitems` union that `_SingleIdCollectPlugin` uses is
    load-bearing, because the two plugins are answering opposite questions.
    `_SingleIdCollectPlugin` asks "does this ID exist at all", so it wants the
    WIDEST possible view and unions every signal -- an ID seen anywhere means "not
    gone". This plugin asks "what would a run execute", so it wants the NARROWEST
    accurate view: the item list after every `pytest_collection_modifyitems`
    implementation has run. `pytest_itemcollected` fires during pytest's `genitems`
    walk, BEFORE `modifyitems`, so a union would resurrect items the target repo
    deliberately deselected (a `-m` marker expression in its own `addopts`, a
    conftest that filters `items[:]`) -- and naming a deselected ID explicitly on
    the command line RUNS it. That would make a pooled fallback execute strictly
    more tests than the sequential one it replaces: a different answer, not a
    faster one. `pytest_collection_finish` fires after `modifyitems`, and
    `session.items` at that point is precisely the list `pytest_runtestloop` is
    about to be handed.

    The trust signals mirror `_SingleIdCollectPlugin`'s, with ONE deliberate
    difference: a SKIPPED collect report is not disqualifying here.

    A module that opts itself out at import time -- `pytest.importorskip(...)`, or
    `pytest.skip(..., allow_module_level=True)` -- produces `skipped=True` with zero
    items. For `_check_single_id` that is fatally ambiguous, because pytest never
    looked inside the module for names and therefore said nothing about whether a
    particular ID exists. Here the question is different and the same fact answers
    it cleanly: pytest will not run anything from that module, and it will not run
    anything from it in the real fallback run either, because BOTH passes perform
    the identical no-argument discovery from the same working directory. Excluding
    it from the list is not an omission, it is the correct answer. A FAILED collect
    report is disqualifying, because that is a module pytest tried and could not
    read -- the run itself would have failed too, and the whole list is then
    suspect.
    """

    def __init__(self):
        self.item_ids = []
        self.rootpath = None
        self.collection_error = False
        self.session_started = False
        self.collection_finished = False

    def pytest_sessionstart(self, session):
        self.session_started = True

    def pytest_collectreport(self, report):
        if report.failed:
            self.collection_error = True

    def pytest_collection_finish(self, session):
        self.collection_finished = True
        # A node ID is only meaningful RELATIVE TO ROOTDIR, and the caller
        # hands these back to pytest as command-line targets resolved from the
        # WORKING DIRECTORY -- so they are normalized to cwd-relative right
        # here, the same normalization every other boundary applies. (This
        # used to be a refusal that forced monorepos onto the sequential
        # fallback path; see `_cwd_relative_nodeid` for the full history.)
        rootpath = str(getattr(session.config, "rootpath", "") or "")
        self.rootpath = rootpath
        self.item_ids = [
            _cwd_relative_nodeid(item.nodeid, rootpath) for item in session.items
        ]


def _collect_response(test_ids, error):
    """The one response shape a `collect_only` probe ever produces.

    `collected_test_ids` is ALWAYS a list here, never absent, even when `error` is
    set. That is what lets the caller tell "this worker understands the probe and
    is telling me the answer is untrustworthy" apart from "this worker predates the
    probe and just ran the whole suite instead" -- the latter is the only way the
    field can be missing. See `WorkerResponse::collected_test_ids` on the Rust side.
    """
    return {
        "results": [],
        "coverage": {},
        "import_coverage": {},
        "error": error,
        "missing_test_ids": [],
        "collected_test_ids": test_ids,
    }


def _collect_tests():
    """Discover, live, exactly which tests a `test_ids: None` ("run everything")
    command would execute right now -- without executing them.

    This exists so the daemon can spread a full-suite safety-fallback run across a
    pool of workers instead of running it on one. Partitioning needs a concrete list
    of IDs, and the ONLY list that preserves the completeness of today's fallback is
    the one pytest itself produces from the same discovery it would perform for the
    real run: same working directory, same config, same conftests, same
    `testpaths`/`python_files`/`norecursedirs`/`collect_ignore`, same
    `modifyitems` hooks, no explicit targets. Any list assembled from remembered
    state instead -- e.g. every test ID a dependency graph has previously recorded
    coverage for -- is a list that cannot contain a test function or test file added
    since it was last written, and partitioning against it would silently drop that
    brand-new test from a run whose entire purpose is to be complete.

    No coverage instrumentation is installed for this pass, deliberately: nothing is
    executed, so there is nothing to attribute, and the real run that follows
    re-imports everything from scratch anyway (`_run_tests` calls
    `_purge_project_modules` first). It is also the reason this pass is much cheaper
    than the run it plans.

    That re-import has a consequence worth stating: collection IS importing, so on
    whichever worker answers the probe, every test module's IMPORT-TIME side effects
    execute twice for one fallback -- once here, once in the run. Test bodies do not
    (pinned by `test_collect_only_does_not_execute_anything`), and module-level side
    effects are already a thing pytest users are warned about, but a module that
    e.g. appends to a file on import will do it one extra time on that one worker.

    Every failure mode returns an `error` rather than raising, and every path
    returns a response, so `main` always writes exactly one line per command. A
    missing line would leave the daemon blocked on a read until its own timeout
    fired -- turning a speed feature into a stall.
    """
    _purge_stale_project_modules()
    plugin = _WholeSuiteCollectPlugin()
    try:
        with _pytest_stdout_silenced():
            exit_code = pytest.main(
                ["--collect-only", "-q"] + _base_pytest_args(), plugins=[plugin]
            )
    except Exception as e:  # noqa: BLE001 -- see `_check_single_id` for the same reasoning
        # `pytest.main` normally converts failures into an exit code, but it can
        # still raise straight through (e.g. an unimportable plugin named in the
        # target repo's own `addopts`). That establishes nothing about the suite,
        # and must never kill this long-lived worker.
        return _collect_response([], f"pytest raised during collection: {e}")

    if plugin.collection_error:
        return _collect_response(
            [], "a collect report failed -- at least one module could not be collected"
        )
    if not (plugin.session_started and plugin.collection_finished):
        # A broken `conftest.py`, a bad plugin, or any other setup-level failure
        # aborts before collection completes, so `session.items` describes nothing.
        return _collect_response(
            [], "pytest did not reach and complete a collection phase"
        )
    # THE ADDRESSABILITY PRECONDITION. A node ID is relative to pytest's ROOTDIR,
    # and the caller is going to hand these IDs straight back to pytest as
    # command-line targets, resolved from the WORKING DIRECTORY. Those two are the
    # same string only when rootdir IS the working directory.
    #
    # pytest resolves rootdir by walking the working directory's ANCESTORS for an
    # inifile anchor, so an anchor in any parent directory pulls rootdir above cwd
    # -- the ordinary shape of a monorepo sub-package, or any repo whose packaging
    # config sits at the root while nitro is run inside a package. The IDs then come
    # back prefixed (`sub/test_x.py::test_a`) and none of them resolve from cwd.
    # Measured on pytest 9.0.3 (see `ROOTDIR_ANCHORS` in the worker's tests): a
    # parent `pytest.ini`, `setup.py`, or `pyproject.toml` anchors it even with no
    # pytest config in it at all, and a `tox.ini`/`setup.cfg` anchors it only when
    # it carries a `[pytest]`/`[tool:pytest]` section. This check does not depend on
    # that list being complete -- it asks pytest where rootdir actually landed.
    #
    # Left unchecked that is not a slow run, it is a silent catastrophe, and the
    # whole chain was reproduced end to end: pytest cannot find any target and exits
    # 4; `_run_tests`' stale-ID self-heal then asks `_check_single_id` about each
    # one; that helper sees `os.path.exists("sub/test_x.py")` is False from cwd and
    # -- correctly, by its own rules -- confirms every ID GONE; the worker answers
    # `error: None, results: [], missing_test_ids: <the entire suite>`; and the
    # daemon prunes the whole graph, advances the file-hash baseline as though the
    # edit had been tested, and reports a clean run with zero failures. The graph is
    # then empty, so every later run falls back, probes, and does it again. The
    # sequential fallback this feature replaces was IMMUNE, because it named no IDs
    # at all -- so the one path that must never be lost is exactly the one that
    # would have been lost.
    #
    # Two independent checks, because they fail for different reasons and either
    # alone would be a single point of failure. Both err only toward `Sequential`,
    # which costs speed and nothing else.
    # rootdir-relative IDs are normalized to cwd-relative inside the plugin
    # now, so a monorepo rootdir no longer forces the sequential fallback.
    # The addressability check below is what actually guards dispatch: every
    # ID's file part must resolve from here, whatever made it not.
    unaddressable = next(
        (i for i in plugin.item_ids if not os.path.exists(i.split("::")[0])), None
    )
    if unaddressable is not None:
        # Belt and braces: whatever else could ever make an ID unusable as a target
        # -- a plugin rewriting node IDs, a future pytest changing how they are
        # composed -- shows up here without needing to have been predicted.
        return _collect_response(
            [],
            f"collected node ID {unaddressable!r} does not resolve to a file in the "
            "working directory, so this collection cannot be used as a target list",
        )
    # 0 = collected something, 5 = NO_TESTS_COLLECTED, which is a legitimate empty
    # answer for a project with no tests, not a failure. Anything else (2/3/4) means
    # pytest could not complete the pass.
    if int(exit_code) not in (0, 5):
        return _collect_response([], f"pytest exited with code {int(exit_code)} during collection")
    return _collect_response(list(plugin.item_ids), None)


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
    _purge_stale_project_modules()
    plugin = _SingleIdCollectPlugin()
    try:
        with _pytest_stdout_silenced():
            pytest.main(
                ["--collect-only", "-q"] + _base_pytest_args() + [test_id], plugins=[plugin]
            )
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

    if "::" not in test_id:
        # A bare file/directory PATH, not a `file::name` node ID. These only
        # arrive from a targeted `nitro run <paths>` (the graph's own IDs
        # always carry `::`), so the person-typed path is the thing to judge:
        # it is stale only when the path itself is gone from disk. A path that
        # exists is valid even when nothing was collected under it -- an empty
        # test directory is NO_TESTS_COLLECTED on the retry, not a prune. The
        # collector-id check below would misfire here: a real, collectible
        # file's own collector ID is exactly what `collector_ids` contains,
        # which for a node ID means "looked inside, name absent" but for a
        # path target just means "the file exists" -- the opposite verdict.
        return _STALE if not os.path.exists(test_id) else _VALID

    file_part = test_id.split("::")[0]
    if file_part in plugin.collector_ids or not os.path.exists(file_part):
        return _STALE
    return _INCONCLUSIVE


def _cwd_relative_nodeid(nodeid, rootpath):
    """pytest node IDs are ROOTDIR-relative; nitro's entire world -- the scan,
    the graph, dispatch arguments -- is CWD-relative. Those are the same string
    only when rootdir IS the working directory, and in a monorepo whose rootdir
    resolves to an ancestor (a parent pyproject.toml/setup.cfg), they diverge:
    the graph then remembers IDs like `pkg/tests/test_x.py::t` that fail to
    resolve as command-line targets from `pkg/`, exit 4, get misread as deleted
    tests, and the prune collapses selection to zero permanently (task #147,
    reproduced across three revisions). Normalizing at the boundary -- every
    place a node ID leaves pytest for nitro's protocol -- makes the two path
    spaces one.

    An ID whose file falls OUTSIDE the working directory is returned unchanged:
    it cannot be made cwd-relative without `..` segments that the Rust side's
    scan will never produce, so it stays a coarse always-reselected citizen
    rather than a wrong key.
    """
    if not rootpath:
        return nodeid
    path_part, sep, rest = nodeid.partition("::")
    if not path_part:
        return nodeid
    relative = os.path.relpath(os.path.join(str(rootpath), path_part), os.getcwd())
    if relative.startswith(".."):
        return nodeid
    relative = relative.replace(os.sep, "/")
    if relative == path_part:
        return nodeid
    return relative + sep + rest


def _relativize(path):
    """Project-relative when the file lives under the project directory, absolute
    when it does not.

    That split is load-bearing on the Rust side: the working-tree scan only ever
    produces project-relative keys, so an absolute key can never match a scanned
    file and a dependency on one can never be declared unchanged.
    """
    cwd = os.getcwd()
    if path.startswith(cwd):
        return os.path.relpath(path, cwd)
    return path


def _purge_stale_project_modules():
    """Evict only project modules whose file content changed since import (plus
    their reverse-import closure and, always, test/conftest modules) -- or fall
    back to `_purge_project_modules` whenever the selective answer cannot be
    trusted. See `_module_cache`'s module doc for the safety argument and the
    deliberately changed semantics (module state in unchanged files persists
    across invocations); `NITRO_MODULE_CACHE=off` restores the blanket purge.
    """
    _module_cache.purge_stale(os.getcwd(), _purge_project_modules)


_ENV_PREFIXES = tuple(
    {
        os.path.abspath(p) + os.sep
        for p in (
            sys.prefix,
            sys.exec_prefix,
            sys.base_prefix,
            sys.base_exec_prefix,
        )
        if p
    }
)


def _is_interpreter_environment_file(file):
    """True when `file` belongs to the running interpreter's own environment --
    the stdlib, or an installed package in site-/dist-packages -- rather than to
    the project's own source tree.

    Load-bearing for a project whose virtualenv lives INSIDE the project
    directory (`<project>/.venv`, the layout `python -m venv .venv` produces and
    the one most real repos use): every installed package, pytest and pluggy
    included, then passes the "lives under the project directory" test in
    `_purge_project_modules` and gets evicted between commands. Evicting
    pytest's own modules mid-worker-lifetime splits pytest into two generations
    of class objects: the worker's captured `pytest.main` catches the OLD
    `UsageError` class, while the fresh re-import raised the NEW one -- so an
    ordinary exit-4 condition (e.g. a stale parametrized test ID) escaped
    `pytest.main` entirely and killed the worker process instead of returning
    an exit code the self-heal path handles. Reproduced end to end on a real
    repo (marshmallow, whose datetime-based parametrize IDs go stale between
    collection and dispatch) and pinned by
    `test_worker_survives_a_stale_id_when_the_venv_lives_inside_the_project`.

    Installed packages are also never the code under test in the sense the
    purge exists for -- the agent edits project source, not site-packages -- so
    skipping them here loses nothing the module cache needed and avoids paying
    a full re-import of every third-party dependency on every command.
    """
    if file.startswith(_ENV_PREFIXES):
        return True
    normalized = file.replace(os.sep, "/")
    return "/site-packages/" in normalized or "/dist-packages/" in normalized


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
    # This worker materializes itself INSIDE the project it is testing
    # (`<project>/.nitro/embedded-worker/`), so every module of nitro's own
    # answers the "lives under the project directory" test above. Purging
    # them is never right -- they are not the code under test, and this
    # module is the running entry point: `sys.modules["__main__"]`.
    #
    # Deleting that key is not a harmless bookkeeping detail. CPython's
    # `inspect.getmodule` reads `sys.modules['__main__']` unguarded, so ANY
    # test that walks its own call stack -- `inspect.stack()`,
    # `traceback.extract_stack()`, a logging helper naming a logger after its
    # caller -- raises `KeyError: '__main__'` instead of running. That is what
    # made colorlog report 13 failures under nitro on a suite plain pytest
    # passes clean: its conftest names each logger `inspect.stack()[1][3]`.
    # A test that inspects frames is testing ITS code, not nitro's, and must
    # see an interpreter nitro has not quietly taken pieces out of.
    self_dir = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    self_prefix = self_dir + os.sep
    to_delete = []
    for name, module in sys.modules.items():
        if name == "__main__" or name == "nitro_worker" or name.startswith("nitro_worker."):
            continue
        file = getattr(module, "__file__", None)
        if file and (file == self_dir or file.startswith(self_prefix)):
            continue
        if file and _is_interpreter_environment_file(file):
            continue
        if file and (file == cwd or file.startswith(prefix)):
            to_delete.append(name)
            continue
        path = getattr(module, "__path__", None)  # namespace/regular packages
        if path:
            try:
                paths = list(path)
            except TypeError:
                paths = []
            if any(
                (p == cwd or p.startswith(prefix))
                and not _is_interpreter_environment_file(p)
                for p in paths
            ):
                to_delete.append(name)
    for name in to_delete:
        del sys.modules[name]
    importlib.invalidate_caches()


def _run_pytest_with_coverage(args):
    """Run one `pytest.main()` pass under a `_CoverageCollectorPlugin`, returning
    `(exit_code, plugin)` with the plugin's per-test coverage already extracted.

    The `finally` is load-bearing in two independent ways, which is why every
    coverage-collecting pytest run in this module goes through here rather than
    calling `pytest.main()` directly:

    1. The plugin now installs a tracer that outlives any single test. If
       `pytest.main()` raises straight through (which it can -- e.g. an
       unimportable plugin named in the target repo's own `addopts`), an
       un-stopped tracer would stay installed and keep tracing every subsequent
       command this persistent worker handles.
    2. Per-test coverage is only materialized into `plugin.coverage_by_test` by
       `finalize()`. Several callers below read that attribute on pytest's
       ERROR exit codes (2/3/4), i.e. on paths where the run did NOT complete
       normally -- so extraction has to be guaranteed on those paths too, not
       merely on the happy one.
    """
    plugin = _CoverageCollectorPlugin()
    try:
        with _pytest_stdout_silenced():
            try:
                exit_code = pytest.main(args, plugins=[plugin])
            except Exception:
                # `pytest.main` is documented to return an exit code, but an
                # exception can still escape it (observed in the wild: a
                # `UsageError` raised as a different class generation than the
                # one `_main`'s own handler catches, after this persistent
                # process's module purge evicted an in-project venv's pytest).
                # A raise here must never kill this long-lived worker -- map it
                # to USAGE_ERROR (4), the same exit pytest itself would have
                # returned, so `_run_tests`' error reporting and stale-ID
                # self-heal handle it exactly like a normal broken run.
                exit_code = 4
    finally:
        plugin.finalize()
    return exit_code, plugin




import contextlib


@contextlib.contextmanager
def _pytest_stdout_silenced():
    """Rebind sys.stdout to devnull for the duration of a `pytest.main` call.

    See `_base_pytest_args` for why the terminal reporter must stay
    registered; this is what keeps its output (and any target code's own
    collection-time prints) out of the stdout stream this worker speaks its
    line-oriented JSON protocol on. The worker's own response is written
    after the run, against the restored real stdout.
    """
    real = sys.stdout
    with open(os.devnull, "w") as sink:
        sys.stdout = sink
        try:
            yield
        finally:
            sys.stdout = real


def _base_pytest_args():
    """The argument prefix every pytest invocation this worker makes starts
    from: terminal reporting off (this process speaks line-oriented JSON on
    stdout), and the target's own pytest-cov, if installed, disabled.

    Disabling the target's coverage is a product decision, not a workaround.
    A selective or partitioned run makes the target's own coverage semantics
    meaningless-to-hostile: a 47-test selection can never satisfy a
    `--cov-fail-under=99` gate (every selective run would "fail" on coverage
    while its tests pass), and a pooled run has N workers contending on the
    same `.coverage` SQLite file and `coverage.xml`/`junit.xml` paths --
    measured wedging the whole run past the 120s daemon timeout on a real
    repo (arrow) whose addopts carry the full pytest-cov battery, while the
    same suite completes in 19s with coverage disabled. testmon documents the
    same incompatibility for the same reason. The gate belongs to CI, which
    should run plain pytest; `NITRO_TARGET_COV=keep` restores the old
    behavior for a target that insists.

    `--no-cov` (rather than `-p no:cov`) so pytest-cov itself handles the
    disabling through its own supported flag; passed only when pytest-cov is
    actually importable, because the flag does not exist otherwise.

    Terminal reporting stays ENABLED (just `-q`), a deliberate reversal of the
    original `-p no:terminalreporter`. Disabling the plugin outright made
    pytest's own assertion pretty-printer crash mid-failure
    (`Config.get_terminal_writer` asserts the plugin exists), burying every
    real assertion message under 40 lines of pytest-internal traceback --
    exactly the text an agent is trying to read. The protocol stays clean
    because `_pytest_stdout_silenced` rebinds `sys.stdout` to devnull around
    every `pytest.main` call: the reporter constructs its writer from the
    devnull stdout and renders failure reprs correctly into the void, and
    stray collection-time prints from target code can no longer interleave
    with this worker's one-JSON-line-per-command stdout contract either.
    """
    args = ["-q"]
    if os.environ.get("NITRO_TARGET_COV", "").strip() != "keep":
        if importlib.util.find_spec("pytest_cov") is not None:
            args.append("--no-cov")
    return args


def _run_tests(test_ids, extra_args=None):
    # extra_args: extra pytest arguments from a targeted `nitro run` (today a
    # `-k` expression), appended verbatim. They only ever NARROW what runs
    # within the requested targets -- selection safety is the daemon's concern
    # (a targeted run never advances its baseline), not this function's.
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
        return {"results": [], "coverage": {}, "import_coverage": {}, "error": None, "missing_test_ids": []}

    _purge_stale_project_modules()
    # This worker is a long-lived subprocess that the daemon talks to over stdin/stdout,
    # one JSON response per line, possibly across many commands in the same process
    # lifetime. pytest's built-in terminal reporter writes its banner/progress/summary
    # straight to real stdout by default, which would interleave arbitrary non-JSON text
    # with our protocol -- fine for a single request/response `communicate()` call, but
    # it corrupts a persistent line-oriented stdout stream. Disable it so stdout carries
    # nothing but our own JSON line.
    args = (
        _base_pytest_args()
        + list(extra_args or [])
        + (list(test_ids) if test_ids is not None else [])
    )
    exit_code, plugin = _run_pytest_with_coverage(args)

    # Checked before the exit-code handling below, and before the stale-ID self-heal
    # in particular. This abort also surfaces as an ERROR exit code, so without this
    # the run would be misread as "collection failed", sending the self-heal path off
    # to re-collect every requested ID one at a time and then report a misleading
    # cause. The real reason is environmental and has nothing to do with the test IDs.
    if plugin.core_error is not None:
        return {"results": [], "coverage": {}, "import_coverage": {}, "error": plugin.core_error, "missing_test_ids": []}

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
                return {"results": [], "coverage": {}, "import_coverage": {}, "error": None, "missing_test_ids": sorted(stale_ids)}

            _purge_stale_project_modules()
            retry_args = _base_pytest_args() + list(extra_args or []) + valid_ids
            retry_exit_code, retry_plugin = _run_pytest_with_coverage(retry_args)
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
                "import_coverage": retry_plugin.import_coverage,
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
                "import_coverage": plugin.import_coverage,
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
            "run -- collection likely failed (a SyntaxError in a file under test, "
            "a requested test ID that no longer exists, or imports failing because "
            f"this worker's interpreter is the wrong environment: {sys.executable}; "
            "set NITRO_PYTHON to override)"
        )
    return {
        "results": plugin.results,
        "coverage": plugin.coverage_by_test,
        "import_coverage": plugin.import_coverage,
        "error": error,
        "missing_test_ids": [],
    }


def _ensure_pycache_dir():
    """Create nitro's own bytecode-cache directory, and self-gitignore it, before this
    worker starts handling commands.

    Not required for `py_compile.compile()` to succeed -- it already creates whatever
    nested subdirectories a specific `cfile` path needs on its own. This exists so the
    `.gitignore` below can be written unconditionally on every worker startup, keeping
    this cache out of the target project's own commits even if the project's own
    top-level `.gitignore` doesn't mention `.nitro/`. (nitro-core's Rust side already
    keeps `.nitro/` out of ITS OWN diff scan regardless of the project's `.gitignore`
    -- see `NEVER_SCANNED_COMPONENTS` -- but that doesn't stop a plain `git add -A` in
    the target repo from picking up real files sitting there.)

    Failure here (e.g. a read-only project checkout) is swallowed rather than raised:
    it only means the cache never gets populated for this run, which just forgoes the
    speed win for that run -- `_precompile_if_stale`'s own `py_compile.compile()` call
    would hit the same `OSError` and is already guarded the same way, so a run can
    proceed correctly without this ever having succeeded.

    This worker no longer needs to clear stale `__pycache__` directories out of the
    target project's own tree the way an earlier version of this function did: with
    `sys.pycache_prefix` set above, nothing this worker does -- nor pytest's own
    assertion-rewrite cache, which also reads `sys.pycache_prefix` (see
    `_pytest.assertion.rewrite.get_cache_dir`) -- ever looks at a local `__pycache__`
    again, regardless of what is sitting in one from some earlier, unrelated tool run.
    Deleting those directories was itself a way of touching the target project's own
    working tree that this worker no longer has any functional need to do.
    """
    try:
        os.makedirs(_PYCACHE_DIR, exist_ok=True)
        gitignore_path = os.path.join(_PYCACHE_DIR, ".gitignore")
        if not os.path.exists(gitignore_path):
            with open(gitignore_path, "w") as f:
                f.write("*\n")
    except OSError:
        pass


def _prune_orphaned_pycs():
    """Delete cached pycs whose source file no longer exists, so the cache tracks
    the set of live source paths instead of growing monotonically forever.

    The realistic growth vector is agent churn: an agent that scaffolds and deletes
    scratch source modules daily leaves one orphaned pyc per deleted file, and
    nothing else ever reclaims them (`cache_from_source` is deterministic per
    source path, so EDITS overwrite in place -- only deletions leak). Deleted TEST
    files are not part of that vector: test files never get pycs in this tree at
    all (`sys.dont_write_bytecode` stays True and pytest's assertion rewriter
    honors it -- pinned by
    `test_worker_writes_bytecode_cache_under_dot_nitro_not_the_target_tree`), so
    `_precompile_if_stale`'s `py_compile` calls are this tree's only writer.
    Measured on a heavily-exercised real corpus checkout the whole cache was 128
    files / 3.2MB with 1 true orphan, so this is a slow leak, not an emergency --
    which is why one best-effort sweep per worker spawn (not per run, 3.2ms on
    that cache) is the right cadence.

    `source_from_cache` (which honors `sys.pycache_prefix`, set above) is the only
    orphan test used. Deliberately NOT pruned:

    - pycs whose cache tag differs from this interpreter's. The growth they cause
      is bounded (one extra mirror per interpreter upgrade, sources still extant)
      where agent churn is daily and unbounded -- not worth a rule that has to
      enumerate every tag another tool could legitimately own. Concretely: pytest
      DOES resolve its rewrite-cache location through `sys.pycache_prefix` (see
      `_pytest.assertion.rewrite.get_cache_dir`), so the day the
      dont-write-bytecode invariant above ever changes, rewritten test pycs with
      pytest's own `cpython-XXX-pytest-N.N.N` tag land in this tree, and a
      tag-mismatch rule would silently delete them all on every spawn.
    - anything `source_from_cache` cannot map back (foreign layout, the
      `.gitignore` this worker writes at the cache root): not ours to judge.

    Bottom-up `rmdir` clears directories the pruning emptied; a non-empty
    directory makes `rmdir` fail, which is the correct filter and why the errors
    are swallowed. Runs synchronously in `main` before any command is handled --
    a background thread here could emit line events into `sys.monitoring` while a
    test is executing and pollute that test's coverage attribution.
    """
    try:
        for dirpath, _dirnames, filenames in os.walk(_PYCACHE_DIR, topdown=False):
            for name in filenames:
                if not name.endswith(".pyc"):
                    continue
                cache_path = os.path.join(dirpath, name)
                try:
                    source_path = importlib.util.source_from_cache(cache_path)
                except ValueError:
                    continue
                if not os.path.exists(source_path):
                    try:
                        os.unlink(cache_path)
                    except OSError:
                        pass
            try:
                os.rmdir(dirpath)
            except OSError:
                pass
    except Exception:
        pass


def _strip_nitro_from_pythonpath():
    """Remove nitro's own worker directory from `PYTHONPATH` (see `main`).

    `sys.path` is already built from it, so this cannot affect what this
    process imports; it only stops nitro leaking into the environment the
    tests -- and any subprocess they spawn -- observe.
    """
    existing = os.environ.get("PYTHONPATH")
    if not existing:
        return
    self_dir = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    kept = [
        entry
        for entry in existing.split(os.pathsep)
        if entry and os.path.abspath(entry) != self_dir
    ]
    if len(kept) == len(existing.split(os.pathsep)):
        return
    if kept:
        os.environ["PYTHONPATH"] = os.pathsep.join(kept)
    else:
        # The user had no PYTHONPATH of their own; leaving an empty string
        # behind is not the same as unset (an empty entry means "cwd" to the
        # interpreter, and the warning reorder-python-imports prints keys off
        # the variable being present at all).
        del os.environ["PYTHONPATH"]


def main():
    _ensure_pycache_dir()
    _prune_orphaned_pycs()
    # The daemon passes nitro's worker directory on PYTHONPATH so this module
    # can be imported at all (see `worker.rs`). The interpreter reads that
    # variable exactly once, at startup, to build `sys.path` -- which is
    # already built by the time this line runs -- so dropping nitro's entry
    # from the environment now changes nothing about what this process can
    # import, and everything about what the TESTS see.
    #
    # They are entitled to see the environment they would have under plain
    # pytest. reorder-python-imports prints "$PYTHONPATH set, import order may
    # be unexpected" on stderr whenever the variable is set, and asserts on its
    # own exact stderr, so nitro's presence in the environment turned a passing
    # test red without touching a line of its code. The same leak would reach
    # any subprocess a test spawns, which is a subtler version of the same bug.
    #
    # Only nitro's own entry is removed; a PYTHONPATH the user set themselves
    # is part of their environment and is restored verbatim.
    _strip_nitro_from_pythonpath()
    # Keep any OTHER coverage.py instance in this process -- a target repo's
    # own pytest-cov, most commonly -- off the sys.monitoring backend. On
    # CPython 3.14+ coverage.py defaults to core=sysmon, and sys.monitoring
    # has exactly one COVERAGE tool slot, which nitro's own tracer claims
    # first: pytest-cov's collector then measures nothing and its summary
    # step crashes the whole session with NoDataError (reproduced live
    # against pytest-cov 7.1.0). Pinning the env to ctrace puts pytest-cov on
    # the settrace mechanism, fully disjoint from sys.monitoring, so both
    # sides collect complete data. `setdefault`: an explicit COVERAGE_CORE in
    # the target environment still wins. Nitro's own tracers never read this
    # -- the sysmon path doesn't construct a Coverage at all, and the ctrace
    # fallback already forces `cov.config.core = "ctrace"` explicitly.
    os.environ.setdefault("COVERAGE_CORE", "ctrace")
    # Before ANY project code can be imported: the import-edge/provenance
    # recording `_purge_stale_project_modules` relies on has to see every
    # project import from the very first command onward.
    _module_cache.install()
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        command = json.loads(line)
        if command.get("cmd") == "run_tests":
            # `collect_only` rides on `run_tests` rather than being its own `cmd`
            # value on purpose -- see `WorkerCommand::RunTests::collect_only` on the
            # Rust side. The short version: an unrecognised `cmd` gets no reply at
            # all from this loop, so a worker predating a new command would leave
            # the daemon reading a pipe that never produces a line. Riding on
            # `run_tests` means such a worker instead ignores the flag and runs the
            # whole suite, which is exactly the work the probe was planning.
            if command.get("collect_only"):
                response = _collect_tests()
                sys.stdout.write(json.dumps(response) + "\n")
                sys.stdout.flush()
            elif _fork_isolation_enabled():
                _run_tests_in_forked_child(
                    command.get("test_ids"), command.get("extra_args") or []
                )
            else:
                response = _run_tests(
                    command.get("test_ids"), command.get("extra_args") or []
                )
                sys.stdout.write(json.dumps(response) + "\n")
                sys.stdout.flush()


def _fork_isolation_enabled():
    """`NITRO_ISOLATE=fork`: run each command in a forked child instead of in
    this long-lived process.

    The trade, stated plainly. In-process mode (the default) keeps PROJECT
    modules warm across runs via the hash-gated module cache -- fastest, but a
    test that mutates global state in a module nitro judged unchanged leaks
    that state into later runs (the #133 shape; the flake quarantine catches
    the resulting false failures after the fact). Fork mode makes each run a
    pristine copy of a parent that has imported only pytest + nitro machinery
    and NO project code: perfect isolation, no leak possible, while still
    skipping interpreter startup and the pytest import bill that a cold spawn
    pays. Project imports and collection are re-paid every run -- that is the
    price of the isolation, measured rather than hidden. POSIX only, and the
    parent must stay single-threaded (it is: one stdin loop), which is what
    makes the fork safe.

    Why this is NOT the default (measured 2026-08-14, idle machine, 10
    seeded-edit agent-loop cycles per arm): on boltons (sub-second warm
    runs, the modal agent experience) fork added +45% mean per invocation
    (0.224s -> 0.325s); on click (~1.7s runs) +0.4%. The pre-registered
    rule was flip-if-under-15%, and the case that dominates agent sessions
    failed it by 3x. Isolation stays one env var away for suites that
    leak.
    """
    return os.environ.get("NITRO_ISOLATE", "").strip() == "fork" and hasattr(os, "fork")


def _run_tests_in_forked_child(test_ids, extra_args=None):
    """One command, one child. The child inherits stdout and writes the
    response line itself; the parent only reaps it -- writing from both sides
    of a fork is how interleaved garbage lands on a protocol pipe, so exactly
    one side ever writes.

    A child that dies without writing (segfault in an extension module, an
    OOM kill) would otherwise leave the daemon waiting on a line that never
    comes until its timeout; the parent detects the silent-death case via a
    sentinel byte the child writes on its way out and answers with a
    structured error itself.
    """
    sys.stdout.flush()
    sys.stderr.flush()
    read_fd, write_fd = os.pipe()
    pid = os.fork()
    if pid == 0:
        os.close(read_fd)
        code = 0
        try:
            response = _run_tests(test_ids, extra_args)
            sys.stdout.write(json.dumps(response) + "\n")
            sys.stdout.flush()
            os.write(write_fd, b"1")
        except BaseException:  # noqa: BLE001 -- a child must never escape into the parent's loop
            code = 1
        finally:
            os.close(write_fd)
            os._exit(code)
    os.close(write_fd)
    wrote = os.read(read_fd, 1)
    os.close(read_fd)
    os.waitpid(pid, 0)
    if not wrote:
        response = {
            "results": [],
            "coverage": {},
            "import_coverage": {},
            "error": "forked test process died before producing a response "
            "(crash in test or extension code under NITRO_ISOLATE=fork)",
            "missing_test_ids": [],
        }
        sys.stdout.write(json.dumps(response) + "\n")
        sys.stdout.flush()


if __name__ == "__main__":
    main()

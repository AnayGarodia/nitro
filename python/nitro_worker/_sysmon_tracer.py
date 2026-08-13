"""A per-test line tracer built directly on `sys.monitoring` (PEP 669).

Why this exists: coverage.py's context-capable cores (CTracer/PyTracer) cost
~80% wall-clock overhead on a real suite (measured on click: 4.9s bare ->
9.1s traced), because a trace function fires on EVERY line execution. Its fast
`sysmon` core doesn't pay that -- `sys.monitoring` lets a tool return DISABLE
after the first hit of a (code, line) pair so hot loops run untraced -- but
that core cannot do per-test attribution: coverage.py has no hook at test
boundaries, so the first test to touch a line absorbs it and every later test
records nothing (the exact silent under-attribution the worker's core guard
exists to refuse).

Nitro is not coverage.py: it OWNS the test boundary. `switch_context` is
called at the start of every test protocol, and `sys.monitoring.restart_events()`
there re-arms every DISABLEd (code, line) pair, so each test gets its own
first-hit of every line it executes. Per-test attribution comes out
SET-identical to the CTracer path -- both reduce to "the set of lines this
test executed at least once" -- at close to sysmon speed: within one test,
each line pays the callback exactly once, then runs at native speed.

Used when the interpreter has `sys.monitoring` (3.12+) and the COVERAGE tool
slot is free; the worker falls back to the coverage.py path otherwise, and
`NITRO_TRACER=ctrace` forces the fallback. The two paths are pinned equivalent
by `test_worker_sysmon_and_ctrace_tracers_attribute_identically`.
"""

import os
import sys


def available():
    """True when this interpreter can run the sys.monitoring tracer at all."""
    return hasattr(sys, "monitoring")


class SysMonitoringTracer:
    """Records, per context, the set of (file, line) pairs executed while that
    context was current. Contexts are switched by the caller at test-protocol
    boundaries; everything before the first switch lands in the "" context,
    exactly like coverage.py's empty dynamic context (import/collection time).
    """

    def __init__(self, project_root):
        self._root = os.path.join(project_root, "")
        # file path -> False (never trace) | str (traced, cached relative path)
        self._file_verdict = {}
        # context name -> {relative file -> set(lines)}
        self.contexts = {}
        self._current = self.contexts.setdefault("", {})
        self._tool_id = None

    def start(self):
        """Claim the COVERAGE tool slot and enable LINE events.

        Raises ValueError if another tool (e.g. a target repo's own pytest-cov
        running coverage.py's sysmon core) already holds the slot -- the caller
        treats that as "fall back to the coverage.py path", never as an error
        surfaced to the run.
        """
        mon = sys.monitoring
        tool_id = mon.COVERAGE_ID
        mon.use_tool_id(tool_id, "nitro")  # ValueError if taken -- caller falls back
        self._tool_id = tool_id
        mon.register_callback(tool_id, mon.events.LINE, self._on_line)
        mon.set_events(tool_id, mon.events.LINE)

    def _on_line(self, code, line_number):
        fname = code.co_filename
        verdict = self._file_verdict.get(fname)
        if verdict is None:
            verdict = self._classify(fname)
            self._file_verdict[fname] = verdict
        if verdict is False:
            return sys.monitoring.DISABLE
        lines = self._current.get(verdict)
        if lines is None:
            lines = self._current[verdict] = set()
        lines.add(line_number)
        # First hit recorded; silence this (code, line) until the next
        # restart_events() so the rest of this test runs it at native speed.
        return sys.monitoring.DISABLE

    def _classify(self, fname):
        """The same file scope the coverage.py path measures via `source=cwd`:
        real files under the project root, excluding installed/third-party code
        that merely lives beneath it (a venv inside the repo) and nitro's own
        state directory. Returns the cached RELATIVE path for a traced file so
        the hot callback never re-derives it, False for everything else.
        """
        if not fname.startswith(self._root):
            return False
        if fname.startswith("<"):  # <string>, <frozen ...>: not project files
            return False
        rel = fname[len(self._root):]
        parts = rel.split(os.sep)
        if ".nitro" in parts or "site-packages" in parts or "__pycache__" in parts:
            return False
        return rel

    def switch_context(self, name):
        self._current = self.contexts.setdefault(name, {})
        # Re-arm every DISABLEd (code, line) pair so this context gets its own
        # first-hit of each line. THE load-bearing call: without it, the first
        # context to execute a line absorbs it for the whole run -- the silent
        # under-attribution failure mode this worker's core guard exists to
        # prevent, now prevented structurally instead.
        sys.monitoring.restart_events()

    def stop(self):
        if self._tool_id is None:
            return
        mon = sys.monitoring
        mon.set_events(self._tool_id, 0)
        mon.register_callback(self._tool_id, mon.events.LINE, None)
        mon.free_tool_id(self._tool_id)
        self._tool_id = None

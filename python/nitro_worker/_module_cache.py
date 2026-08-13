"""Hash-gated module eviction: keep the warm worker actually warm.

`_purge_project_modules` evicts EVERY project module on every command, so each
run re-pays imports for the whole project tree (~1.5-2s per run per worker on
a real repo, measured on click) even when the agent edited one file. This
module replaces that blanket purge with a selective one: evict only modules
whose backing file's CONTENT changed since they were imported, plus everything
that (transitively) imports them, plus test/conftest modules always. A module
whose file is byte-identical keeps its imported object, so a run after a
one-file edit re-imports one dependency chain instead of the world.

What makes the selective purge safe to trust, in order:

- **Content hashes, never mtimes.** A module's file is hashed when it first
  lands in `sys.modules` (see `_import_wrapper`) and re-hashed at purge time;
  eviction is keyed on the bytes differing. The same-second-edit trap that
  motivated this worker's bytecode-cache work cannot bite a byte comparison.
- **Reverse-import closure.** `from x import y` binds `y` directly into the
  importer, so evicting `x` alone would leave the importer holding the old
  object. Import edges are recorded at import time (a `builtins.__import__`
  wrapper notes caller -> imported), and eviction walks the reverse closure,
  so every module that could hold a reference derived from a changed file is
  evicted with it.
- **Provenance or full purge.** The wrapper only sees imports that go through
  `builtins.__import__` -- ordinary `import` statements. A project module that
  appears in `sys.modules` WITHOUT having been observed (e.g. loaded through
  `importlib.import_module`'s internals by a plugin) has unknown importers,
  so its reverse closure cannot be trusted: the purge falls back to evicting
  everything, exactly the pre-existing behaviour. Uncertainty resolves toward
  the slow, proven path, never toward keeping a module it can't account for.
  Test and conftest modules are exempt from this check only because they are
  unconditionally evicted every run regardless (pytest re-imports them through
  its own assertion-rewrite machinery, which bypasses the wrapper by design).

The semantics this deliberately changes: module-level state in UNCHANGED
project files now persists across nitro invocations, the way it already
persists across tests within one pytest run -- one long session instead of
many short ones. A suite whose tests tolerate sharing modules with each other
(they all do; that is how pytest works) tolerates this for the same reason. A
suite that genuinely depends on per-invocation re-import of unchanged modules
can set `NITRO_MODULE_CACHE=off` to restore the blanket purge.
"""

import builtins
import hashlib
import os
import sys

_original_import = None
# importer module name -> set of imported module names (project-agnostic; the
# purge filters to project modules when it walks).
_edges = {}
# module name -> content hash of its file as first observed in sys.modules.
_hashes = {}
# every module name whose arrival in sys.modules the wrapper witnessed.
_observed = set()
# abs file -> (content hash, sorted import-time lines) as measured by a REAL
# run's tracer. A warm module executes no import-time code, so the run that
# keeps it warm must re-report the lines measured when it was actually
# imported -- otherwise the daemon reads "no import coverage" as "never
# measured" and every test covering the file re-runs on every edit forever
# (the exact selectivity collapse the import-region record exists to prevent).
# Keyed by content hash so a memory can never describe different bytes than
# the ones on disk when it is served.
_import_lines = {}


def _hash_file(path):
    try:
        with open(path, "rb") as f:
            return hashlib.blake2b(f.read(), digest_size=16).hexdigest()
    except OSError:
        return None


def _module_file(module):
    file = getattr(module, "__file__", None)
    if file:
        return file
    return None


def _record(name):
    """Note that `name` just appeared in sys.modules via the wrapper, hashing
    its backing file NOW -- while its content is what the loader just read,
    give or take the microseconds of the import itself."""
    module = sys.modules.get(name)
    if module is None:
        return
    _observed.add(name)
    file = _module_file(module)
    if file is not None:
        _hashes[name] = _hash_file(file)


def _import_wrapper(name, globals=None, locals=None, fromlist=(), level=0):
    before_missing = name not in sys.modules
    module = _original_import(name, globals, locals, fromlist, level)
    importer = (globals or {}).get("__name__")
    if importer:
        # The statement `import a.b.c` runs __import__("a.b.c") and every
        # parent package gets (or already has) an entry; the importer depends
        # on the whole chain it can reach through the returned object.
        edges = _edges.setdefault(importer, set())
        parts = name.split(".")
        for i in range(len(parts)):
            edges.add(".".join(parts[: i + 1]))
        if fromlist:
            for item in fromlist:
                edges.add(f"{name}.{item}")
    if before_missing and name in sys.modules:
        _record(name)
        # Submodules pulled in via `from pkg import mod` land in sys.modules
        # without their own top-level __import__ call for `pkg.mod`.
        if fromlist:
            for item in fromlist:
                sub = f"{name}.{item}"
                if sub not in _observed and sub in sys.modules:
                    _record(sub)
    return module


def install():
    global _original_import
    if _original_import is None:
        _original_import = builtins.__import__
        builtins.__import__ = _import_wrapper


def remember_import_lines(abs_file, lines):
    """Store a run's freshly MEASURED import-time lines for `abs_file`, keyed
    to the content hash the module was imported under -- so a later run that
    keeps the module warm can re-report exactly these lines, and only while
    the file's bytes still match."""
    module_hash = None
    for name, module in sys.modules.items():
        if getattr(module, "__file__", None) == abs_file:
            module_hash = _hashes.get(name)
            break
    if module_hash is None:
        # Module already evicted or never observed: hash the file directly.
        # (The window where the file changed between import and now resolves
        # to a hash the CURRENT bytes carry, so a stale memory can only be
        # served for content it doesn't describe if the edit also produced
        # identical bytes -- i.e. never.)
        module_hash = _hash_file(abs_file)
    if module_hash is not None:
        _import_lines[abs_file] = (module_hash, sorted(lines))


def warm_import_lines(project_root):
    """The import-time lines to report for project modules that stayed warm
    this run (imported earlier, unchanged since, not re-executed now):
    {abs file: sorted lines}, only where the remembered hash still matches the
    hash the module was imported under."""
    prefix = project_root + os.sep
    out = {}
    for name, module in list(sys.modules.items()):
        file = _module_file(module)
        if not file or not (file == project_root or file.startswith(prefix)):
            continue
        remembered = _import_lines.get(file)
        if remembered is not None and remembered[0] == _hashes.get(name):
            out[file] = remembered[1]
    return out


def _is_always_purged(file):
    """Test files and conftest.py: evicted every run no matter what. pytest
    re-imports them through its assertion-rewrite path (which this module's
    wrapper never sees), and they are exactly the modules whose module-level
    state a run is entitled to see fresh."""
    base = os.path.basename(file)
    return base == "conftest.py" or base.startswith("test_") or base.endswith("_test.py")


def purge_stale(project_root, full_purge):
    """Selectively evict stale project modules, or call `full_purge()` when
    anything undermines confidence in the selective answer.

    `full_purge` is the pre-existing evict-everything function, taken as an
    argument so this module never re-implements (and cannot drift from) the
    proven definition of "everything under the project directory".
    """
    if os.environ.get("NITRO_MODULE_CACHE", "").strip() == "off":
        full_purge()
        return
    cwd = project_root
    prefix = cwd + os.sep

    project = {}  # name -> file
    for name, module in list(sys.modules.items()):
        file = _module_file(module)
        if file and (file == cwd or file.startswith(prefix)):
            project[name] = file
            continue
        # No __file__ but a __path__ under the project root: a NAMESPACE
        # package. It holds no code of its own (a regular package's code is
        # its __init__.py, which gives it a __file__ and lands it in the
        # branch above), so there is nothing to hash and nothing to go stale;
        # its submodules are all tracked individually. Skipped on purpose.

    stale = set()
    for name, file in project.items():
        if _is_always_purged(file):
            stale.add(name)
            continue
        if name not in _observed or name not in _hashes:
            # Unknown provenance: imported through a path the wrapper never
            # saw, so its importers are unknown and the closure below could
            # not be trusted to include them.
            full_purge()
            return
        if _hashes.get(name) != _hash_file(file):
            stale.add(name)
            continue
        remembered = _import_lines.get(file)
        if remembered is None or remembered[0] != _hashes.get(name):
            # Unchanged, but no run has measured this exact content's
            # import-time lines yet (its only import so far happened under a
            # collect command, which traces nothing). Keeping it warm would
            # make the next run report no import coverage for it -- read by
            # the daemon as "never measured", collapsing every future edit to
            # whole-file selection. Evict so the next run re-imports it under
            # the tracer, measures once, and remembers.
            stale.add(name)

    # Reverse closure: evict everything that transitively imports a stale
    # module, project or not -- a non-project importer of project code (rare,
    # e.g. a plugin) still holds stale references.
    reverse = {}
    for importer, imported in _edges.items():
        for target in imported:
            reverse.setdefault(target, set()).add(importer)
    frontier = list(stale)
    while frontier:
        target = frontier.pop()
        for importer in reverse.get(target, ()):
            if importer in sys.modules and importer not in stale:
                stale.add(importer)
                frontier.append(importer)

    for name in stale:
        sys.modules.pop(name, None)
        _observed.discard(name)
        _hashes.pop(name, None)
        _edges.pop(name, None)

    import importlib

    importlib.invalidate_caches()

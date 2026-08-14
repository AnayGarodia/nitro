#!/usr/bin/env python3
"""Fleet benchmark: best/average/worst-case numbers across up to ~80 OSS repos.

Per repo: clone, build an isolated venv (test extras best-effort), verify the
ground-truth suite collects cleanly (else SKIP -- env noise must not pollute
the numbers), then walk the last 8 real commits in LIVE warm-daemon mode
timing three arms per commit: plain pytest, nitro run, pytest --testmon.
Emits one JSON line per repo to fleet-results.jsonl; aggregate with
nitro-fleetagg.py. Speculation off so nitro's number is honest inline latency.
"""
import json
import os
import re
import subprocess
import sys
import time
from pathlib import Path

NITRO = "/Users/aakritigarodia/Desktop/Projects/opensource-endeavours/nitro"
CORPUS = Path("/tmp/nitro-fleet")
RESULTS = CORPUS / "fleet-results.jsonl"
COMMITS = 8

REPOS = [
    # pallets + friends
    "https://github.com/pallets/click.git",
    "https://github.com/pallets/jinja.git",
    "https://github.com/pallets/itsdangerous.git",
    "https://github.com/pallets/markupsafe.git",
    "https://github.com/pallets/werkzeug.git",
    "https://github.com/pallets/flask.git",
    "https://github.com/pallets-eco/blinker.git",
    # pytest ecosystem
    "https://github.com/pytest-dev/iniconfig.git",
    "https://github.com/pytest-dev/pluggy.git",
    "https://github.com/pytest-dev/pytest-mock.git",
    "https://github.com/pytest-dev/apipkg.git",
    # python-attrs / jsonschema world
    "https://github.com/python-attrs/attrs.git",
    "https://github.com/python-attrs/cattrs.git",
    "https://github.com/python-jsonschema/jsonschema.git",
    "https://github.com/python-jsonschema/referencing.git",
    # serialization / data
    "https://github.com/marshmallow-code/marshmallow.git",
    "https://github.com/marshmallow-code/webargs.git",
    "https://github.com/ijl/orjson.git",
    "https://github.com/jmespath/jmespath.py.git",
    "https://github.com/burnash/gspread.git",
    # utility libraries
    "https://github.com/jd/tenacity.git",
    "https://github.com/mahmoud/boltons.git",
    "https://github.com/pytoolz/toolz.git",
    "https://github.com/more-itertools/more-itertools.git",
    "https://github.com/grantjenks/python-sortedcontainers.git",
    "https://github.com/GrahamDumpleton/wrapt.git",
    "https://github.com/micheles/decorator.git",
    "https://github.com/tkem/cachetools.git",
    "https://github.com/platformdirs/platformdirs.git",
    "https://github.com/tox-dev/filelock.git",
    "https://github.com/astanin/python-tabulate.git",
    "https://github.com/jmoiron/humanize.git",
    "https://github.com/dateutil/dateutil.git",
    "https://github.com/arrow-py/arrow.git",
    "https://github.com/dabeaz/sly.git",
    "https://github.com/dbader/schedule.git",
    "https://github.com/agronholm/exceptiongroup.git",
    "https://github.com/agronholm/typeguard.git",
    "https://github.com/Delgan/loguru.git",
    "https://github.com/borntyping/python-colorlog.git",
    # parsing / text
    "https://github.com/pyparsing/pyparsing.git",
    "https://github.com/executablebooks/markdown-it-py.git",
    "https://github.com/executablebooks/mdurl.git",
    "https://github.com/hukkin/tomli.git",
    "https://github.com/python-poetry/tomlkit.git",
    "https://github.com/pypa/packaging.git",
    "https://github.com/john-kurkowski/tldextract.git",
    "https://github.com/kjd/idna.git",
    "https://github.com/ousret/charset_normalizer.git",
    "https://github.com/Knio/dominate.git",
    "https://github.com/matthewwithanm/python-markdownify.git",
    "https://github.com/un33k/python-slugify.git",
    "https://github.com/jaraco/inflect.git",
    "https://github.com/chardet/chardet.git",
    # web-ish, pure python
    "https://github.com/psf/requests.git",
    "https://github.com/kennethreitz/responder.git",
    "https://github.com/encode/httpx.git",
    "https://github.com/encode/starlette.git",
    "https://github.com/benoitc/gunicorn.git",
    "https://github.com/unshackled-dev/wtforms.git",
    "https://github.com/maxcountryman/flask-login.git",
    # misc actively-developed
    "https://github.com/sdispater/pendulum.git",
    "https://github.com/keleshev/schema.git",
    "https://github.com/mahmoud/glom.git",
    "https://github.com/rsalmei/alive-progress.git",
    "https://github.com/jaraco/keyring.git",
    "https://github.com/pydantic/pydantic-extra-types.git",
    "https://github.com/lidatong/dataclasses-json.git",
    "https://github.com/samuelcolvin/dirty-equals.git",
    "https://github.com/omry/omegaconf.git",
    "https://github.com/theskumar/python-dotenv.git",
    "https://github.com/pexpect/pexpect.git",
    "https://github.com/giampaolo/pyftpdlib.git",
    "https://github.com/nose-devs/nose2.git",
    "https://github.com/HypothesisWorks/hypothesis.git",
    "https://github.com/PyCQA/pyflakes.git",
    "https://github.com/PyCQA/mccabe.git",
    "https://github.com/myint/autoflake.git",
    "https://github.com/asottile/pyupgrade.git",
    "https://github.com/asottile/add-trailing-comma.git",
    "https://github.com/asottile/reorder-python-imports.git",
]

EXTRA_DEPS = ["trio", "freezegun", "tornado", "typeguard", "pytest-asyncio", "pytest-mock"]
_SUMMARY_RE = re.compile(r"(\d+) (passed|failed|error)")


def sh(cmd, cwd=None, env=None, timeout=600):
    return subprocess.run(cmd, cwd=cwd, env=env, capture_output=True, text=True, timeout=timeout, check=False)


def kill_workers():
    out = sh(["ps", "aux"]).stdout
    for line in out.splitlines():
        if re.search(r"nitrod$|nitro_worker", line):
            try:
                os.kill(int(line.split()[1]), 9)
            except (ProcessLookupError, PermissionError, ValueError):
                pass


def setup(url):
    name = url.rstrip("/").split("/")[-1].removesuffix(".git")
    repo = CORPUS / name
    if not repo.exists():
        r = sh(["git", "clone", "--quiet", "--filter=blob:none", url, str(repo)], timeout=300)
        if r.returncode != 0:
            return name, None, None, "clone failed"
    venv = CORPUS / ".venvs" / name
    vbin = venv / "bin"
    if not venv.exists():
        sh([sys.executable, "-m", "venv", str(venv)])
        sh([str(vbin / "pip"), "install", "-q", "pytest", "pytest-testmon"], timeout=300)
        installed = False
        for spec in (".[tests]", ".[test]", ".[dev]", ".[testing]"):
            if sh([str(vbin / "pip"), "install", "-q", "-e", spec], cwd=repo, timeout=600).returncode == 0:
                installed = True
                break
        if not installed:
            sh([str(vbin / "pip"), "install", "-q", "-e", "."], cwd=repo, timeout=600)
        for req in ("requirements.txt", "requirements-dev.txt", "requirements/dev.txt",
                    "requirements/tests.txt", "requirements/requirements-tests.txt", "test-requirements.txt"):
            if (repo / req).exists():
                sh([str(vbin / "pip"), "install", "-q", "-r", str(repo / req)], timeout=600)
        sh([str(vbin / "pip"), "install", "-q"] + EXTRA_DEPS, timeout=300)
        sh([str(vbin / "pip"), "install", "-q", "-e", f"{NITRO}/python"], timeout=120)
    env = os.environ.copy()
    env["PATH"] = f"{NITRO}/target/release:{vbin}:{env['PATH']}"
    env["COVERAGE_CORE"] = "ctrace"
    env["NITRO_WATCH"] = "off"
    return name, repo, env, None


def pytest_ok(repo, env):
    """Ground truth must collect cleanly or the repo is env-noise: skip."""
    r = sh(["python3", "-m", "pytest", "--collect-only", "-q"], cwd=repo, env=env, timeout=300)
    tail = (r.stdout or "").strip().splitlines()[-1:] or [""]
    collected = re.search(r"(\d+) tests? collected", tail[0] or "")
    return r.returncode in (0,) and collected and int(collected.group(1)) > 0, tail[0]


def walk(name, repo, env):
    commits = sh(["git", "log", "--format=%H", "-n", str(COMMITS)], cwd=repo).stdout.split()
    commits.reverse()
    if len(commits) < 3:
        return None
    sh(["git", "checkout", "--quiet", commits[0]], cwd=repo)
    for d in (".nitro", ".testmondata"):
        sh(["rm", "-rf", d], cwd=repo)
    # prime all three arms at the oldest commit (untimed)
    sh(["python3", "-m", "pytest", "-q", "--tb=no"], cwd=repo, env=env, timeout=900)
    sh(["nitro", "run"], cwd=repo, env=env, timeout=900)
    sh(["python3", "-m", "pytest", "-q", "--tb=no", "--testmon"], cwd=repo, env=env, timeout=900)
    totals = {"pytest": 0.0, "nitro": 0.0, "testmon": 0.0}
    per_commit = []
    for head in commits[1:]:
        sh(["git", "checkout", "--quiet", head], cwd=repo)
        row = {"commit": head[:10]}
        for arm, cmd in (
            ("pytest", ["python3", "-m", "pytest", "-q", "--tb=no"]),
            ("nitro", ["nitro", "run"]),
            ("testmon", ["python3", "-m", "pytest", "-q", "--tb=no", "--testmon"]),
        ):
            t0 = time.monotonic()
            try:
                r = sh(cmd, cwd=repo, env=env, timeout=900)
            except subprocess.TimeoutExpired:
                row[arm] = 900.0
                row[arm + "_rc"] = "timeout"
                totals[arm] += 900.0
                continue
            dt = time.monotonic() - t0
            row[arm] = round(dt, 3)
            # Validity, not just speed: a runner that CRASHES records a fast
            # time (blind-session finding: testmon INTERNALERRORs on py3.14
            # while printing "N passed"; only the exit code tells the truth).
            # rc 0/1 = ran to a verdict; anything else = invalid timing.
            row[arm + "_rc"] = r.returncode
            totals[arm] += dt
        per_commit.append(row)
    return {"repo": name, "commits": len(per_commit), "totals": {k: round(v, 2) for k, v in totals.items()},
            "per_commit": per_commit}


def main():
    # Exactly one instance, ever: two concurrent fleets race on the same corpus
    # checkouts AND kill each other's warm daemons via kill_workers(), which
    # silently destroys every nitro timing. Learned the hard way on 2026-08-13.
    import fcntl
    lock = open("/tmp/nitro-fleetbench.lock", "w")
    try:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except OSError:
        print("another fleetbench instance is already running; refusing to start", flush=True)
        return
    CORPUS.mkdir(parents=True, exist_ok=True)
    done = set()
    if RESULTS.exists():
        for line in RESULTS.read_text().splitlines():
            try:
                done.add(json.loads(line)["repo"])
            except Exception:
                pass
    for url in REPOS:
        name = url.rstrip("/").split("/")[-1].removesuffix(".git")
        if name in done:
            print(f"[skip-done] {name}", flush=True)
            continue
        kill_workers()
        try:
            name, repo, env, err = setup(url)
            if err:
                print(f"[skip] {name}: {err}", flush=True)
                continue
            ok, detail = pytest_ok(repo, env)
            if not ok:
                print(f"[skip] {name}: ground truth won't collect ({detail})", flush=True)
                with open(RESULTS, "a") as f:
                    f.write(json.dumps({"repo": name, "skipped": detail}) + "\n")
                continue
            result = walk(name, repo, env)
            if result is None:
                print(f"[skip] {name}: too little history", flush=True)
                continue
            with open(RESULTS, "a") as f:
                f.write(json.dumps(result) + "\n")
            t = result["totals"]
            print(f"[done] {name}: pytest={t['pytest']}s nitro={t['nitro']}s testmon={t['testmon']}s", flush=True)
        except Exception as e:  # noqa: BLE001 -- one bad repo must not sink the fleet
            print(f"[error] {name}: {e}", flush=True)
    kill_workers()
    print("FLEET COMPLETE", flush=True)


if __name__ == "__main__":
    main()

import json, os, subprocess, sys
from pathlib import Path
CORPUS = Path("/tmp/nitro-fleet")
repos = ['click','jinja','itsdangerous','markupsafe','flask','blinker','iniconfig','pluggy','pytest-mock','apipkg','orjson','jmespath.py','gspread','tenacity','boltons','toolz']
out = {}
for name in repos:
    repo = CORPUS / name; vbin = CORPUS / ".venvs" / name / "bin"
    env = dict(os.environ, PATH=f"{vbin}:{os.environ['PATH']}", COVERAGE_CORE="ctrace")
    res = {}
    for arm, cmd in (("pytest", ["python3","-m","pytest","-q","--tb=no"]),
                     ("testmon", ["python3","-m","pytest","-q","--tb=no","--testmon"])):
        try:
            r = subprocess.run(cmd, cwd=repo, env=env, capture_output=True, text=True, timeout=900)
            res[arm] = r.returncode
        except subprocess.TimeoutExpired:
            res[arm] = "timeout"
    out[name] = res
    print(name, res, flush=True)
json.dump(out, open("/tmp/nitro-posthoc-probes.json","w"), indent=1)

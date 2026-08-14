"""Console-script shims that fetch the nitro release binaries on first use.

Download-on-first-run rather than postinstall: pip has no reliable install
hook for wheels, and baking binaries into per-platform wheels triples the
publish surface for two small executables. The binaries are cached under
the platform cache dir keyed by version, so the download happens once per
version per machine, then every call is a plain os.exec.
"""

import os
import platform
import sys
import tarfile
import tempfile
import urllib.request
from importlib.metadata import version as pkg_version
from pathlib import Path

REPO = os.environ.get("NITRO_REPO", "AnayGarodia/nitro")

_TARGETS = {
    ("Darwin", "arm64"): "aarch64-apple-darwin",
    ("Darwin", "x86_64"): "x86_64-apple-darwin",
    ("Linux", "x86_64"): "x86_64-unknown-linux-gnu",
}


def _cache_dir(tag: str) -> Path:
    if sys.platform == "darwin":
        base = Path.home() / "Library" / "Caches"
    else:
        base = Path(os.environ.get("XDG_CACHE_HOME", Path.home() / ".cache"))
    return base / "nitro-test-runner" / tag


def _ensure_binaries() -> Path:
    key = (platform.system(), platform.machine())
    target = _TARGETS.get(key)
    if target is None:
        sys.exit(
            f"nitro: no prebuilt binary for {key[0]}-{key[1]}. Build from source: "
            f"cargo install --git https://github.com/{REPO} nitro-cli nitrod"
        )
    tag = f"v{pkg_version('nitro-test-runner')}"
    cache = _cache_dir(tag)
    if (cache / "nitro").exists() and (cache / "nitrod").exists():
        return cache

    url = f"https://github.com/{REPO}/releases/download/{tag}/nitro-{tag}-{target}.tar.gz"
    print(f"nitro: downloading {url}", file=sys.stderr)
    cache.mkdir(parents=True, exist_ok=True)
    with tempfile.NamedTemporaryFile(suffix=".tar.gz", delete=False) as tmp:
        with urllib.request.urlopen(url) as response:  # noqa: S310 - fixed https host
            tmp.write(response.read())
        tarball = tmp.name
    try:
        with tarfile.open(tarball) as tf:
            # Only the two expected members, flat -- never whatever else a
            # (hypothetically tampered) tarball might try to place.
            for name in ("nitro", "nitrod"):
                member = tf.getmember(name)
                member.name = name
                tf.extract(member, cache)
                (cache / name).chmod(0o755)
    finally:
        os.unlink(tarball)
    return cache


def _exec(name: str) -> None:
    cache = _ensure_binaries()
    binary = cache / name
    # The daemon must resolve to the same version this shim manages, not
    # whatever PATH holds; nitro's own resolution honors NITRO_NITROD first.
    os.environ.setdefault("NITRO_NITROD", str(cache / "nitrod"))
    os.execv(str(binary), [str(binary), *sys.argv[1:]])


def run_nitro() -> None:
    _exec("nitro")


def run_nitrod() -> None:
    _exec("nitrod")

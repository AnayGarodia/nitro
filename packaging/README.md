# Distribution channels

Everything here is prepared and self-consistent; what blocks each channel is
listed under "Needs Anay". The one shared contract: **the wrapper package
version IS the GitHub release tag** (minus the leading `v`), so a lockfile
always resolves to the exact binaries it recorded.

## Channels

| Channel | Command users run | Source |
|---|---|---|
| curl installer | `curl -fsSL .../scripts/install.sh \| sh` | `scripts/install.sh` |
| GitHub Action | `uses: AnayGarodia/nitro@v1` | `action.yml` (repo root) |
| npm / npx | `npx nitro-test-runner init` | `packaging/npm/` |
| pip / uvx | `uvx nitro-test-runner init` | `packaging/pypi/` |
| Homebrew | `brew install AnayGarodia/nitro/nitro` | `packaging/homebrew/nitro.rb` |

## Release checklist (per tag)

1. `git tag v0.X.Y && git push --tags` -- the release workflow builds the
   three tarballs and publishes the GitHub release.
2. npm: set `version` in `packaging/npm/package.json` to `0.X.Y`, then
   `npm publish` from `packaging/npm/`.
3. PyPI: set `version` in `packaging/pypi/pyproject.toml` to `0.X.Y`, then
   `python -m build && twine upload dist/*` from `packaging/pypi/`.
4. Homebrew: stamp `packaging/homebrew/nitro.rb` with the version and the
   three tarball sha256s (`shasum -a 256 nitro-v0.X.Y-*.tar.gz`), push to the
   tap repo.
5. Action: move the `v1` tag to the release commit
   (`git tag -f v1 && git push -f origin v1`).

## Needs Anay (one-time)

- Publish the repo to GitHub (nothing here works without release URLs).
- `npm login` as an account that can own `nitro-test-runner` (name free as
  of 2026-08-14; `nitro` on npm is taken by an unrelated package).
- PyPI account + `twine` credentials for `nitro-test-runner` (`nitro` on
  PyPI is taken by an unrelated package).
- Create the tap repo `AnayGarodia/homebrew-nitro` and push the formula.
- After first release: verify `scripts/install.sh` end-to-end on a clean
  machine, then put the curl one-liner in the README install section.

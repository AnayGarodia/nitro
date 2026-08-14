// npm postinstall: download the release tarball matching this package's
// version and platform into bin/. The package version IS the release tag
// (minus the leading v), so `npm i nitro-test-runner@0.1.0` always gets the
// binaries of release v0.1.0 -- never a floating "latest" that could drift
// between a lockfile install and the release it recorded.
"use strict";
const { execFileSync } = require("node:child_process");
const fs = require("node:fs");
const path = require("node:path");

const TARGETS = {
  "darwin-arm64": "aarch64-apple-darwin",
  "darwin-x64": "x86_64-apple-darwin",
  "linux-x64": "x86_64-unknown-linux-gnu",
};

const key = `${process.platform}-${process.arch}`;
const target = TARGETS[key];
if (!target) {
  console.error(`nitro: no prebuilt binary for ${key}.`);
  console.error("Build from source: cargo install --git https://github.com/AnayGarodia/nitro nitro-cli nitrod");
  process.exit(1);
}

const version = `v${require("./package.json").version}`;
const repo = process.env.NITRO_REPO || "AnayGarodia/nitro";
const url = `https://github.com/${repo}/releases/download/${version}/nitro-${version}-${target}.tar.gz`;

// binaries/ (not bin/): bin/ holds the checked-in node shims npm links at
// install time; the real executables land next door where the shims exec them.
const binDir = path.join(__dirname, "binaries");
fs.mkdirSync(binDir, { recursive: true });
const tarball = path.join(binDir, "nitro.tar.gz");

// curl + tar over a JS download stack: both are present on every platform
// this package supports, and they keep this file dependency-free.
console.log(`nitro: downloading ${url}`);
execFileSync("curl", ["-fsSL", "-o", tarball, url], { stdio: "inherit" });
execFileSync("tar", ["-C", binDir, "-xzf", tarball], { stdio: "inherit" });
fs.rmSync(tarball);

for (const name of ["nitro", "nitrod"]) {
  const file = path.join(binDir, name);
  if (!fs.existsSync(file)) {
    console.error(`nitro: tarball was missing the ${name} binary`);
    process.exit(1);
  }
  fs.chmodSync(file, 0o755);
}
console.log("nitro: installed. Run `npx nitro init` in a project to set it up.");

// Exec the platform binary postinstall downloaded into binaries/. A shim
// process would double every invocation's startup cost and garble signal
// handling; execFileSync with inherited stdio plus exit-code passthrough is
// the closest node gets to exec(2).
"use strict";
module.exports = function run(name) {
  const path = require("node:path");
  const fs = require("node:fs");
  const real = path.join(__dirname, "binaries", name);
  if (!fs.existsSync(real)) {
    console.error(`nitro: ${name} binary missing -- postinstall did not run or failed.`);
    console.error("Reinstall with: npm rebuild nitro-test-runner");
    process.exit(1);
  }
  const { status, error } = require("node:child_process").spawnSync(
    real,
    process.argv.slice(2),
    { stdio: "inherit" }
  );
  if (error) throw error;
  process.exit(status === null ? 1 : status);
};

// nitro's vitest worker: the JS/TS counterpart of python/nitro_worker, speaking
// the exact same JSON-line protocol over stdin/stdout to the same Rust daemon.
//
// ## What is the same
//
// One warm process per project, commands in ({"cmd":"run_tests",...}), one
// response line out per command (results, coverage, import_coverage, error,
// missing_test_ids, collected_test_ids). The daemon's selection, caching,
// quarantine, and attribution code neither knows nor cares which runtime
// produced the response.
//
// ## What is deliberately different: file-level test ids, graph-derived coverage
//
// A "test id" here is a TEST FILE's project-relative path, not an individual
// case. Vitest schedules per file, and file ids keep every daemon mechanism
// (failing set, pass cache, prune, quarantine retry) working unchanged.
// Per-case ids were considered and deferred on measurement (2026-08-13):
// vitest's per-FILE costs dominate the per-CASE ones 10-15x on the real
// corpus (zod's largest file: 155ms in test bodies inside a 7.8s file run,
// typecheck+transform+import being per-file; zustand's basic.test.tsx: 69ms
// in 22 test bodies inside a 1.05s run, jsdom environment alone 636ms), so
// case-level selection can never skip the part that costs anything, and the
// failing CASE is already named to the agent via `test.fullName` in the
// failure payload below. "Coverage" is the file's transitive import
// closure read off vitest's own module graph after the run -- vite already
// resolved TS paths, aliases, and asset imports, so re-deriving imports by
// lexing would only be worse. Line numbers carry no information at this
// granularity, so every dependency reports line 1: the daemon's region
// analysis is Python-only, absent block data means whole-file granularity,
// and whole-file is exactly the contract file-level ids want.
//
// ## The safety invariant, carried over
//
// Everything uncertain degrades toward running more. A dependency the module
// graph didn't capture leaves the test's coverage smaller, which can only
// make the daemon select it MORE eagerly (its file edge is missing entirely
// only if the module never loaded -- in which case editing that file can't
// have broken this test's last observed behavior either, and the daemon's
// unknown-file fallback still runs everything). `import_coverage` is sent
// empty: the daemon reads absence as "never measured", which disables the
// only mechanism that can SKIP a covering test on a changed file. Missing
// test ids are reported only on positive evidence (the file is gone from
// disk), never on a failed run.
//
// vitest is imported from the TARGET project's own node_modules: this file is
// materialized under <project>/.nitro/, and Node's resolution walks up from
// here to the project root. Nitro ships no JS dependencies of its own.

import fs from "node:fs";
import path from "node:path";
import readline from "node:readline";

// The protocol owns stdout. vitest and the project's own tests print freely,
// so the REAL stdout is captured once, here, before anything else loads, and
// everything later written to process.stdout is diverted to stderr.
const protocolWrite = process.stdout.write.bind(process.stdout);
process.stdout.write = (chunk, encoding, callback) =>
  process.stderr.write(chunk, encoding, callback);

const ROOT = process.cwd();

let vitestPromise = null;
function getVitest() {
  if (!vitestPromise) {
    vitestPromise = (async () => {
      const { createVitest } = await import("vitest/node");
      return createVitest(
        "test",
        // watch off: nitro's daemon is the thing that stays warm, and its own
        // file watcher drives speculation; a second watcher inside the worker
        // would race it. The reporter is a no-op INSTANCE, not an empty list:
        // an empty list makes vitest fall back to a terminal reporter whose
        // summary pass crashes when driven headless (observed against vitest
        // 4.1: MinimalReporter.printLeaksSummary reading an undefined task).
        // Every Reporter method is optional, so {} is the silent reporter.
        { watch: false, reporters: [{}] },
        {},
        {},
      );
    })();
  }
  return vitestPromise;
}

function relative(file) {
  return path.relative(ROOT, file);
}

/// Every test file vitest would currently collect, as project-relative paths.
async function discoverSpecs(vitest) {
  const specs = await vitest.globTestSpecifications();
  return specs.map((spec) => relative(spec.moduleId));
}

/// The transitive import closure of one test file, from the vite module graph
/// of the project that ran it: project-relative source paths, node_modules and
/// anything outside the root excluded (framework internals are not the test's
/// dependencies any more than site-packages are on the Python side).
function moduleGraphClosure(testModule, absolutePath) {
  const covered = new Set();
  const server =
    testModule.project?.vite ?? testModule.project?.server ?? null;
  const graph = server?.moduleGraph;
  if (!graph) {
    return covered;
  }
  const queue = [...graph.getModulesByFile(absolutePath) ?? []];
  const seen = new Set(queue);
  while (queue.length > 0) {
    const node = queue.pop();
    if (node.file && !node.file.includes("node_modules")) {
      const rel = relative(node.file);
      if (!rel.startsWith("..")) {
        covered.add(rel);
      }
    }
    for (const imported of node.importedModules ?? []) {
      if (!seen.has(imported)) {
        seen.add(imported);
        queue.push(imported);
      }
    }
  }
  return covered;
}

/// One test file's verdict, flattened the way the daemon expects: passed only
/// if the module and every case in it passed; failure detail concatenates the
/// per-case errors so the agent sees real messages, not "1 failed".
function moduleResult(testModule) {
  const id = relative(testModule.moduleId);
  const state = testModule.state();
  const failures = [];
  for (const error of testModule.errors() ?? []) {
    failures.push(error.stack || error.message || String(error));
  }
  let sawExecutedCase = false;
  for (const test of testModule.children.allTests()) {
    const result = test.result();
    if (result.state === "failed") {
      for (const error of result.errors ?? []) {
        failures.push(
          `${test.fullName}\n${error.stack || error.message || String(error)}`,
        );
      }
    }
    if (result.state === "passed" || result.state === "failed") {
      sawExecutedCase = true;
    }
  }
  const passed = state === "passed";
  let duration = 0;
  try {
    duration = Math.round(testModule.diagnostic().duration ?? 0);
  } catch {
    // diagnostic() throws for modules that never ran; 0 is honest enough.
  }
  return {
    id,
    passed,
    duration_ms: duration,
    failure_detail: failures.length > 0 ? failures.join("\n\n") : null,
    // A module that only skipped is collected-but-not-executed, which the
    // daemon must not cache as a confirmed pass -- same rule as pytest skips.
    executed: sawExecutedCase || state === "failed",
  };
}

/// THE STALE-MODULE GUARD, and the one piece of this worker that is
/// correctness-critical rather than plumbing. A warm vitest instance caches
/// every transformed module on its vite server(s); nothing tells it files
/// changed between nitro invocations (watch mode's file watcher would, but
/// watch is off -- the daemon owns watching). Without this, a run after an
/// edit re-serves the PRE-EDIT transform and reports a pass for code that no
/// longer exists -- reproduced: break a function, rerun, "passed". That is a
/// false negative, the exact bug class nitro exists to prevent. Invalidating
/// everything (not just files nitro thinks changed) is deliberate: the worker
/// does not know the diff, re-transforming is esbuild-fast, and a too-wide
/// invalidation costs milliseconds while a too-narrow one costs correctness.
function invalidateTransformCaches(vitest) {
  const servers = new Set();
  if (vitest.vite) {
    servers.add(vitest.vite);
  }
  for (const project of vitest.projects ?? []) {
    const server = project.vite ?? project.server;
    if (server) {
      servers.add(server);
    }
  }
  for (const server of servers) {
    server.moduleGraph?.invalidateAll();
    // vite environments (vitest 4 runs transforms per-environment) keep their
    // own graphs; invalidate every one that exposes the API.
    for (const environment of Object.values(server.environments ?? {})) {
      environment.moduleGraph?.invalidateAll?.();
    }
  }
}

async function runTests(testIds, collectOnly) {
  const vitest = await getVitest();
  invalidateTransformCaches(vitest);
  const response = {
    results: [],
    coverage: {},
    import_coverage: {},
    error: null,
    missing_test_ids: [],
    collected_test_ids: null,
  };

  if (collectOnly) {
    response.collected_test_ids = await discoverSpecs(vitest);
    return response;
  }

  let targets;
  if (testIds === null || testIds === undefined) {
    targets = (await vitest.globTestSpecifications()).map(
      (spec) => spec.moduleId,
    );
  } else {
    targets = [];
    for (const id of testIds) {
      const absolute = path.resolve(ROOT, id);
      if (fs.existsSync(absolute)) {
        targets.push(absolute);
      } else {
        // Positive evidence only: the file is gone from disk, so the daemon
        // may prune it. A file that exists but no longer matches the test
        // glob still runs (and reports) rather than being guessed dead.
        response.missing_test_ids.push(id);
      }
    }
  }
  if (targets.length === 0) {
    return response;
  }

  const runResult = await vitest.runTestFiles(targets, testIds == null);
  // On a warm instance, the run result carries every module the instance has
  // EVER run, not only this run's -- observed directly: run two files, then
  // request one, get two results back. Reporting the stale one would hand the
  // daemon an executed-looking verdict (and a cacheable pass) for a test that
  // did not run this time. Only modules actually requested may be reported.
  const requested = new Set(targets);
  const testModules = runResult.testModules.filter((testModule) =>
    requested.has(testModule.moduleId),
  );
  for (const testModule of testModules) {
    response.results.push(moduleResult(testModule));
    const covered = moduleGraphClosure(testModule, testModule.moduleId);
    covered.add(relative(testModule.moduleId));
    const files = {};
    for (const file of covered) {
      files[file] = [1];
    }
    response.coverage[relative(testModule.moduleId)] = files;
  }
  const unhandled = runResult.unhandledErrors ?? [];
  if (unhandled.length > 0) {
    response.error = `unhandled errors during the run: ${unhandled
      .map((error) => error.stack || error.message || String(error))
      .join("\n\n")}`;
  }
  return response;
}

const rl = readline.createInterface({ input: process.stdin, terminal: false });
let queue = Promise.resolve();
rl.on("line", (line) => {
  if (!line.trim()) {
    return;
  }
  // Commands are serialized: the daemon sends one and waits for one line back,
  // and vitest instances do not support overlapping runs anyway.
  queue = queue.then(async () => {
    let response;
    try {
      const command = JSON.parse(line);
      if (command.cmd !== "run_tests") {
        response = {
          results: [],
          coverage: {},
          import_coverage: {},
          error: `unknown command: ${command.cmd}`,
          missing_test_ids: [],
          collected_test_ids: null,
        };
      } else if ((command.extra_args ?? []).length > 0) {
        // Extra runner args are pytest-shaped today (`-k EXPR`, `-x`); vitest has no
        // equivalent flag semantics, so refuse loudly rather than silently
        // running MORE than the caller filtered for. File targets work fine --
        // they arrive as test_ids, not extra_args.
        response = {
          results: [],
          coverage: {},
          import_coverage: {},
          error:
            "the vitest worker does not support extra runner arguments yet " +
            `(got: ${command.extra_args.join(" ")}); name test files instead`,
          missing_test_ids: [],
          collected_test_ids: null,
        };
      } else {
        response = await runTests(
          command.test_ids ?? null,
          command.collect_only ?? false,
        );
      }
    } catch (error) {
      response = {
        results: [],
        coverage: {},
        import_coverage: {},
        error: `worker error: ${error.stack || error.message || String(error)}`,
        missing_test_ids: [],
        collected_test_ids: null,
      };
    }
    protocolWrite(`${JSON.stringify(response)}\n`);
  });
});
rl.on("close", async () => {
  // stdin EOF is the daemon's shutdown signal, same as the Python worker.
  await queue;
  if (vitestPromise) {
    try {
      await (await vitestPromise).close();
    } catch {
      // Exiting anyway; a close error must not turn shutdown into a hang.
    }
  }
  process.exit(0);
});

// nitro's jest worker: third runtime, same JSON-line protocol as
// python/nitro_worker and js/nitro_worker.mjs (vitest). One warm node
// process per project; each command runs jest programmatically via the
// TARGET project's own jest installation.
//
// ## What "warm" buys here, and what it can't
//
// jest has no equivalent of vitest's long-lived vite server: every run
// re-resolves and re-executes modules inside fresh sandboxes by design. What
// stays warm in this process is node startup plus jest's own framework
// import (~hundreds of ms per invocation), and jest's on-disk caches
// (transforms keyed on content, haste map revalidated by mtime) stay hot
// across runs. That also means the vitest worker's stale-transform hazard
// does not exist here -- jest reads current file content every run -- so
// there is no invalidateAll() analogue to forget.
//
// ## File-level ids, resolver-graph coverage
//
// Same contract as the vitest worker: a test id is a test FILE's
// project-relative path, and "coverage" is the file's transitive dependency
// closure -- here from jest's own resolver (jest-resolve-dependencies over
// the haste map), the exact machinery jest's --findRelatedTests trusts in
// the reverse direction. node_modules and files outside the project root
// are excluded; every reported dependency carries line [1] (whole-file
// granularity, the daemon's contract for absent block data).
//
// ## The safety invariant, carried over
//
// Everything uncertain degrades toward running more. The dependency context
// (haste map + resolver) is rebuilt per command, never reused across
// invocations -- a warm context's file snapshot goes stale the moment the
// agent edits, and stale dependency data can only under-select. A file the
// resolver missed leaves that test's recorded coverage smaller, which makes
// the daemon select it MORE eagerly. `import_coverage` is sent empty
// (absence = "never measured" = the import-gate stays off). Missing test
// ids are reported only on positive evidence (gone from disk).

import fs from "node:fs";
import path from "node:path";
import readline from "node:readline";
import { createRequire } from "node:module";

// The protocol owns stdout; jest and the project's tests print freely, so
// divert everything else to stderr (same trick as the vitest worker).
const protocolWrite = process.stdout.write.bind(process.stdout);
process.stdout.write = (chunk, encoding, callback) =>
  process.stderr.write(chunk, encoding, callback);

const ROOT = process.cwd();
// Resolve jest and its internals from the TARGET project's node_modules --
// nitro ships no JS dependencies; the project's own jest version is the one
// whose behavior its suite is written against.
const projectRequire = createRequire(path.join(ROOT, "package.json"));

// pnpm's strict node_modules only exposes DIRECT dependencies at the
// project root; jest's own machinery (jest-config, jest-runtime, ...) are
// transitive and live under .pnpm. Resolve them from the jest package's own
// directory, where they are declared dependencies -- falling back to the
// project root for flat (npm/yarn) layouts where the root resolves fine and
// pathological setups where jest itself is not resolvable but its pieces are.
function jestRequire(name) {
  try {
    const jestEntry = projectRequire.resolve("jest");
    return createRequire(jestEntry)(name);
  } catch {
    return projectRequire(name);
  }
}

function relative(file) {
  return path.relative(ROOT, file);
}

function emptyResponse() {
  return {
    results: [],
    coverage: {},
    import_coverage: {},
    error: null,
    missing_test_ids: [],
    collected_test_ids: null,
  };
}

let jestModulesPromise = null;
function getJestModules() {
  if (!jestModulesPromise) {
    jestModulesPromise = (async () => {
      const { runCLI } = jestRequire("jest");
      const { readConfigs } = jestRequire("jest-config");
      const Runtime = jestRequire("jest-runtime").default
        ?? jestRequire("jest-runtime");
      const { DependencyResolver } = jestRequire("jest-resolve-dependencies");
      const { buildSnapshotResolver } = jestRequire("jest-snapshot");
      const { SearchSource } = jestRequire("@jest/core");
      return { runCLI, readConfigs, Runtime, DependencyResolver, buildSnapshotResolver, SearchSource };
    })();
  }
  return jestModulesPromise;
}

/// The argv every jest entry point gets: headless, no watching (the daemon
/// owns watching), no output reporters (the protocol is the report), caches
/// on (they are content/mtime-validated, so they are pure speed).
function baseArgv() {
  return {
    $0: "nitro-jest-worker",
    _: [],
    rootDir: ROOT,
    watch: false,
    watchAll: false,
    watchman: false,
    silent: true,
    reporters: [],
    cache: true,
    ci: false,
    passWithNoTests: true,
  };
}

/// Per-project dependency contexts, rebuilt EVERY command (see module doc:
/// a stale haste map can only under-select). Returns [{config, context,
/// searchSource, depResolver}] -- one per jest project config.
async function buildContexts(globalConfig, configs) {
  const { Runtime, DependencyResolver, buildSnapshotResolver, SearchSource } =
    await getJestModules();
  const contexts = [];
  for (const config of configs) {
    const context = await Runtime.createContext(config, {
      maxWorkers: 1,
      watchman: false,
    });
    const snapshotResolver = await buildSnapshotResolver(config);
    contexts.push({
      config,
      context,
      searchSource: new SearchSource(context),
      depResolver: new DependencyResolver(
        context.resolver,
        context.hasteFS,
        snapshotResolver,
      ),
    });
  }
  return contexts;
}

/// Every test file jest would currently collect, project-relative.
/// `getTestPaths` grew a `projectConfig` parameter in jest 30
/// (30.x: (globalConfig, projectConfig, changedFiles, filter); 27-29:
/// (globalConfig, changedFiles, filter)) -- dispatch on declared arity, the
/// one signal that distinguishes them without version-string parsing.
async function discoverTests(globalConfig, contexts) {
  const found = new Set();
  for (const { config, searchSource } of contexts) {
    const takesProjectConfig = searchSource.getTestPaths.length >= 4;
    const { tests } = takesProjectConfig
      ? await searchSource.getTestPaths(globalConfig, config, undefined, undefined)
      : await searchSource.getTestPaths(globalConfig, undefined, undefined);
    for (const test of tests) {
      found.add(relative(test.path));
    }
  }
  return [...found].sort();
}

/// Transitive dependency closure of one test file via jest's own resolver.
/// Direct resolution only (no shallow/deep flag games): `resolve(file)`
/// answers "what does this file import", recursion answers "transitively".
function dependencyClosure(depResolver, absolutePath) {
  const covered = new Set();
  const queue = [absolutePath];
  const seen = new Set(queue);
  while (queue.length > 0) {
    const current = queue.pop();
    let deps = [];
    try {
      deps = depResolver.resolve(current) ?? [];
    } catch {
      // A file the resolver can't process contributes no edges: the closure
      // gets SMALLER, the daemon selects MORE. The safe direction.
    }
    for (const dep of deps) {
      if (seen.has(dep)) {
        continue;
      }
      seen.add(dep);
      if (dep.includes("node_modules")) {
        continue;
      }
      const rel = relative(dep);
      if (rel.startsWith("..")) {
        continue;
      }
      covered.add(rel);
      queue.push(dep);
    }
  }
  return covered;
}

/// One test file's verdict, flattened for the daemon: passed only if the
/// file's whole run passed; executed only when at least one case really ran
/// its body (or the file crashed outright -- a crash is an executed verdict,
/// a skip is not).
function fileResult(testResult) {
  const id = relative(testResult.testFilePath);
  const failures = [];
  if (testResult.testExecError) {
    failures.push(
      testResult.testExecError.stack
        || testResult.testExecError.message
        || String(testResult.testExecError),
    );
  }
  let executedCases = 0;
  for (const assertion of testResult.testResults ?? []) {
    if (assertion.status === "passed" || assertion.status === "failed") {
      executedCases += 1;
    }
    if (assertion.status === "failed") {
      for (const message of assertion.failureMessages ?? []) {
        failures.push(`${assertion.fullName}\n${message}`);
      }
    }
  }
  const passed =
    !testResult.testExecError && (testResult.numFailingTests ?? 0) === 0;
  const start = testResult.perfStats?.start ?? 0;
  const end = testResult.perfStats?.end ?? start;
  return {
    id,
    passed,
    duration_ms: Math.max(0, Math.round(end - start)),
    failure_detail: failures.length > 0 ? failures.join("\n\n") : null,
    executed: executedCases > 0 || Boolean(testResult.testExecError),
  };
}

async function runTests(testIds, collectOnly) {
  const { runCLI, readConfigs } = await getJestModules();
  const response = emptyResponse();

  const { globalConfig, configs } = await readConfigs(baseArgv(), [ROOT]);
  const contexts = await buildContexts(globalConfig, configs);

  if (collectOnly) {
    response.collected_test_ids = await discoverTests(globalConfig, contexts);
    return response;
  }

  let targets;
  if (testIds === null || testIds === undefined) {
    targets = (await discoverTests(globalConfig, contexts)).map((rel) =>
      path.resolve(ROOT, rel),
    );
  } else {
    targets = [];
    for (const id of testIds) {
      const absolute = path.resolve(ROOT, id);
      if (fs.existsSync(absolute)) {
        targets.push(absolute);
      } else {
        // Positive evidence only, same rule as the other two workers.
        response.missing_test_ids.push(id);
      }
    }
  }
  if (targets.length === 0) {
    return response;
  }

  const argv = {
    ...baseArgv(),
    _: targets,
    // Paths, not patterns: an agent's literal file list must never be
    // regex-interpreted (a dot in a filename is not "any character").
    runTestsByPath: true,
  };
  const { results } = await runCLI(argv, [ROOT]);

  // Belt and braces mirroring the vitest worker's filter: report ONLY files
  // this command asked for, whatever the aggregate happens to carry.
  const requested = new Set(targets);
  for (const testResult of results.testResults ?? []) {
    if (!requested.has(testResult.testFilePath)) {
      continue;
    }
    response.results.push(fileResult(testResult));
    const depResolver = contexts.find(({ context }) =>
      context.hasteFS.exists(testResult.testFilePath),
    )?.depResolver ?? contexts[0]?.depResolver;
    const covered = depResolver
      ? dependencyClosure(depResolver, testResult.testFilePath)
      : new Set();
    covered.add(relative(testResult.testFilePath));
    const files = {};
    for (const file of covered) {
      files[file] = [1];
    }
    response.coverage[relative(testResult.testFilePath)] = files;
  }
  // A requested file jest's aggregate never mentions got no verdict at all
  // (config exclusion, a crash before scheduling). Silence would read as
  // "nothing to report"; an error keeps the daemon's completeness contract.
  const reported = new Set(response.results.map((r) => path.resolve(ROOT, r.id)));
  const unreported = targets.filter((t) => !reported.has(t));
  if (unreported.length > 0) {
    response.error = `jest produced no result for ${unreported.length} requested file(s): ${unreported
      .map(relative)
      .join(", ")}`;
  }
  return response;
}

const rl = readline.createInterface({ input: process.stdin, terminal: false });
let queue = Promise.resolve();
rl.on("line", (line) => {
  if (!line.trim()) {
    return;
  }
  queue = queue.then(async () => {
    let response;
    try {
      const command = JSON.parse(line);
      if (command.cmd !== "run_tests") {
        response = { ...emptyResponse(), error: `unknown command: ${command.cmd}` };
      } else if ((command.extra_args ?? []).length > 0) {
        // Same refusal as the vitest worker: extra args are pytest-shaped,
        // and silently running MORE than the caller filtered for is worse
        // than a loud no.
        response = {
          ...emptyResponse(),
          error:
            "the jest worker does not support extra runner arguments yet " +
            `(got: ${command.extra_args.join(" ")}); name test files instead`,
        };
      } else {
        response = await runTests(
          command.test_ids ?? null,
          command.collect_only ?? false,
        );
      }
    } catch (error) {
      response = {
        ...emptyResponse(),
        error: `worker error: ${error.stack || error.message || String(error)}`,
      };
    }
    protocolWrite(`${JSON.stringify(response)}\n`);
  });
});
rl.on("close", async () => {
  await queue;
  process.exit(0);
});

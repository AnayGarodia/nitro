//! Workspace (monorepo) mode: `nitro run` at a workspace root fans out over
//! member packages instead of pretending the root is one project.
//!
//! The gap this closes: an agent editing `packages/lib` and testing from the
//! root -- or from `packages/app` -- never runs `app`'s tests against the
//! `lib` change, because each package's daemon state scans only its own
//! tree. Cross-package impact is exactly what a monorepo exists to have.
//!
//! Design (docs/monorepo-design.md): detection at the invocation directory
//! only, fan-out over the existing per-package machinery (each member keeps
//! its own graph, pool, and selection), and package-level impact decided by
//! DECLARED workspace dependencies -- the sound stand-in exactly where the
//! tracer is blind, since package B's tests never traced package A's files
//! from a different process. The file-level safety invariant lifts to
//! packages:
//!   - a changed file belonging to no member (root configs, lockfiles)
//!     affects ALL packages;
//!   - a member whose manifest can't be parsed is treated as connected to
//!     everything, both directions;
//!   - dependents of a changed package run their FULL suite (their own
//!     traces can't narrow a change they never saw).

use anyhow::{bail, Context, Result};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

pub struct Member {
    /// Directory relative to the workspace root, e.g. "packages/lib".
    pub rel: String,
    /// The manifest's package name; `None` = unparseable manifest, treated
    /// as depending on and depended on by every other member (safety).
    pub name: Option<String>,
    /// Raw declared dependency names (normalized); intersected with member
    /// names when the package graph is built.
    pub deps: Vec<String>,
}

pub struct Workspace {
    pub root: PathBuf,
    pub members: Vec<Member>,
}

/// PEP 503 normalization, which also happens to be harmless for npm names:
/// lowercase, `_`/`.` fold to `-`.
fn normalize(name: &str) -> String {
    name.trim().to_ascii_lowercase().replace(['_', '.'], "-")
}

/// The workspace manifest is looked for in `root` ITSELF -- an agent inside
/// `packages/app` keeps today's single-package behavior (right for
/// in-package work; the root invocation is the "test my change everywhere"
/// gesture). Returns Ok(None) for a plain single-package project.
pub fn detect(root: &Path) -> Result<Option<Workspace>> {
    let mut patterns: Option<Vec<String>> = None;
    let mut excludes: Vec<String> = Vec::new();

    let pyproject = root.join("pyproject.toml");
    if let Ok(text) = std::fs::read_to_string(&pyproject) {
        if let Ok(value) = text.parse::<toml::Value>() {
            if let Some(ws) = value
                .get("tool")
                .and_then(|t| t.get("uv"))
                .and_then(|u| u.get("workspace"))
            {
                let members = string_array(ws.get("members"))
                    .context("[tool.uv.workspace].members is not an array of strings")?;
                excludes = string_array(ws.get("exclude")).unwrap_or_default();
                patterns = Some(members);
            }
        }
    }
    if patterns.is_none() {
        if let Ok(text) = std::fs::read_to_string(root.join("pnpm-workspace.yaml")) {
            // pnpm also uses this file for plain settings (onlyBuiltDependencies,
            // minimumReleaseAge, ...). Without a `packages:` key the repo is a
            // single package, not a workspace.
            if let Some(parsed) = parse_pnpm_packages(&text)? {
                patterns = Some(parsed);
            }
        }
    }
    if patterns.is_none() {
        if let Ok(text) = std::fs::read_to_string(root.join("package.json")) {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
                let ws = value
                    .get("workspaces")
                    .map(|w| w.get("packages").unwrap_or(w));
                if let Some(list) = ws.and_then(|w| w.as_array()) {
                    patterns = Some(
                        list.iter()
                            .filter_map(|v| v.as_str().map(str::to_string))
                            .collect(),
                    );
                }
            }
        }
    }
    let Some(patterns) = patterns else {
        return Ok(None);
    };
    // pnpm/npm express exclusions inline as `!pattern`; uv uses a separate
    // `exclude` array. Fold both into one exclusion list.
    let (includes, negated): (Vec<String>, Vec<String>) =
        patterns.into_iter().partition(|p| !p.starts_with('!'));
    excludes.extend(
        negated
            .iter()
            .map(|p| p.trim_start_matches('!').to_string()),
    );

    let mut dirs: Vec<String> = Vec::new();
    for pattern in &includes {
        dirs.extend(resolve_pattern(root, pattern)?);
    }
    for pattern in &excludes {
        let excluded: HashSet<String> = resolve_pattern(root, pattern)?.into_iter().collect();
        dirs.retain(|d| !excluded.contains(d));
    }
    dirs.sort();
    dirs.dedup();
    dirs.retain(|d| !d.is_empty() && d != ".");
    if dirs.is_empty() {
        return Ok(None);
    }

    let mut members: Vec<Member> = dirs
        .into_iter()
        .map(|rel| member_manifest(root, &rel))
        .collect();
    // uv documents the workspace root's own package as an implicit member;
    // skipping it would silently never run the root package's tests. The
    // root member's daemon scans the whole tree, so member-file changes
    // reach it as unknown-file fallbacks -- over-running, never under. The
    // fan-out reaches it through the daemon (no CLI re-detection), so this
    // cannot recurse.
    if let Ok(text) = std::fs::read_to_string(&pyproject) {
        if let Ok(value) = text.parse::<toml::Value>() {
            if value.get("project").and_then(|p| p.get("name")).is_some() {
                let mut root_member = member_manifest(root, ".");
                root_member.rel = ".".to_string();
                members.push(root_member);
            }
        }
    }
    // Same rule for JS workspaces: a root package.json that visibly runs
    // tests itself (a test script, a jest config, or a runner dependency)
    // is a real test package, not a manifest shell. swr keeps its whole
    // jest suite at the workspace root; skipping it would run ZERO of the
    // repo's tests while reporting green -- the exact false-pass workspace
    // mode exists to prevent. A shell root without runner evidence stays
    // out, since with no runner configured there is nothing to under-run.
    if !members.iter().any(|m| m.rel == ".") {
        if let Ok(text) = std::fs::read_to_string(root.join("package.json")) {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
                let dep_on = |name: &str| {
                    ["dependencies", "devDependencies"]
                        .iter()
                        .any(|k| value.get(k).and_then(|d| d.get(name)).is_some())
                };
                let runs_tests = value.get("scripts").and_then(|s| s.get("test")).is_some()
                    || value.get("jest").is_some()
                    || dep_on("jest")
                    || dep_on("vitest");
                if runs_tests {
                    let mut root_member = member_manifest(root, ".");
                    root_member.rel = ".".to_string();
                    members.push(root_member);
                }
            }
        }
    }
    Ok(Some(Workspace {
        root: root.to_path_buf(),
        members,
    }))
}

fn string_array(value: Option<&toml::Value>) -> Option<Vec<String>> {
    Some(
        value?
            .as_array()?
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect(),
    )
}

/// `packages:` entries from pnpm-workspace.yaml, parsed structurally (a
/// full YAML parser for a two-key file is a dependency this crate doesn't
/// need). Negated patterns are exclusions we'd otherwise silently ignore --
/// ignoring an EXCLUSION can only add packages, which is the safe
/// direction, so they are applied like uv's `exclude`. Returns `None` when
/// the file has no `packages:` key at all: pnpm also uses this file for
/// plain settings, so its presence alone does not make a workspace. A
/// `packages:` key with no parseable entries still fails loudly.
fn parse_pnpm_packages(text: &str) -> Result<Option<Vec<String>>> {
    let mut in_packages = false;
    let mut saw_packages_key = false;
    let mut patterns = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("packages:") {
            in_packages = true;
            saw_packages_key = true;
            continue;
        }
        if !in_packages {
            continue;
        }
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(entry) = trimmed.strip_prefix("- ") {
            patterns.push(entry.trim().trim_matches(['"', '\'']).to_string());
        } else {
            in_packages = false; // next top-level key
        }
    }
    if !saw_packages_key {
        return Ok(None);
    }
    if patterns.is_empty() {
        bail!("pnpm-workspace.yaml has a `packages:` key but no parseable entries");
    }
    Ok(Some(patterns))
}

/// Member globs support the two shapes that cover real workspaces: a
/// literal directory and a single trailing `*` segment (`packages/*`).
/// Anything fancier fails LOUDLY -- a partially-resolved member list would
/// silently skip packages, which is a wrong-answer machine.
fn resolve_pattern(root: &Path, pattern: &str) -> Result<Vec<String>> {
    let body = pattern.trim_end_matches('/');
    if body.contains("**") || body.matches('*').count() > 1 {
        bail!(
            "workspace member pattern {pattern:?} is more complex than nitro's \
             workspace mode supports (literal dirs and a trailing `/*` only) -- \
             run nitro inside each package instead, or simplify the pattern"
        );
    }
    if let Some(prefix) = body.strip_suffix("/*") {
        if prefix.contains('*') {
            bail!(
                "workspace member pattern {pattern:?}: `*` is only supported as the final segment"
            );
        }
        let dir = root.join(prefix);
        let mut out = Vec::new();
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    let name = entry.file_name();
                    let name = name.to_string_lossy();
                    if name.starts_with('.') {
                        continue;
                    }
                    out.push(format!("{prefix}/{name}"));
                }
            }
        }
        return Ok(out);
    }
    if body.contains('*') {
        bail!("workspace member pattern {pattern:?}: `*` is only supported as the final segment");
    }
    if root.join(body).is_dir() {
        Ok(vec![body.to_string()])
    } else {
        Ok(vec![])
    }
}

/// Name + declared deps from the member's own manifest. Any parse gap
/// yields `name: None` -- connected-to-everything, never silently isolated.
fn member_manifest(root: &Path, rel: &str) -> Member {
    let dir = root.join(rel);
    if let Ok(text) = std::fs::read_to_string(dir.join("pyproject.toml")) {
        if let Ok(value) = text.parse::<toml::Value>() {
            let name = value
                .get("project")
                .and_then(|p| p.get("name"))
                .and_then(|n| n.as_str())
                .map(normalize);
            let mut deps = Vec::new();
            if let Some(project) = value.get("project") {
                collect_requirements(project.get("dependencies"), &mut deps);
                if let Some(optional) = project
                    .get("optional-dependencies")
                    .and_then(|o| o.as_table())
                {
                    for group in optional.values() {
                        collect_requirements(Some(group), &mut deps);
                    }
                }
            }
            // PEP 735 dependency groups -- where test-only deps on sibling
            // packages usually live, which is exactly the edge that decides
            // whether the sibling's change reruns these tests.
            if let Some(groups) = value.get("dependency-groups").and_then(|g| g.as_table()) {
                for group in groups.values() {
                    collect_requirements(Some(group), &mut deps);
                }
            }
            return Member {
                rel: rel.to_string(),
                name,
                deps,
            };
        }
    }
    if let Ok(text) = std::fs::read_to_string(dir.join("package.json")) {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
            let name = value.get("name").and_then(|n| n.as_str()).map(normalize);
            let mut deps = Vec::new();
            for key in ["dependencies", "devDependencies", "peerDependencies"] {
                if let Some(map) = value.get(key).and_then(|d| d.as_object()) {
                    deps.extend(map.keys().map(|k| normalize(k)));
                }
            }
            return Member {
                rel: rel.to_string(),
                name,
                deps,
            };
        }
    }
    Member {
        rel: rel.to_string(),
        name: None,
        deps: Vec::new(),
    }
}

/// Requirement strings ("foo[extra]>=1.2; python_version...") down to bare
/// normalized names. Non-string entries (PEP 735 `{include-group = ...}`
/// tables) are skipped -- they name groups, not packages.
fn collect_requirements(value: Option<&toml::Value>, out: &mut Vec<String>) {
    let Some(array) = value.and_then(|v| v.as_array()) else {
        return;
    };
    for entry in array {
        if let Some(req) = entry.as_str() {
            let name: String = req
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
                .collect();
            if !name.is_empty() {
                out.push(normalize(&name));
            }
        }
    }
}

/// Which members must run their FULL suite because a package they declare a
/// dependency on changed. BFS over reverse declared edges from the changed
/// set; opaque members (unparseable manifest) are connected to everything
/// in both directions.
pub fn dependents_of(members: &[Member], changed_rels: &HashSet<String>) -> HashSet<String> {
    let name_to_rel: HashMap<&str, &str> = members
        .iter()
        .filter_map(|m| m.name.as_deref().map(|n| (n, m.rel.as_str())))
        .collect();
    // reverse edge: dependency rel -> dependent rels
    let mut dependents: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut opaque: Vec<&str> = Vec::new();
    for member in members {
        if member.name.is_none() {
            opaque.push(&member.rel);
        }
        for dep in &member.deps {
            if let Some(dep_rel) = name_to_rel.get(dep.as_str()).copied() {
                dependents.entry(dep_rel).or_default().push(&member.rel);
            }
        }
    }

    let mut affected: HashSet<String> = HashSet::new();
    let mut queue: Vec<&str> = Vec::new();
    for rel in changed_rels {
        queue.push(rel.as_str());
        // An opaque member changing may affect anyone (nobody can declare a
        // dep on a nameless package): everything is a dependent.
        if members.iter().any(|m| m.rel == *rel && m.name.is_none()) {
            for m in members {
                if !changed_rels.contains(&m.rel) {
                    affected.insert(m.rel.clone());
                }
            }
        }
    }
    // Any change at all may affect an opaque member (its deps are unknown).
    if !changed_rels.is_empty() {
        for rel in &opaque {
            if !changed_rels.contains(*rel) {
                affected.insert(rel.to_string());
            }
        }
    }
    let mut visited: HashSet<&str> = queue.iter().copied().collect();
    while let Some(rel) = queue.pop() {
        for dependent in dependents.get(rel).into_iter().flatten().copied() {
            // A dependent that ALSO changed itself still enters `affected`:
            // its phase-1 run selected for its OWN edit, which says nothing
            // about the dependency's impact on it. `visited` only stops the
            // traversal from looping, never the marking.
            affected.insert(dependent.to_string());
            if visited.insert(dependent) {
                queue.push(dependent);
            }
        }
    }
    affected
}

/// Root files -- everything not inside any member -- fingerprinted so a
/// change to shared config (root pyproject, lockfile, shared conftest)
/// forces every member to run its full suite. First contact (no recorded
/// fingerprint) also forces it: no evidence yet means run more.
fn root_fingerprint(ws: &Workspace) -> Result<String> {
    let scan = nitro_core::diff::scan_working_tree(&ws.root)?;
    // The root pseudo-member ("."), when present, deliberately does NOT
    // claim files here: a "packages/" prefix scopes a real member, but "./"
    // would scope nothing, and root-level files staying in this fingerprint
    // is the safety property (root config changes force everyone).
    let prefixes: Vec<String> = ws
        .members
        .iter()
        .filter(|m| m.rel != ".")
        .map(|m| format!("{}/", m.rel))
        .collect();
    let root_only: HashMap<String, String> = scan
        .hashes
        .into_iter()
        .filter(|(path, _)| !prefixes.iter().any(|p| path.starts_with(p.as_str())))
        .collect();
    Ok(nitro_core::diff::tree_fingerprint(&root_only))
}

fn state_path(root: &Path) -> PathBuf {
    root.join(".nitro").join("workspace-state.json")
}

fn recorded_fingerprint(root: &Path) -> Option<String> {
    let text = std::fs::read_to_string(state_path(root)).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    value
        .get("root_fingerprint")
        .and_then(|f| f.as_str())
        .map(str::to_string)
}

fn record_fingerprint(root: &Path, fingerprint: &str) -> Result<()> {
    let dir = root.join(".nitro");
    std::fs::create_dir_all(&dir)?;
    std::fs::write(
        state_path(root),
        serde_json::json!({ "root_fingerprint": fingerprint }).to_string(),
    )?;
    Ok(())
}

/// The fan-out. Phase 1: every member runs through its own daemon state
/// (selective -- cheap no-ops for untouched packages). Phase 2: declared
/// dependents of the packages that actually changed run their FULL suite.
/// Returns whether anything failed; the caller owns the exit code.
pub async fn run(ws: &Workspace, verbose: bool, json: bool, all: bool) -> Result<bool> {
    use nitro_core::protocol::ClientResponse;

    // The daemon resolves project paths from ITS OWN cwd -- a relative
    // "./packages/app" from our cwd is a nonexistent directory from its.
    let root_abs = std::fs::canonicalize(&ws.root)
        .with_context(|| format!("could not resolve {}", ws.root.display()))?;
    let fingerprint = root_fingerprint(ws)?;
    let recorded = recorded_fingerprint(&ws.root);
    let root_changed = recorded.as_deref() != Some(fingerprint.as_str());
    let force_all = all || root_changed;
    if !json {
        let n = ws.members.len();
        if force_all && !all {
            let why = if recorded.is_none() {
                "first workspace run"
            } else {
                "root-level files changed"
            };
            println!(
                "workspace: {n} member package(s); {why} -- running every package's full suite"
            );
        } else {
            println!("workspace: {n} member package(s)");
        }
    }

    let mut results: Vec<(String, ClientResponse, bool)> = Vec::new(); // (rel, response, ran_all)
    let mut any_error = false;
    for member in &ws.members {
        let dir = root_abs.join(&member.rel);
        let response = crate::daemon::run(&dir, None, verbose, vec![], vec![], force_all, false)
            .await
            .unwrap_or_else(|e| ClientResponse::Error {
                message: format!("{e:#}"),
            });
        if matches!(response, ClientResponse::Error { .. }) {
            any_error = true;
        }
        results.push((member.rel.clone(), response, force_all));
    }

    if !force_all {
        let changed: HashSet<String> = results
            .iter()
            .filter(|(_, response, _)| match response {
                ClientResponse::RunResult(summary) => {
                    !summary.changed_files.is_empty() || summary.fallback_reason.is_some()
                }
                // A member that ERRORED told us nothing about its changes --
                // its dependents must run fully rather than assume quiet.
                ClientResponse::Error { .. } => true,
            })
            .map(|(rel, _, _)| rel.clone())
            .collect();
        for rel in dependents_of(&ws.members, &changed) {
            let dir = root_abs.join(&rel);
            let response = crate::daemon::run(&dir, None, verbose, vec![], vec![], true, false)
                .await
                .unwrap_or_else(|e| ClientResponse::Error {
                    message: format!("{e:#}"),
                });
            if matches!(response, ClientResponse::Error { .. }) {
                any_error = true;
            }
            // Replace the phase-1 entry: the full run supersedes it.
            if let Some(slot) = results.iter_mut().find(|(r, _, _)| *r == rel) {
                *slot = (rel, response, true);
            }
        }
    }

    let mut any_failed = false;
    if json {
        let entries: Vec<serde_json::Value> = results
            .iter()
            .map(|(rel, response, ran_all)| match response {
                ClientResponse::RunResult(summary) => {
                    if summary.failed > 0 {
                        any_failed = true;
                    }
                    serde_json::json!({ "package": rel, "full_suite": ran_all, "run": summary })
                }
                ClientResponse::Error { message } => {
                    any_failed = true;
                    serde_json::json!({ "package": rel, "error": message })
                }
            })
            .collect();
        println!("{}", serde_json::json!({ "workspace": entries }));
    } else {
        for (rel, response, ran_all) in results {
            let label = if ran_all {
                " (full suite: a dependency package changed)"
            } else {
                ""
            };
            let label = if force_all { "" } else { label };
            println!("\n=== {rel}{label} ===");
            if crate::render_response(response, verbose, false) {
                any_failed = true;
            }
        }
    }

    // Only advance the root baseline when every member produced a verdict:
    // an errored member never saw this root state, and advancing past it
    // would hide the root change from its next run.
    if !any_error {
        record_fingerprint(&ws.root, &fingerprint)?;
    }
    Ok(any_failed || any_error)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member(rel: &str, name: Option<&str>, deps: &[&str]) -> Member {
        Member {
            rel: rel.to_string(),
            name: name.map(normalize),
            deps: deps.iter().map(|d| normalize(d)).collect(),
        }
    }

    #[test]
    fn declared_dependents_run_when_a_dependency_changes() {
        let members = vec![
            member("packages/lib", Some("my-lib"), &[]),
            member("packages/app", Some("my-app"), &["my_lib"]), // note: _ vs - normalizes
            member("packages/other", Some("other"), &[]),
        ];
        let changed: HashSet<String> = ["packages/lib".to_string()].into();
        let affected = dependents_of(&members, &changed);
        assert!(affected.contains("packages/app"));
        assert!(!affected.contains("packages/other"));
    }

    #[test]
    fn dependents_chase_the_transitive_chain() {
        let members = vec![
            member("a", Some("a"), &[]),
            member("b", Some("b"), &["a"]),
            member("c", Some("c"), &["b"]),
        ];
        let changed: HashSet<String> = ["a".to_string()].into();
        let affected = dependents_of(&members, &changed);
        assert!(affected.contains("b") && affected.contains("c"));
    }

    #[test]
    fn a_dependent_that_also_changed_still_needs_its_full_suite() {
        // app edited its own file AND lib (its dependency) changed: app's
        // selective run covered the app edit only, so app must still be in
        // the full-suite set. Caught live in the first e2e -- seeding the
        // BFS visited set with the changed members silently dropped it.
        let members = vec![
            member("packages/lib", Some("my-lib"), &[]),
            member("packages/app", Some("my-app"), &["my-lib"]),
        ];
        let changed: HashSet<String> =
            ["packages/lib".to_string(), "packages/app".to_string()].into();
        assert!(dependents_of(&members, &changed).contains("packages/app"));
    }

    #[test]
    fn an_opaque_member_is_connected_in_both_directions() {
        let members = vec![
            member("known", Some("known"), &[]),
            member("mystery", None, &[]),
        ];
        // mystery changed: everyone is a potential dependent.
        let changed: HashSet<String> = ["mystery".to_string()].into();
        assert!(dependents_of(&members, &changed).contains("known"));
        // known changed: mystery's deps are unknown, so it must run.
        let changed: HashSet<String> = ["known".to_string()].into();
        assert!(dependents_of(&members, &changed).contains("mystery"));
    }

    #[test]
    fn uv_workspace_detection_resolves_star_members_and_reads_deps() {
        let dir = std::env::temp_dir().join(format!("nitro-ws-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("packages/lib")).unwrap();
        std::fs::create_dir_all(dir.join("packages/app")).unwrap();
        std::fs::write(
            dir.join("pyproject.toml"),
            "[tool.uv.workspace]\nmembers = [\"packages/*\"]\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("packages/lib/pyproject.toml"),
            "[project]\nname = \"my-lib\"\ndependencies = []\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("packages/app/pyproject.toml"),
            "[project]\nname = \"my-app\"\ndependencies = [\"my_lib>=0.1\", \"requests\"]\n",
        )
        .unwrap();

        let ws = detect(&dir).unwrap().expect("workspace detected");
        let rels: Vec<&str> = ws.members.iter().map(|m| m.rel.as_str()).collect();
        assert_eq!(rels, vec!["packages/app", "packages/lib"]);
        let app = &ws.members[0];
        assert_eq!(app.name.as_deref(), Some("my-app"));
        assert!(app.deps.contains(&"my-lib".to_string()));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_plain_project_is_not_a_workspace() {
        let dir = std::env::temp_dir().join(format!("nitro-ws-plain-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("pyproject.toml"),
            "[project]\nname = \"solo\"\ndependencies = []\n",
        )
        .unwrap();
        assert!(detect(&dir).unwrap().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unsupported_member_patterns_fail_loudly_instead_of_skipping_packages() {
        let dir = std::env::temp_dir().join(format!("nitro-ws-glob-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("pyproject.toml"),
            "[tool.uv.workspace]\nmembers = [\"packages/**/nested\"]\n",
        )
        .unwrap();
        assert!(detect(&dir).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pnpm_packages_parse_and_stop_at_the_next_key() {
        let text = "packages:\n  - \"packages/*\"\n  - 'tools/cli'\ncatalog:\n  react: ^18\n";
        let patterns = parse_pnpm_packages(text).unwrap().unwrap();
        assert_eq!(patterns, vec!["packages/*", "tools/cli"]);
    }

    #[test]
    fn a_js_root_that_runs_tests_itself_is_an_implicit_member() {
        // swr's shape: member packages hold source, the whole jest suite
        // lives at the workspace root. Skipping the root ran zero tests.
        let dir = std::env::temp_dir().join(format!("nitro-ws-jsroot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("core")).unwrap();
        std::fs::write(dir.join("pnpm-workspace.yaml"), "packages:\n  - 'core'\n").unwrap();
        std::fs::write(dir.join("core/package.json"), "{\"name\": \"core\"}").unwrap();
        std::fs::write(
            dir.join("package.json"),
            "{\"name\": \"swr\", \"scripts\": {\"test\": \"jest\"}}",
        )
        .unwrap();
        let ws = detect(&dir).unwrap().unwrap();
        assert!(ws.members.iter().any(|m| m.rel == "."));
        assert!(ws.members.iter().any(|m| m.rel == "core"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_js_shell_root_without_runner_evidence_stays_out() {
        let dir = std::env::temp_dir().join(format!("nitro-ws-jsshell-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("core")).unwrap();
        std::fs::write(dir.join("pnpm-workspace.yaml"), "packages:\n  - 'core'\n").unwrap();
        std::fs::write(dir.join("core/package.json"), "{\"name\": \"core\"}").unwrap();
        std::fs::write(
            dir.join("package.json"),
            "{\"name\": \"shell\", \"private\": true}",
        )
        .unwrap();
        let ws = detect(&dir).unwrap().unwrap();
        assert!(!ws.members.iter().any(|m| m.rel == "."));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pnpm_settings_only_file_is_not_a_workspace() {
        // pnpm uses pnpm-workspace.yaml for plain settings too (vercel/ms
        // does exactly this); no `packages:` key means single package.
        let text = "onlyBuiltDependencies:\n  - unrs-resolver\nminimumReleaseAge: 2880\n";
        assert!(parse_pnpm_packages(text).unwrap().is_none());
    }

    #[test]
    fn pnpm_packages_key_with_no_entries_still_fails_loudly() {
        let text = "packages:\ncatalog:\n  react: ^18\n";
        assert!(parse_pnpm_packages(text).is_err());
    }
}

//! `nitro graph export` / `nitro graph import`: warm from first contact.
//!
//! The worst nitro moment is the first run in a fresh clone -- no coverage,
//! full fallback, empty trust ledger -- and every teammate and every CI
//! runner pays it separately. A seed moves the graph between machines: CI
//! exports after its full run, a fresh clone imports, and its first `nitro
//! run` selects like the machine that has been running all along.
//!
//! ## Why importing someone else's graph is sound
//!
//! The graph's `file_hashes` describe the SEED commit's tree. On the next
//! scan, every file that differs from that tree -- everything the importer's
//! checkout has changed since the seed commit -- reads as changed and
//! selects its covering tests; unknown files trip the fallback exactly as
//! they always do. An imported graph is indistinguishable from "this machine
//! ran nitro at the seed commit and then many edits happened", a state every
//! selection mechanism already handles. Coverage keys are project-relative
//! paths, so nothing machine-specific rides along. The seed's commit is
//! recorded and checked on import (`git merge-base --is-ancestor`): a seed
//! from an unrelated branch still works -- more files read as changed, more
//! tests run, never fewer -- so ancestry failure is a warning, not an error.
//!
//! ## What a seed deliberately does NOT do
//!
//! Import refuses to overwrite an existing graph without `--force`: local
//! state is the fresher truth wherever it exists, and a seed that silently
//! replaced it could roll a project's trust ledger and standing-failure set
//! backwards.

use anyhow::{bail, Context, Result};
use std::path::Path;

/// Wrapper format version -- bump on incompatible changes so an old binary
/// refuses a new seed loudly instead of misreading it.
const SEED_FORMAT: u32 = 1;

pub fn export(project: &Path, out: &Path) -> Result<()> {
    let graph_path = nitrod::persist::graph_path(project);
    let graph = std::fs::read_to_string(&graph_path).with_context(|| {
        format!(
            "no graph to export at {} -- run `nitro run` at least once first",
            graph_path.display()
        )
    })?;
    // Validate before shipping: exporting an unreadable graph would move a
    // corruption to every importer.
    let graph_value: serde_json::Value =
        serde_json::from_str(&graph).context("the local graph.json is not valid JSON")?;

    let commit = git_head(project);
    let seed = serde_json::json!({
        "nitro_graph_seed": SEED_FORMAT,
        "commit": commit,
        "graph": graph_value,
    });
    std::fs::write(out, serde_json::to_string(&seed)?)
        .with_context(|| format!("could not write {}", out.display()))?;
    println!(
        "exported graph seed to {} (commit {})",
        out.display(),
        commit.as_deref().unwrap_or("unknown")
    );
    Ok(())
}

pub fn import(project: &Path, seed_path: &Path, force: bool) -> Result<()> {
    let graph_path = nitrod::persist::graph_path(project);
    if graph_path.exists() && !force {
        bail!(
            "{} already exists -- this project already has local state, which is fresher \
             than any seed. Pass --force to replace it anyway.",
            graph_path.display()
        );
    }
    let raw = std::fs::read_to_string(seed_path)
        .with_context(|| format!("could not read {}", seed_path.display()))?;
    let seed: serde_json::Value =
        serde_json::from_str(&raw).context("the seed file is not valid JSON")?;
    match seed.get("nitro_graph_seed").and_then(|v| v.as_u64()) {
        Some(version) if version == SEED_FORMAT as u64 => {}
        Some(version) => bail!(
            "seed format {version} is newer than this nitro understands ({SEED_FORMAT}) -- \
             upgrade nitro"
        ),
        None => bail!("not a nitro graph seed (missing nitro_graph_seed marker)"),
    }
    let graph = seed
        .get("graph")
        .context("seed carries no graph payload")?;
    // Round-trip through the real deserializer: an import that written bytes
    // the daemon then can't load would be worse than no import.
    let parsed = nitro_core::graph::DependencyGraph::from_json(&graph.to_string())
        .context("the seed's graph payload does not deserialize as a dependency graph")?;

    if let Some(seed_commit) = seed.get("commit").and_then(|c| c.as_str()) {
        if !is_ancestor(project, seed_commit) {
            println!(
                "note: seed commit {seed_commit} is not an ancestor of HEAD -- still safe \
                 (more files read as changed, more tests run), just less warm"
            );
        }
    }

    if let Some(parent) = graph_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&graph_path, graph.to_string())
        .with_context(|| format!("could not write {}", graph_path.display()))?;
    println!(
        "imported graph seed: {} known tests, baseline {} -- the next `nitro run` \
         selects from it",
        parsed.test_count(),
        if parsed.baseline_established() {
            "established"
        } else {
            "not yet established"
        }
    );
    Ok(())
}

fn git_head(project: &Path) -> Option<String> {
    let out = std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(project)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn is_ancestor(project: &Path, commit: &str) -> bool {
    std::process::Command::new("git")
        .args(["merge-base", "--is-ancestor", commit, "HEAD"])
        .current_dir(project)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "nitro-graph-seed-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn export_import_round_trips_and_respects_local_state() {
        let source = temp_dir("source");
        let mut graph = nitro_core::graph::DependencyGraph::new();
        graph.record_coverage("tests/test_a.py::test_x", &["src/a.py".to_string()]);
        std::fs::create_dir_all(source.join(".nitro")).unwrap();
        std::fs::write(source.join(".nitro/graph.json"), graph.to_json()).unwrap();

        let seed_file = source.join("seed.json");
        export(&source, &seed_file).unwrap();

        // Fresh project: import succeeds and the daemon-readable graph lands.
        let target = temp_dir("target");
        import(&target, &seed_file, false).unwrap();
        let imported = nitro_core::graph::DependencyGraph::from_json(
            &std::fs::read_to_string(target.join(".nitro/graph.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(imported.test_count(), 1);

        // Existing local state: refused without --force, replaced with it.
        assert!(import(&target, &seed_file, false).is_err());
        import(&target, &seed_file, true).unwrap();

        // Garbage in: loud, specific errors.
        let junk = target.join("junk.json");
        std::fs::write(&junk, "{\"graph\": {}}").unwrap();
        let err = import(&temp_dir("junk-target"), &junk, false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("not a nitro graph seed"), "{err}");

        let _ = std::fs::remove_dir_all(&source);
        let _ = std::fs::remove_dir_all(&target);
    }
}

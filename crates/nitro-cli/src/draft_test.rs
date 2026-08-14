//! `nitro impact --draft-test <file>`: turn the test-gap signal into a file.
//!
//! `nitro impact` already says "NO TEST COVERS src/foo.py -- this change is
//! invisible to the suite". This is the action that follows: a test skeleton
//! for exactly that file, derived from what nitro already knows -- the
//! file's public `def`s from its block structure, the repo's own test
//! placement and naming conventions from the graph's known tests, and the
//! import path from the file's location. No model, no guessing at behavior:
//! structure only. The agent fills in the assertions, which is the part
//! that actually needs judgment.
//!
//! Printed to stdout by default; `--write` places it at the conventional
//! path and refuses to overwrite. Deliberately NOT auto-written: a stub
//! test raising NotImplementedError is a standing failure the moment it
//! lands, and a tool that plants failing tests uninvited is a tool that
//! gets uninstalled. The stubs are honest about being stubs -- they raise,
//! never trivially pass, so a drafted-then-forgotten file can't inflate
//! anyone's sense of coverage.

use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};

pub struct Draft {
    /// Repo-convention path the test belongs at (also where --write puts it).
    pub path: PathBuf,
    pub content: String,
}

pub fn draft(project: &Path, source_file: &str) -> Result<Draft> {
    let absolute = project.join(source_file);
    let bytes = std::fs::read(&absolute)
        .with_context(|| format!("could not read {source_file}"))?;
    if !nitro_core::pyblocks::is_python_path(source_file) {
        bail!("--draft-test currently drafts Python tests only (got {source_file})");
    }
    let blocks = nitro_core::pyblocks::analyze(&bytes)
        .context("could not parse the file's block structure")?;

    // Public defs only: leading-underscore names are the module's own
    // business, and a test file that pokes at them is a convention violation
    // nobody asked nitro to commit.
    let functions: Vec<String> = blocks
        .blocks
        .iter()
        .filter(|b| b.is_definition)
        .filter_map(|b| b.name.clone())
        .filter(|name| !name.starts_with('_'))
        .collect();
    if functions.is_empty() {
        bail!(
            "{source_file} has no public top-level functions to draft tests for -- \
             its behavior is exercised through imports or classes, which need \
             judgment a skeleton can't supply"
        );
    }

    let graph = nitrod::persist::load(project);
    let (test_dir, uses_test_prefix) = conventions(&graph);
    let module = module_path(source_file);
    let stem = Path::new(source_file)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("module");
    let file_name = if uses_test_prefix {
        format!("test_{stem}.py")
    } else {
        format!("{stem}_test.py")
    };
    let path = if test_dir.is_empty() {
        PathBuf::from(file_name)
    } else {
        PathBuf::from(test_dir).join(file_name)
    };

    let mut content = format!(
        "# Drafted by `nitro impact --draft-test {source_file}`: nitro found no test\n\
         # covering this file. Structure only -- fill in real arguments and\n\
         # assertions; every stub raises until you do, so nothing here can\n\
         # silently count as coverage.\n\
         from {module} import {imports}\n\n",
        imports = functions.join(", ")
    );
    for function in &functions {
        content.push_str(&format!(
            "def test_{function}():\n    \
             # TODO: call {function}() with real inputs and assert on the result.\n    \
             raise NotImplementedError(\"drafted by nitro -- write me\")\n\n\n"
        ));
    }
    Ok(Draft {
        path,
        content: content.trim_end().to_string() + "\n",
    })
}

/// The repo's own conventions, read off the graph's known tests: the
/// directory holding the most test files, and whether `test_*.py` or
/// `*_test.py` naming dominates. A fresh graph (no tests known) defaults to
/// `tests/` + `test_` prefix -- pytest's most common shape.
fn conventions(graph: &nitro_core::graph::DependencyGraph) -> (String, bool) {
    let mut dir_votes: std::collections::HashMap<String, usize> = Default::default();
    let mut prefix_votes = 0usize;
    let mut suffix_votes = 0usize;
    let mut seen_files: std::collections::HashSet<String> = Default::default();
    for id in graph.all_test_ids() {
        let Some(file) = id.split("::").next() else {
            continue;
        };
        if !seen_files.insert(file.to_string()) {
            continue;
        }
        let dir = file.rsplit_once('/').map_or("", |(d, _)| d);
        *dir_votes.entry(dir.to_string()).or_default() += 1;
        let name = file.rsplit('/').next().unwrap_or(file);
        if name.starts_with("test_") {
            prefix_votes += 1;
        } else if name.ends_with("_test.py") {
            suffix_votes += 1;
        }
    }
    let dir = dir_votes
        .into_iter()
        .max_by_key(|(_, votes)| *votes)
        .map(|(dir, _)| dir)
        .unwrap_or_else(|| "tests".to_string());
    (dir, prefix_votes >= suffix_votes)
}

/// `src/pkg/mod.py` -> `src.pkg.mod` -- with the common `src/` layout
/// stripped when the project imports without it (heuristic: a `src/` first
/// component is a build layout, not an import package, whenever it has no
/// `src/__init__.py`).
fn module_path(source_file: &str) -> String {
    let no_ext = source_file.trim_end_matches(".py");
    let mut parts: Vec<&str> = no_ext.split('/').collect();
    if parts.first() == Some(&"src") && !Path::new("src/__init__.py").exists() {
        parts.remove(0);
    }
    parts.join(".")
}

pub fn run(project: &Path, source_file: &str, write: bool) -> Result<()> {
    let draft = draft(project, source_file)?;
    if write {
        let target = project.join(&draft.path);
        if target.exists() {
            bail!(
                "{} already exists -- refusing to overwrite a real test file with a skeleton",
                draft.path.display()
            );
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&target, &draft.content)?;
        println!(
            "drafted {} -- every stub raises until filled in; `nitro run {}` runs just this file",
            draft.path.display(),
            draft.path.display()
        );
    } else {
        println!("# would be written to: {}", draft.path.display());
        print!("{}", draft.content);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drafts_follow_repo_conventions_and_stub_public_defs_only() {
        let dir = std::env::temp_dir().join(format!(
            "nitro-draft-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("mylib.py"),
            "def parse(text):\n    return text\n\ndef _internal():\n    pass\n\ndef render(tree):\n    return tree\n",
        )
        .unwrap();
        // Teach the graph this repo's convention: suffix naming, in checks/.
        let mut graph = nitro_core::graph::DependencyGraph::new();
        graph.record_coverage("checks/existing_test.py::test_a", &["mylib.py".to_string()]);
        std::fs::create_dir_all(dir.join(".nitro")).unwrap();
        std::fs::write(dir.join(".nitro/graph.json"), graph.to_json()).unwrap();

        let draft = draft(&dir, "mylib.py").unwrap();
        assert_eq!(draft.path, PathBuf::from("checks/mylib_test.py"));
        assert!(draft.content.contains("from mylib import parse, render"));
        assert!(draft.content.contains("def test_parse():"));
        assert!(draft.content.contains("def test_render():"));
        assert!(
            !draft.content.contains("_internal"),
            "private defs stay private"
        );
        assert!(
            draft.content.contains("NotImplementedError"),
            "stubs must raise, never trivially pass"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}

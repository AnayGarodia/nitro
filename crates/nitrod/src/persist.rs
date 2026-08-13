use nitro_core::graph::DependencyGraph;
use std::path::{Path, PathBuf};

pub fn graph_path(project_path: &Path) -> PathBuf {
    project_path.join(".nitro").join("graph.json")
}

pub fn load(project_path: &Path) -> DependencyGraph {
    let path = graph_path(project_path);
    match std::fs::read_to_string(&path) {
        Ok(contents) => {
            DependencyGraph::from_json(&contents).unwrap_or_else(|_| DependencyGraph::new())
        }
        Err(_) => DependencyGraph::new(),
    }
}

pub fn save(project_path: &Path, graph: &mut DependencyGraph) -> anyhow::Result<()> {
    // A clean graph serializes to exactly what is already on disk, so both the
    // serialization and the write are pure waste -- and on a real repo they are
    // not small waste: click's graph.json is 12.7MB, and rewriting it on every
    // invocation measured as most of a 70ms no-op run. The dirty flag is set by
    // every state-changing mutator (`DependencyGraph::is_dirty`); the one
    // mutator that runs on every invocation, `record_file_hashes`, compares
    // before dirtying for exactly this reason.
    if !graph.is_dirty() {
        return Ok(());
    }
    let path = graph_path(project_path);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, graph.to_json())?;
    graph.mark_saved();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use nitro_core::graph::DependencyGraph;
    use std::fs;

    #[test]
    fn saves_and_reloads_a_graph() {
        let dir = std::env::temp_dir().join(format!("nitrod-persist-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let mut g = DependencyGraph::new();
        g.record_coverage("test_a", &["foo.py".to_string()]);
        save(&dir, &mut g).unwrap();

        let loaded = load(&dir);
        let result = loaded.impacted_tests(&["foo.py".to_string()]);
        assert_eq!(result.test_ids, vec!["test_a".to_string()]);
    }

    /// The dirty-flag contract end to end: a mutated graph writes and comes
    /// back clean; a clean graph's save is a no-op (pinned via the file's
    /// mtime being untouched, not via any internal flag); mutating again
    /// re-arms the write. A brand-new EMPTY graph is clean, so a project
    /// where nothing ever ran writes no graph.json at all.
    #[test]
    fn a_clean_graph_skips_the_disk_write_and_a_dirty_one_still_persists() {
        let dir =
            std::env::temp_dir().join(format!("nitrod-persist-dirty-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let mut g = DependencyGraph::new();
        assert!(!g.is_dirty(), "a new empty graph must start clean");
        save(&dir, &mut g).unwrap();
        assert!(
            !graph_path(&dir).exists(),
            "saving a never-mutated graph must write nothing"
        );

        g.record_coverage("test_a", &["foo.py".to_string()]);
        assert!(g.is_dirty());
        save(&dir, &mut g).unwrap();
        assert!(graph_path(&dir).exists());
        assert!(!g.is_dirty(), "a successful save must mark the graph clean");
        let first_write = fs::metadata(graph_path(&dir)).unwrap().modified().unwrap();

        // Same hashes recorded again: record_file_hashes compares before
        // dirtying, so this whole cycle must not touch the file.
        g.record_file_hashes(std::collections::HashMap::new());
        save(&dir, &mut g).unwrap();
        assert_eq!(
            fs::metadata(graph_path(&dir)).unwrap().modified().unwrap(),
            first_write,
            "a no-op cycle rewrote graph.json -- the 70ms-per-invocation tax is back"
        );

        g.record_coverage("test_b", &["bar.py".to_string()]);
        save(&dir, &mut g).unwrap();
        let loaded = load(&dir);
        assert_eq!(
            loaded.impacted_tests(&["bar.py".to_string()]).test_ids,
            vec!["test_b".to_string()],
            "a re-dirtied graph must persist its new state"
        );
    }

    #[test]
    fn loading_a_project_with_no_saved_graph_returns_an_empty_graph() {
        let dir =
            std::env::temp_dir().join(format!("nitrod-persist-test-empty-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let loaded = load(&dir);
        assert!(loaded.known_files().is_empty());
    }
}

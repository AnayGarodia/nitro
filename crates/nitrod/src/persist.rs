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

pub fn save(project_path: &Path, graph: &DependencyGraph) -> anyhow::Result<()> {
    let path = graph_path(project_path);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, graph.to_json())?;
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
        save(&dir, &g).unwrap();

        let loaded = load(&dir);
        let result = loaded.impacted_tests(&["foo.py".to_string()]);
        assert_eq!(result.test_ids, vec!["test_a".to_string()]);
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

// Shared IPC message types for daemon<->worker and cli<->daemon communication

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TestResult {
    pub id: String,
    pub passed: bool,
    pub duration_ms: u64,
    pub failure_detail: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum WorkerCommand {
    RunTests { test_ids: Option<Vec<String>> },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerResponse {
    pub results: Vec<TestResult>,
    pub coverage: HashMap<String, Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ClientRequest {
    Run { project_path: String, base_ref: Option<String>, verbose: bool },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunSummary {
    pub selected: usize,
    pub total: usize,
    pub passed: usize,
    pub failed: usize,
    pub failures: Vec<TestResult>,
    /// Set when the run fell back to "run everything" because the graph couldn't
    /// establish confident coverage -- surfaced to the user/agent so a fallback
    /// run is never silently indistinguishable from a normal selective run.
    pub fallback_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ClientResponse {
    RunResult(RunSummary),
    Error(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_command_round_trips_through_json() {
        let cmd = WorkerCommand::RunTests { test_ids: Some(vec!["test_a".into(), "test_b".into()]) };
        let json = serde_json::to_string(&cmd).unwrap();
        let back: WorkerCommand = serde_json::from_str(&json).unwrap();
        match back {
            WorkerCommand::RunTests { test_ids } => assert_eq!(test_ids, Some(vec!["test_a".to_string(), "test_b".to_string()])),
        }
    }

    #[test]
    fn client_response_round_trips_through_json() {
        let resp = ClientResponse::RunResult(RunSummary {
            selected: 3,
            total: 50,
            passed: 3,
            failed: 0,
            failures: vec![],
            fallback_reason: None,
        });
        let json = serde_json::to_string(&resp).unwrap();
        let back: ClientResponse = serde_json::from_str(&json).unwrap();
        match back {
            ClientResponse::RunResult(s) => {
                assert_eq!(s.selected, 3);
                assert_eq!(s.total, 50);
            }
            ClientResponse::Error(_) => panic!("expected RunResult"),
        }
    }
}

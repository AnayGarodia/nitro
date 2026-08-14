//! `nitro mcp`: a stdio MCP server, so every agent harness -- not just the
//! ones with a PreToolUse-style hook -- can drive nitro as first-class tools.
//!
//! The Claude Code hook covers exactly one harness. Codex, Cursor, OpenHands,
//! and SDK-built agents all speak MCP; registering `nitro mcp` gives them
//! `nitro_run` / `nitro_impact` / `nitro_check` / `nitro_status` with typed
//! arguments, backed by the same daemon and the same selection code as the
//! CLI. Tool results carry the SAME JSON the CLI's `--json` flags emit --
//! one payload shape everywhere, no MCP-only dialect to document or drift.
//!
//! ## Hand-rolled protocol, deliberately
//!
//! The server implements the minimal MCP surface a tools-only server needs:
//! `initialize`, the `notifications/initialized` no-op, `ping`,
//! `tools/list`, and `tools/call`, as JSON-RPC 2.0 over stdin/stdout lines.
//! An SDK dependency would be larger than this file for four tools that all
//! delegate to existing code paths. Anything unrecognized gets a proper
//! JSON-RPC error instead of silence, and notifications (no `id`) are never
//! answered -- replying to a notification is a protocol violation some
//! clients treat as a hard error.
//!
//! Protocol version: the server echoes whatever the client proposes. Every
//! capability used here (tools with JSON Schema inputs, text content
//! results) has been in the protocol since its first public revision, so
//! there is nothing to negotiate.

use anyhow::Result;
use serde_json::{json, Value};
use std::io::Write as _;
use std::path::Path;

use crate::{check, impact};

pub async fn serve(project: &Path) -> Result<()> {
    let stdin = std::io::stdin();
    let mut line = String::new();
    loop {
        line.clear();
        use std::io::BufRead as _;
        if stdin.lock().read_line(&mut line)? == 0 {
            return Ok(()); // client closed stdin: session over
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(message) = serde_json::from_str::<Value>(trimmed) else {
            respond_raw(json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": { "code": -32700, "message": "parse error: not valid JSON" }
            }));
            continue;
        };
        let id = message.get("id").cloned();
        let method = message
            .get("method")
            .and_then(|m| m.as_str())
            .unwrap_or_default()
            .to_string();
        // A notification (no id) never gets a reply, whatever the method.
        let Some(id) = id else { continue };

        let reply = match method.as_str() {
            "initialize" => Ok(json!({
                "protocolVersion": message
                    .pointer("/params/protocolVersion")
                    .cloned()
                    .unwrap_or_else(|| json!("2024-11-05")),
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "nitro", "version": env!("CARGO_PKG_VERSION") },
            })),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": tool_definitions() })),
            "tools/call" => call_tool(project, &message).await,
            other => Err((-32601, format!("method not found: {other}"))),
        };
        match reply {
            Ok(result) => respond_raw(json!({ "jsonrpc": "2.0", "id": id, "result": result })),
            Err((code, msg)) => respond_raw(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": code, "message": msg }
            })),
        }
    }
}

fn respond_raw(payload: Value) {
    let mut stdout = std::io::stdout().lock();
    // One JSON object per line; flush per message because the client blocks
    // on the reply and stdout is block-buffered when not a terminal.
    let _ = writeln!(stdout, "{payload}");
    let _ = stdout.flush();
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "nitro_run",
            "description": "Run the tests impacted by the current changes on a warm worker \
                (or an exact subset via `targets`). Returns the same JSON as `nitro run --json`: \
                selection counts, fallback reason if any, and every failure with full detail. \
                Prefer this over invoking pytest/vitest directly -- it is typically 5-30x faster \
                and never skips a test it cannot prove unaffected.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "targets": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Test files, directories, or node IDs to run exactly as given, bypassing selection (still warm). Omit for change-based selection."
                    },
                    "all": {
                        "type": "boolean",
                        "description": "Run the FULL suite and score it into the trust ledger. The end-of-task confirmation run."
                    },
                    "base_ref": {
                        "type": "string",
                        "description": "Select against a git ref instead of the last run's baseline (e.g. the PR base branch)."
                    }
                }
            }
        },
        {
            "name": "nitro_impact",
            "description": "Show which tests the current changes WOULD run, without running \
                anything -- blast-radius planning before an edit, answered in milliseconds. \
                Also reports changed files no test covers (the test-gap signal).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "base_ref": { "type": "string", "description": "Diff against this git ref instead of the last run." },
                    "shards": { "type": "integer", "description": "Pack the would-run tests into N duration-balanced groups (CI matrix planning)." }
                }
            }
        },
        {
            "name": "nitro_verify",
            "description": "THE post-edit call: run the impacted tests AND the project's own \
                static checkers concurrently on the warm daemon and return one verdict -- \
                `safe: true` iff everything came back clean. Prefer this over separate \
                run/check calls; it costs max(tests, checks), not their sum.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "base_ref": { "type": "string", "description": "Select tests against this git ref instead of the last run." }
                }
            }
        },
        {
            "name": "nitro_check",
            "description": "Run the project's own static checkers (ruff, mypy via its warm \
                dmypy daemon) and return one combined verdict with verbatim error lines. \
                Only checkers the project has configured itself ever run.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "nitro_status",
            "description": "Nitro's state for this project: whether the warm daemon is up, \
                how many tests the dependency graph knows, and the trust ledger's \
                verified-full-run count.",
            "inputSchema": { "type": "object", "properties": {} }
        }
    ])
}

async fn call_tool(project: &Path, message: &Value) -> Result<Value, (i64, String)> {
    let name = message
        .pointer("/params/name")
        .and_then(|n| n.as_str())
        .unwrap_or_default();
    let args = message
        .pointer("/params/arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));

    let outcome: Result<(Value, bool), String> = match name {
        "nitro_run" => run_tool(project, &args).await,
        "nitro_impact" => impact_tool(project, &args),
        "nitro_verify" => {
            let base_ref = args
                .get("base_ref")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let (report, _test_line) =
                crate::verify::collect(project, base_ref.as_deref()).await;
            let is_error = !report.safe;
            Ok((json!({ "verify": report }), is_error))
        }
        "nitro_check" => {
            let report = check::collect(project);
            let failed = report.issues_total > 0
                || report.checkers.iter().any(|c| c.status == "error");
            Ok((json!({ "check": report }), failed))
        }
        "nitro_status" => Ok((status_tool(project), false)),
        other => return Err((-32602, format!("unknown tool: {other}"))),
    };

    // Tool-level failures are MCP tool results with isError, not JSON-RPC
    // errors: the distinction matters because agents read isError results as
    // "the tool ran and here is the bad news" (actionable) while protocol
    // errors read as "the server is broken" (not actionable).
    match outcome {
        Ok((payload, is_error)) => Ok(json!({
            "content": [{ "type": "text", "text": payload.to_string() }],
            "isError": is_error,
        })),
        Err(message) => Ok(json!({
            "content": [{ "type": "text", "text": message }],
            "isError": true,
        })),
    }
}

async fn run_tool(project: &Path, args: &Value) -> Result<(Value, bool), String> {
    let targets: Vec<String> = args
        .get("targets")
        .and_then(|t| t.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str())
                .map(str::to_string)
                // Same guard as the CLI: an empty-string target must not
                // silently become a whole-suite targeted run.
                .filter(|t| !t.trim().is_empty())
                .collect()
        })
        .unwrap_or_default();
    let all = args.get("all").and_then(|v| v.as_bool()).unwrap_or(false);
    let base_ref = args
        .get("base_ref")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    if all && !targets.is_empty() {
        return Err("`all` runs the whole suite; drop `targets`".to_string());
    }

    let response = crate::daemon::run(
        project,
        base_ref.as_deref(),
        false,
        targets,
        Vec::new(),
        all,
        false,
    )
    .await
    .map_err(|e| format!("nitro run failed: {e:#}"))?;

    Ok(match response {
        nitro_core::protocol::ClientResponse::RunResult(summary) => {
            let failed = summary.failed > 0;
            (json!({ "run": summary }), failed)
        }
        nitro_core::protocol::ClientResponse::Error { message } => {
            (json!({ "error": message }), true)
        }
    })
}

fn impact_tool(project: &Path, args: &Value) -> Result<(Value, bool), String> {
    let base_ref = args.get("base_ref").and_then(|v| v.as_str());
    let shards = args
        .get("shards")
        .and_then(|v| v.as_u64())
        .map(|n| n as usize);
    let report = impact::query(project, base_ref, shards)
        .map_err(|e| format!("nitro impact failed: {e:#}"))?;
    Ok((json!({ "impact": report }), false))
}

fn status_tool(project: &Path) -> Value {
    let graph = nitrod::persist::load(project);
    let pid_path = project.join(".nitro").join("nitrod.pid");
    let daemon_pid: Option<i32> = std::fs::read_to_string(&pid_path)
        .ok()
        .and_then(|s| s.trim().parse().ok())
        // A pid file can outlive its daemon (SIGKILL); signal 0 asks the OS
        // whether the process is actually there without touching it.
        .filter(|&pid| unsafe { libc::kill(pid, 0) } == 0);
    json!({
        "status": {
            "daemon_running": daemon_pid.is_some(),
            "daemon_pid": daemon_pid,
            "known_tests": graph.test_count(),
            "baseline_established": graph.baseline_established(),
            "verified_full_runs": graph.verified_full_runs(),
        }
    })
}

/// Register instructions, printed by `nitro mcp --help-install` and the docs:
/// kept next to the server so they can't drift from what it actually speaks.
pub const INSTALL_HINT: &str = "\
Register nitro as an MCP server (run from the project directory):
  Claude Code:   claude mcp add nitro -- nitro mcp
  Codex CLI:     codex mcp add nitro -- nitro mcp
  Generic JSON:  { \"mcpServers\": { \"nitro\": { \"command\": \"nitro\", \"args\": [\"mcp\"] } } }
The server is project-scoped: it answers for the directory it is started in.";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_definitions_are_wellformed_and_complete() {
        let tools = tool_definitions();
        let names: Vec<&str> = tools
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            vec![
                "nitro_run",
                "nitro_impact",
                "nitro_verify",
                "nitro_check",
                "nitro_status"
            ]
        );
        for tool in tools.as_array().unwrap() {
            assert!(
                tool["inputSchema"]["type"] == "object",
                "every tool needs an object schema: {tool}"
            );
            assert!(
                !tool["description"].as_str().unwrap().is_empty(),
                "empty description: {tool}"
            );
        }
    }

    #[tokio::test]
    async fn unknown_tool_is_a_protocol_error_not_a_result() {
        let message = json!({
            "params": { "name": "nitro_frobnicate", "arguments": {} }
        });
        let dir = std::env::temp_dir();
        let err = call_tool(&dir, &message).await;
        // unknown TOOL name is the one case that IS a JSON-RPC error: the
        // client asked for something tools/list never offered.
        assert!(err.is_err());
    }

    #[test]
    fn status_reports_a_dead_pid_file_as_not_running() {
        use std::sync::atomic::{AtomicU32, Ordering};
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "nitro-mcp-status-test-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(dir.join(".nitro")).unwrap();
        // A pid that cannot be a live process of ours.
        std::fs::write(dir.join(".nitro/nitrod.pid"), "999999999").unwrap();
        let status = status_tool(&dir);
        assert_eq!(status["status"]["daemon_running"], json!(false));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

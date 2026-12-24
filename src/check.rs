use crate::error::ApiError;
use crate::shell::{exec_shell_raw, ShellExecRequest};
use crate::types::ExecContext;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::thread;

#[derive(Debug, Clone)]
pub struct CheckCase {
    pub label: String,
    pub command: String,
}

pub fn run_check_cases(
    ctx: &ExecContext,
    cases: &[CheckCase],
) -> Result<(String, Value, bool), ApiError> {
    if cases.is_empty() {
        return Err(ApiError::usage("check requires at least one command"));
    }
    ctx.check_readonly("check")?;

    let mut handles = Vec::with_capacity(cases.len());
    for (idx, case) in cases.iter().enumerate() {
        let ctx_clone = ctx.clone();
        let case_clone = case.clone();
        handles.push(thread::spawn(move || {
            let req = ShellExecRequest {
                command: case_clone.command.clone(),
                shell: None,
                cwd: None,
                env: HashMap::new(),
                timeout_sec: None,
            };
            let res = exec_shell_raw(&ctx_clone, &req, None);
            (idx, case_clone, res)
        }));
    }

    let mut rows = Vec::with_capacity(cases.len());
    for h in handles {
        if let Ok(item) = h.join() {
            rows.push(item);
        }
    }
    rows.sort_by_key(|(idx, _, _)| *idx);

    let mut all_ok = true;
    let mut text = String::new();
    let mut json_rows = Vec::new();
    for (idx, case, res) in rows {
        match res {
            Ok(data) => {
                let code = data.get("exit_code").and_then(|v| v.as_i64()).unwrap_or(1);
                let dur = data.get("duration_ms").and_then(|v| v.as_i64()).unwrap_or(0);
                let stdout = data.get("stdout").and_then(|v| v.as_str()).unwrap_or("");
                let stderr = data.get("stderr").and_then(|v| v.as_str()).unwrap_or("");
                let ok = code == 0;
                if !ok {
                    all_ok = false;
                }
                text.push_str(&format!(
                    "[{}] {} {} (exit={}, {}ms)\n",
                    idx + 1,
                    if ok { "PASS" } else { "FAIL" },
                    case.label,
                    code,
                    dur
                ));
                if !ok {
                    let combined = crate::history::combine_client_output(stdout, stderr);
                    let preview: String = combined.lines().take(15).collect::<Vec<_>>().join("\n");
                    if !preview.is_empty() {
                        text.push_str(&format!("{}\n", preview));
                    }
                }
                json_rows.push(json!({
                    "index": idx + 1,
                    "label": case.label,
                    "command": case.command,
                    "ok": ok,
                    "exit_code": code,
                    "duration_ms": dur,
                    "stdout": stdout,
                    "stderr": stderr,
                }));
            }
            Err(e) => {
                all_ok = false;
                text.push_str(&format!("[{}] ERROR {}: {}\n", idx + 1, case.label, e));
                json_rows.push(json!({
                    "index": idx + 1,
                    "label": case.label,
                    "command": case.command,
                    "ok": false,
                    "error": e.to_string(),
                }));
            }
        }
    }

    Ok((
        text,
        json!({ "ok": all_ok, "cases": json_rows }),
        all_ok,
    ))
}

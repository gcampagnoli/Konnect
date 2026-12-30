//! `check_pcb_readiness`: is the saved schematic ready for PCB work?
//! Registered in the `verification` toolset.

use crate::mcp::protocol::{CallToolResult, ToolContent};
use crate::tool;
use crate::tools::{get_path, ToolContext, ToolDef};
use serde_json::{json, Value};

pub fn tools() -> Vec<ToolDef> {
    vec![tool!(
        "check_pcb_readiness",
        "Decide whether the saved schematic is ready for PCB work: READY, NOT READY or \
         INCOMPLETE, with the evidence. Runs ERC, check_design_requirements and, when a board is \
         given, a dry run of update_pcb_from_schematic. A check that could not run makes the \
         result INCOMPLETE. Read-only; needs kicad-cli.",
        json!({
            "type": "object",
            "properties": {
                "schematic": { "type": "string", "description": "Root .kicad_sch" },
                "board":     { "type": "string", "description": "Board open in KiCad, for the sync preview" }
            },
            "required": ["schematic"]
        }),
        |args, ctx| async move { handle_readiness(args, ctx).await }
    )]
}

/// One check's outcome: `pass`, `blocked` or `unavailable`.
fn check(name: &str, status: &str, detail: Value) -> Value {
    json!({ "check": name, "status": status, "detail": detail })
}

fn verdict(checks: &[Value]) -> &'static str {
    if checks.iter().any(|c| c["status"] == "blocked") {
        "NOT READY"
    } else if checks.iter().any(|c| c["status"] != "pass") {
        "INCOMPLETE"
    } else {
        "READY"
    }
}

fn text_of(result: &CallToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|c| match c {
            ToolContent::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

async fn handle_readiness(args: &Value, ctx: &ToolContext) -> anyhow::Result<CallToolResult> {
    let schematic = get_path(args, "schematic")?;
    let mut checks = Vec::new();

    checks.push(
        match crate::tools::cli::run_erc(&ctx.config.kicad_cli, &schematic).await {
            Ok(report) => {
                let count = |severity: &str| {
                    report
                        .violations
                        .iter()
                        .filter(|v| v.severity == severity)
                        .count()
                };
                let errors: Vec<_> = report
                    .violations
                    .iter()
                    .filter(|v| v.severity == "error")
                    .map(|v| json!({ "rule": v.rule, "description": v.description }))
                    .collect();
                check(
                    "erc",
                    if errors.is_empty() { "pass" } else { "blocked" },
                    json!({ "errors": errors, "warnings": count("warning") }),
                )
            }
            Err(error) => check("erc", "unavailable", json!(format!("{error:#}"))),
        },
    );

    checks.push(
        match crate::tools::requirements::check(ctx, &schematic).await {
            Ok(Some(Ok(result))) => {
                let status = match result["status"].as_str() {
                    Some("PASS") => "pass",
                    Some("FAIL") => "blocked",
                    _ => "unavailable",
                };
                check("design_requirements", status, result)
            }
            Ok(Some(Err(why))) => check("design_requirements", "unavailable", json!(why)),
            Ok(None) => check(
                "design_requirements",
                "unavailable",
                json!("no requirements record"),
            ),
            Err(error) => check(
                "design_requirements",
                "unavailable",
                json!(format!("{error:#}")),
            ),
        },
    );

    checks.push(if args["board"].is_string() {
        let preview = json!({ "schematic": args["schematic"], "board": args["board"] });
        match crate::tools::pcb_sync::handle_update_pcb_from_schematic(&preview, ctx).await {
            Ok(result) => {
                let text = text_of(&result);
                let body: Value = serde_json::from_str(&text).unwrap_or(json!(text));
                let status = if result.is_error {
                    "unavailable"
                } else if body["status"] == "ready" || body["status"] == "no_changes" {
                    "pass"
                } else {
                    "blocked"
                };
                check("board_sync_preview", status, body)
            }
            Err(error) => check(
                "board_sync_preview",
                "unavailable",
                json!(format!("{error:#}")),
            ),
        }
    } else {
        check("board_sync_preview", "unavailable", json!("no board given"))
    });

    Ok(CallToolResult::json(&json!({
        "verdict": verdict(&checks),
        "checks": checks,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_check_that_did_not_run_is_never_ready() {
        let pass = check("a", "pass", Value::Null);
        let off = check("b", "unavailable", Value::Null);
        let bad = check("c", "blocked", Value::Null);
        assert_eq!(verdict(std::slice::from_ref(&pass)), "READY");
        assert_eq!(verdict(&[pass.clone(), off.clone()]), "INCOMPLETE");
        assert_eq!(verdict(&[pass, off, bad]), "NOT READY");
    }
}

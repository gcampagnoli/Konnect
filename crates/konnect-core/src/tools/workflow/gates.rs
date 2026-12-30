//! What must be true to enter a phase. A check that could not run never
//! passes.

use super::{engine, Phase, Project};
use crate::tools::ToolContext;
use anyhow::Context;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// `status` is `pass`, `waived`, `fail` or `unavailable`.
fn outcome(check: &str, status: &str, detail: Value) -> Value {
    json!({ "check": check, "status": status, "detail": detail })
}

pub fn passed(checks: &[Value]) -> bool {
    checks
        .iter()
        .all(|c| c["status"] == "pass" || c["status"] == "waived")
}

/// The root sheet and every sheet below it, each file once.
fn sheet_files(root: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let mut files = vec![root.to_path_buf()];
    let mut next = 0;
    while let Some(file) = files.get(next).cloned() {
        next += 1;
        let text = std::fs::read_to_string(&file)
            .with_context(|| format!("cannot read sheet {}", file.display()))?;
        let tree = konnect_sexp::parse_sexp(&text)?;
        for sheet in tree.find_all("sheet") {
            let props = crate::tools::sch_variants::properties(sheet);
            let name = props
                .get("Sheetfile")
                .or_else(|| props.get("Sheet file"))
                .with_context(|| format!("a sheet in {} names no file", file.display()))?;
            let child = file.parent().unwrap_or(root).join(name);
            if !files.contains(&child) {
                files.push(child);
            }
        }
    }
    Ok(files)
}

/// The components of the whole hierarchy, from the saved sheets.
pub async fn all_components(
    ctx: &Arc<ToolContext>,
    project: &Project,
) -> Result<Vec<Value>, Value> {
    let files = sheet_files(&project.schematic).map_err(|e| json!(format!("{e:#}")))?;
    let mut all = Vec::new();
    for file in files {
        let args = json!({ "schematic": file });
        let summary = engine::call(ctx, "export_netlist_summary", args, project).await;
        match summary.body["components"].as_array() {
            Some(list) if !summary.is_error => all.extend(list.iter().cloned()),
            _ => return Err(summary.body),
        }
    }
    Ok(all)
}

async fn components(ctx: &Arc<ToolContext>, project: &Project) -> Value {
    let list = match all_components(ctx, project).await {
        Ok(list) => list,
        Err(why) => return outcome("schematic_content", "unavailable", why),
    };
    let unannotated: Vec<_> = list
        .iter()
        .filter_map(|c| c["reference"].as_str())
        .filter(|r| r.contains('?'))
        .collect();
    let status = if list.is_empty() || !unannotated.is_empty() {
        "fail"
    } else {
        "pass"
    };
    outcome(
        "schematic_content",
        status,
        json!({ "components": list.len(), "unannotated": unannotated }),
    )
}

async fn erc(ctx: &ToolContext, project: &Project) -> Value {
    match crate::tools::cli::run_erc(&ctx.config.kicad_cli, &project.schematic).await {
        Ok(report) => {
            let errors: Vec<_> = report
                .violations
                .iter()
                .filter(|v| v.severity == "error")
                .map(|v| json!({ "rule": v.rule, "description": v.description }))
                .collect();
            let status = if errors.is_empty() { "pass" } else { "fail" };
            outcome("erc", status, json!({ "errors": errors }))
        }
        Err(e) => outcome("erc", "unavailable", json!(format!("{e:#}"))),
    }
}

/// Only an INCOMPLETE verdict, or no record at all, can be waived by the user.
fn judge_requirements(
    found: Result<Option<Result<Value, String>>, String>,
    waiver: Option<&str>,
) -> Value {
    let waive = |detail: Value| match waiver.map(str::trim).filter(|w| !w.is_empty()) {
        Some(reason) => outcome(
            "design_requirements",
            "waived",
            json!({ "reason": reason, "found": detail }),
        ),
        None => outcome("design_requirements", "unavailable", detail),
    };
    match found {
        Ok(None) => waive(json!(
            "no requirements record (rules_declare can write one)"
        )),
        Ok(Some(Ok(result))) => match result["status"].as_str() {
            Some("PASS") => outcome("design_requirements", "pass", json!("PASS")),
            Some("INCOMPLETE") => waive(result),
            _ => outcome("design_requirements", "fail", result),
        },
        Ok(Some(Err(why))) | Err(why) => outcome("design_requirements", "unavailable", json!(why)),
    }
}

async fn requirements(ctx: &ToolContext, project: &Project, waiver: Option<&str>) -> Value {
    let found = crate::tools::requirements::check(ctx, &project.schematic)
        .await
        .map_err(|e| format!("{e:#}"));
    judge_requirements(found, waiver)
}

fn board_content(project: &Project) -> Value {
    match std::fs::read_to_string(&project.board) {
        Ok(text) => {
            let footprints = text.matches("(footprint ").count();
            // The layer table names Edge.Cuts too; a drawn outline uses `(layer …)`.
            let drawn = text.contains("(layer \"Edge.Cuts\")");
            outcome(
                "board_content",
                if drawn && footprints > 0 {
                    "pass"
                } else {
                    "fail"
                },
                json!({ "footprints": footprints, "outline_drawn": drawn }),
            )
        }
        Err(e) => outcome("board_content", "unavailable", json!(e.to_string())),
    }
}

/// Error-severity DRC findings; `routed` also requires zero unconnected items.
fn judge_drc(body: &Value, is_error: bool, routed: bool) -> Value {
    let Some(violations) = body["violations"].as_array().filter(|_| !is_error) else {
        return outcome("drc", "unavailable", body.clone());
    };
    if body["truncated"] != false {
        return outcome("drc", "unavailable", json!("the DRC listing was cut short"));
    }
    let errors: Vec<_> = violations
        .iter()
        .filter(|v| v["severity"] == "error" && v["rule"] != "unconnected_items")
        .collect();
    let unconnected = body["unconnected_items"].as_u64();
    let status = if !errors.is_empty() || (routed && unconnected.is_some_and(|n| n > 0)) {
        "fail"
    } else if routed && unconnected.is_none() {
        "unavailable"
    } else {
        "pass"
    };
    outcome(
        "drc",
        status,
        json!({
            "errors": errors.len(),
            "first_errors": errors.iter().take(10).collect::<Vec<_>>(),
            "unconnected_items": unconnected,
        }),
    )
}

async fn drc(ctx: &Arc<ToolContext>, project: &Project, routed: bool) -> Value {
    let args = json!({ "severity": "error", "limit": 100_000, "refill_zones": true });
    let result = engine::call(ctx, "run_drc", args, project).await;
    judge_drc(&result.body, result.is_error, routed)
}

pub async fn check(
    ctx: &Arc<ToolContext>,
    project: &Project,
    to: Phase,
    waiver: Option<&str>,
) -> Vec<Value> {
    match to {
        Phase::Schematic => Vec::new(),
        Phase::Verification => vec![components(ctx, project).await],
        Phase::BoardSetup => vec![
            components(ctx, project).await,
            erc(ctx, project).await,
            requirements(ctx, project, waiver).await,
        ],
        Phase::Routing => vec![board_content(project), drc(ctx, project, false).await],
        Phase::Manufacturing => vec![
            erc(ctx, project).await,
            requirements(ctx, project, waiver).await,
            board_content(project),
            drc(ctx, project, true).await,
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_requirement_is_never_waived() {
        let failed = Ok(Some(Ok(json!({ "status": "FAIL" }))));
        assert_eq!(judge_requirements(failed, Some("go on"))["status"], "fail");
        let partial = Ok(Some(Ok(json!({ "status": "INCOMPLETE" }))));
        assert_eq!(
            judge_requirements(partial, Some("go on"))["status"],
            "waived"
        );
        assert_eq!(
            judge_requirements(Ok(None), Some("  "))["status"],
            "unavailable"
        );
        let broken = Err("kicad-cli not found".to_string());
        assert_eq!(
            judge_requirements(broken, Some("go on"))["status"],
            "unavailable"
        );
    }

    #[test]
    fn drc_gate_needs_a_complete_report() {
        let clean = json!({ "violations": [], "truncated": false, "unconnected_items": 0 });
        assert_eq!(judge_drc(&clean, false, true)["status"], "pass");
        let open = json!({
            "violations": [{ "severity": "error", "rule": "unconnected_items" }],
            "truncated": false,
            "unconnected_items": 1
        });
        assert_eq!(judge_drc(&open, false, false)["status"], "pass");
        assert_eq!(judge_drc(&open, false, true)["status"], "fail");
        let unknown = json!({ "violations": [], "truncated": false, "unconnected_items": null });
        assert_eq!(judge_drc(&unknown, false, true)["status"], "unavailable");
        assert_eq!(judge_drc(&clean, true, false)["status"], "unavailable");
        assert!(!passed(&[judge_drc(&unknown, false, true)]));
    }
}

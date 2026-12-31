//! The guided workflow: 23 tools in six phases, with a checked gate between
//! phases and a checkpoint before every change. The tools drive the ordinary
//! engine tools; see docs/GUIDED_WORKFLOW.md.

mod checkpoint;
mod engine;
mod gates;
mod ops;
mod parts;

use crate::mcp::error::ToolErrorKind;
use crate::mcp::protocol::{CallToolResult, ToolContent};
use crate::tools::{ToolContext, ToolDef, ToolHandlerFn};
use engine::Outcome;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    #[default]
    Schematic,
    Verification,
    BoardSetup,
    Routing,
    Manufacturing,
}

const PHASES: [Phase; 5] = [
    Phase::Schematic,
    Phase::Verification,
    Phase::BoardSetup,
    Phase::Routing,
    Phase::Manufacturing,
];

impl Phase {
    fn name(self) -> &'static str {
        match self {
            Phase::Schematic => "schematic",
            Phase::Verification => "verification",
            Phase::BoardSetup => "board_setup",
            Phase::Routing => "routing",
            Phase::Manufacturing => "manufacturing",
        }
    }
}

/// The project the guided tools act on.
#[derive(Debug, Clone)]
pub struct Project {
    pub dir: PathBuf,
    pub pro: PathBuf,
    pub schematic: PathBuf,
    pub board: PathBuf,
}

/// Which project this server process has open.
#[derive(Debug, Default)]
pub struct Session(Mutex<Option<Project>>);

impl Session {
    fn get(&self) -> Option<Project> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn set(&self, project: Project) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(project);
    }
}

/// `<project>/.konnect/workflow.json`.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct State {
    pub phase: Phase,
    /// Set while the project is a draft, a rough layout: the gates report
    /// instead of blocking and no production file is written. Holds the latest
    /// phase whose gates were really passed.
    #[serde(default)]
    pub draft_from: Option<Phase>,
    #[serde(default)]
    pub history: Vec<Value>,
}

fn state_path(dir: &Path) -> PathBuf {
    dir.join(".konnect").join("workflow.json")
}

/// A missing file is a new project; a damaged one is an error, never a
/// silent return to the first phase.
fn load_state(dir: &Path) -> anyhow::Result<State> {
    match std::fs::read(state_path(dir)) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|e| anyhow::anyhow!("{} is not readable: {e}", state_path(dir).display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(State::default()),
        Err(e) => Err(e.into()),
    }
}

fn save_state(dir: &Path, state: &State) -> anyhow::Result<()> {
    let path = state_path(dir);
    std::fs::create_dir_all(dir.join(".konnect"))?;
    let partial = path.with_extension("json.tmp");
    std::fs::write(&partial, serde_json::to_vec_pretty(state)?)?;
    std::fs::rename(partial, path)?;
    Ok(())
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}

/// The phases in which each guided tool is offered. `None`: not a guided tool.
fn phases_of(tool: &str) -> Option<&'static [Phase]> {
    use Phase::*;
    Some(match tool {
        "project_state"
        | "phase_transition"
        | "transaction_rollback"
        | "query_graph"
        | "pcb_shell"
        | "catalog_search"
        | "datasheet_fetch"
        | "design_view" => &PHASES,
        "part_ground" | "part_swap" | "part_import" | "schematic_apply" | "schematic_cleanup" => {
            &[Schematic]
        }
        "rules_declare" => &[Schematic, BoardSetup, Routing],
        "schematic_verify" | "erc_waiver_audit" => &[Verification],
        "board_sync_stackup" | "placement_apply" | "placement_verify" => &[BoardSetup],
        "routing_analyze" => &[BoardSetup, Routing],
        "routing_apply" | "board_verify" => &[Routing],
        "mfg_export_audit" => &[Manufacturing],
        _ => return None,
    })
}

/// Whether guided mode lists `tool` now. Before a project is opened only the
/// tools common to all phases are listed. With `all_phases` (a client that
/// never re-reads the list) every guided tool is listed and the phase is
/// enforced when it is called.
pub(crate) fn listed(ctx: &ToolContext, tool: &str, all_phases: bool) -> bool {
    let Some(phases) = phases_of(tool) else {
        return false;
    };
    if all_phases || phases.len() == PHASES.len() {
        return true;
    }
    ctx.workflow
        .get()
        .and_then(|p| load_state(&p.dir).ok())
        .is_some_and(|s| phases.contains(&s.phase))
}

pub(crate) fn is_guided_tool(tool: &str) -> bool {
    phases_of(tool).is_some()
}

fn refuse(tool: &str, reason: String) -> CallToolResult {
    CallToolResult::error_kind(
        ToolErrorKind::PlanBlocked {
            operation: tool.to_string(),
            reasons: vec![reason.clone()],
        },
        reason,
    )
}

/// The open project and its phase, if `tool` may run in that phase.
fn enter(ctx: &ToolContext, tool: &str) -> Result<(Project, State), CallToolResult> {
    let Some(project) = ctx.workflow.get() else {
        return Err(refuse(
            tool,
            "no project is open: call project_state with the project first".into(),
        ));
    };
    let state = load_state(&project.dir).map_err(|e| refuse(tool, format!("{e:#}")))?;
    let phases = phases_of(tool).unwrap_or(&[]);
    if !phases.contains(&state.phase) {
        let names: Vec<_> = phases.iter().map(|p| p.name()).collect();
        return Err(refuse(
            tool,
            format!(
                "{tool} belongs to phase {}; the project is in {}. Use phase_transition.",
                names.join(" or "),
                state.phase.name()
            ),
        ));
    }
    Ok((project, state))
}

/// A JSON reply, with any pictures the engine tools produced.
fn reply(body: Value, images: Vec<ToolContent>, is_error: bool) -> CallToolResult {
    let mut result = CallToolResult::json(&body);
    result.content.extend(images);
    result.is_error = is_error;
    result
}

fn record(project: &Project, mut entry: Value) -> anyhow::Result<()> {
    let mut state = load_state(&project.dir)?;
    entry["at_ms"] = json!(now_ms());
    state.history.push(entry);
    save_state(&project.dir, &state)
}

fn open_project(path: &str) -> Result<Project, String> {
    let path = std::path::absolute(path).map_err(|e| format!("{path}: {e}"))?;
    let pro = if path.is_dir() {
        let found: Vec<_> = std::fs::read_dir(&path)
            .map_err(|e| format!("{}: {e}", path.display()))?
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "kicad_pro"))
            .collect();
        match found.as_slice() {
            [one] => one.clone(),
            [] => return Err(format!("no .kicad_pro in {}", path.display())),
            _ => return Err("several .kicad_pro files here: name one".into()),
        }
    } else if path.is_file() {
        path.with_extension("kicad_pro")
    } else {
        return Err(format!("{} does not exist", path.display()));
    };
    if !pro.is_file() {
        return Err(format!("{} does not exist", pro.display()));
    }
    Ok(Project {
        dir: pro.parent().ok_or("project has no folder")?.to_path_buf(),
        schematic: pro.with_extension("kicad_sch"),
        board: pro.with_extension("kicad_pcb"),
        pro,
    })
}

fn describe_state(project: &Project, state: &State) -> Value {
    let tools: Vec<&str> = tool_names()
        .iter()
        .copied()
        .filter(|t| phases_of(t).is_some_and(|p| p.contains(&state.phase)))
        .collect();
    let checkpoints: Vec<Value> = checkpoint::list(&project.dir)
        .into_iter()
        .take(5)
        .map(|c| json!({ "id": c.id, "label": c.label, "phase": c.phase }))
        .collect();
    json!({
        "project": project.pro,
        "schematic": { "path": project.schematic, "exists": project.schematic.is_file() },
        "board": { "path": project.board, "exists": project.board.is_file() },
        "phase": state.phase.name(),
        "next_phase": PHASES.iter().find(|p| **p > state.phase).map(|p| p.name()),
        "tools_in_this_phase": tools,
        "draft": state.draft_from.is_some(),
        "recent_checkpoints": checkpoints,
        "recent_history": state.history.iter().rev().take(5).collect::<Vec<_>>(),
        "kicad_lock_files": checkpoint::lock_files(&project.dir),
    })
}

async fn handle_project_state(args: Value, ctx: Arc<ToolContext>) -> CallToolResult {
    let project = match args["project"].as_str() {
        Some(path) => match open_project(path) {
            Ok(project) => project,
            Err(why) => return refuse("project_state", why),
        },
        None => match ctx.workflow.get() {
            Some(project) => project,
            None => return refuse("project_state", "give the project to open".into()),
        },
    };
    let state = match load_state(&project.dir) {
        Ok(state) => state,
        Err(e) => return refuse("project_state", format!("{e:#}")),
    };
    ctx.workflow.set(project.clone());
    CallToolResult::json(&describe_state(&project, &state))
}

async fn handle_phase_transition(
    args: Value,
    ctx: Arc<ToolContext>,
) -> anyhow::Result<CallToolResult> {
    let (project, mut state) = match enter(&ctx, "phase_transition") {
        Ok(entered) => entered,
        Err(refusal) => return Ok(refusal),
    };
    let to: Phase = serde_json::from_value(args["to"].clone())?;
    let from = state.phase;
    let index = |p: Phase| PHASES.iter().position(|x| *x == p).unwrap_or(0);
    let draft = args["draft"]
        .as_bool()
        .unwrap_or(state.draft_from.is_some());
    if to == from && draft == state.draft_from.is_some() {
        return Ok(CallToolResult::json(&describe_state(&project, &state)));
    }
    if draft && to == Phase::Manufacturing {
        return Ok(refuse(
            "phase_transition",
            "a draft has no manufacturing phase; leave the draft first (draft: false)".into(),
        ));
    }
    if let Some(passed) = state.draft_from.filter(|p| !draft && to > *p) {
        return Ok(refuse(
            "phase_transition",
            format!(
                "leaving a draft goes back to {} or earlier, so that the gates are passed for real",
                passed.name()
            ),
        ));
    }
    if index(to) > index(from) + 1 {
        return Ok(refuse(
            "phase_transition",
            format!(
                "phases are passed one at a time; next is {}",
                PHASES[index(from) + 1].name()
            ),
        ));
    }
    let waiver = args["accept_incomplete_requirements"].as_str();
    // Going back is always allowed: it only reopens earlier work.
    let checks = if to > from {
        gates::check(&ctx, &project, to, waiver).await
    } else {
        Vec::new()
    };
    if !draft && !gates::passed(&checks) {
        return Ok(reply(
            json!({ "transition": "refused", "from": from.name(), "to": to.name(), "checks": checks }),
            Vec::new(),
            true,
        ));
    }
    let saved = checkpoint::create(&project.dir, &format!("leave-{}", from.name()), from.name())?;
    let mut entry = json!({ "event": "phase", "from": from, "to": to, "at_ms": now_ms() });
    if let Some(reason) = waiver.filter(|_| to > from) {
        entry["accepted_incomplete_requirements"] = json!(reason);
    }
    entry["draft"] = json!(draft);
    state.draft_from = draft.then(|| state.draft_from.unwrap_or(from).min(to));
    state.phase = to;
    state.history.push(entry);
    save_state(&project.dir, &state)?;
    let mut body = describe_state(&project, &state);
    body["checks"] = json!(checks);
    body["checkpoint"] = json!(saved.id);
    Ok(CallToolResult::json(&body))
}

async fn handle_transaction_rollback(
    args: Value,
    ctx: Arc<ToolContext>,
) -> anyhow::Result<CallToolResult> {
    let (project, mut state) = match enter(&ctx, "transaction_rollback") {
        Ok(entered) => entered,
        Err(refusal) => return Ok(refusal),
    };
    let Some(id) = args["checkpoint"].as_str() else {
        return Ok(CallToolResult::json(&json!({
            "checkpoints": checkpoint::list(&project.dir)
                .into_iter()
                .map(|c| json!({ "id": c.id, "label": c.label, "phase": c.phase, "files": c.files.len() }))
                .collect::<Vec<_>>()
        })));
    };
    let target = match checkpoint::load(&project.dir, id) {
        Ok(target) => target,
        Err(e) => return Ok(refuse("transaction_rollback", format!("{e:#}"))),
    };
    // Taken first, so a rollback can itself be rolled back.
    let safety = checkpoint::create(&project.dir, "before-rollback", state.phase.name())?;
    let restored = match checkpoint::restore(&project.dir, &target) {
        Ok(restored) => restored,
        Err(e) => return Ok(refuse("transaction_rollback", format!("{e:#}"))),
    };
    let from = state.phase;
    state.phase = serde_json::from_value(json!(target.phase)).unwrap_or_default();
    state.draft_from = target.draft_from;
    state.history.push(json!({
        "event": "rollback", "from": from, "to": state.phase, "checkpoint": id, "at_ms": now_ms()
    }));
    save_state(&project.dir, &state)?;
    let mut body = describe_state(&project, &state);
    body["rollback"] = json!(restored);
    body["undo_with_checkpoint"] = json!(safety.id);
    Ok(CallToolResult::json(&body))
}

/// Engine tools whose output a fabricator or assembler would build from, which
/// a draft refuses. Plain Gerbers are not among them: a draft may plot them.
fn is_production_export(tool: &str) -> bool {
    matches!(
        tool,
        "export_manufacturing_package"
            | "export_position_file"
            | "export_bom"
            | "export_ipc2581"
            | "export_odb"
            | "export_gencad"
    )
}

/// Run a guided tool's `steps` in order, stopping at the first failure.
async fn handle_steps(
    tool: &'static str,
    args: Value,
    ctx: Arc<ToolContext>,
) -> anyhow::Result<CallToolResult> {
    let (project, state) = match enter(&ctx, tool) {
        Ok(entered) => entered,
        Err(refusal) => return Ok(refusal),
    };
    let spec = ops::spec(tool).ok_or_else(|| anyhow::anyhow!("{tool} has no operations"))?;
    let described: Vec<Value> = args["describe"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(engine::describe)
        .collect();
    let steps = args["steps"].as_array().cloned().unwrap_or_default();
    if steps.is_empty() {
        if described.is_empty() {
            return Ok(refuse(
                tool,
                "give steps to run, or describe to learn an operation".into(),
            ));
        }
        return Ok(CallToolResult::json(&json!({ "operations": described })));
    }
    // Every name is checked before the first step changes anything.
    if let Some(bad) = steps
        .iter()
        .find(|s| !s["op"].as_str().is_some_and(|op| spec.ops.contains(&op)))
    {
        return Ok(refuse(tool, format!("{tool} does not run {}", bad["op"])));
    }
    let saved = if spec.changes {
        Some(checkpoint::create(&project.dir, tool, state.phase.name())?)
    } else {
        None
    };

    let mut results = Vec::new();
    let mut images = Vec::new();
    let mut failed = false;
    for step in &steps {
        let op = step["op"].as_str().unwrap_or_default();
        let outcome = engine::call(&ctx, op, step["args"].clone(), &project).await;
        images.extend(outcome.images);
        results.push(json!({ "op": op, "ok": !outcome.is_error, "result": outcome.body }));
        if outcome.is_error {
            failed = true;
            break;
        }
    }
    let mut body = json!({
        "steps": results,
        "completed": results.iter().filter(|r| r["ok"] == true).count(),
        "requested": steps.len(),
    });
    if !described.is_empty() {
        body["operations"] = json!(described);
    }
    if let Some(saved) = saved {
        body["checkpoint"] = json!(saved.id);
        if failed && steps.len() > 1 {
            // Saved-file tools are undone at once. Board tools may have changed
            // KiCad's memory, which restoring files would not undo.
            body["after_failure"] = if spec.undo_on_failure {
                match checkpoint::restore(&project.dir, &saved) {
                    Ok(restored) => json!({ "rolled_back": restored }),
                    Err(e) => json!({ "not_rolled_back": format!("{e:#}") }),
                }
            } else {
                json!({ "not_rolled_back": "earlier steps stay applied; see transaction_rollback" })
            };
        }
    }
    Ok(reply(body, images, failed))
}

/// Run fixed operations and report each, without stopping at a failure.
async fn report(
    ctx: &Arc<ToolContext>,
    project: &Project,
    calls: &[(&str, Value)],
) -> (Vec<Value>, Vec<ToolContent>) {
    let mut results = Vec::new();
    let mut images = Vec::new();
    for (op, args) in calls {
        let Outcome {
            is_error,
            body,
            images: pictures,
        } = engine::call(ctx, op, args.clone(), project).await;
        images.extend(pictures);
        results.push(json!({ "op": op, "ran": !is_error, "result": body }));
    }
    (results, images)
}

async fn handle_verify(
    tool: &'static str,
    args: Value,
    ctx: Arc<ToolContext>,
) -> anyhow::Result<CallToolResult> {
    let (project, state) = match enter(&ctx, tool) {
        Ok(entered) => entered,
        Err(refusal) => return Ok(refusal),
    };
    let live = args["live"].as_bool().unwrap_or(false);
    let (calls, gate): (Vec<(&str, Value)>, Option<Phase>) = match tool {
        "schematic_verify" => (
            vec![
                (
                    "find_single_pin_nets",
                    json!({ "schematic_scope": "hierarchy" }),
                ),
                ("find_shorted_nets", json!({})),
                ("find_orphan_items", json!({})),
                ("validate_sheet_pins", json!({})),
            ],
            Some(Phase::BoardSetup),
        ),
        "erc_waiver_audit" => (
            vec![("run_erc", json!({ "include_exclusions": true }))],
            None,
        ),
        "placement_verify" => (vec![("score_placement", json!({}))], Some(Phase::Routing)),
        "board_verify" => (
            vec![(
                "run_drc",
                json!({ "refill_zones": true, "sync_live_board": live }),
            )],
            Some(Phase::Manufacturing),
        ),
        _ => anyhow::bail!("{tool} is not a verification tool"),
    };
    let (results, images) = report(&ctx, &project, &calls).await;
    let mut body = json!({ "reports": results, "draft": state.draft_from.is_some() });
    if let Some(next) = gate {
        // The same checks phase_transition will apply, so there is no surprise.
        let checks = gates::check(&ctx, &project, next, None).await;
        body["verdict"] = json!(if gates::passed(&checks) {
            "PASS"
        } else {
            "NOT PASSED"
        });
        body["gate_to"] = json!(next.name());
        body["checks"] = json!(checks);
    }
    Ok(reply(body, images, false))
}

async fn handle_pcb_shell(args: Value, ctx: Arc<ToolContext>) -> anyhow::Result<CallToolResult> {
    let (project, state) = match enter(&ctx, "pcb_shell") {
        Ok(entered) => entered,
        Err(refusal) => return Ok(refusal),
    };
    let tool = args["tool"].as_str().unwrap_or_default();
    if let Some(true) = args["describe"].as_bool() {
        return Ok(CallToolResult::json(&engine::describe(tool)));
    }
    if state.draft_from.is_some() && is_production_export(tool) {
        return Ok(refuse(
            "pcb_shell",
            format!("{tool} writes production files, which a draft never does"),
        ));
    }
    let gerber_outside_draft = state.draft_from.is_none() && tool.starts_with("export_gerber");
    if tool == "export_manufacturing_package" || gerber_outside_draft {
        return Ok(refuse(
            "pcb_shell",
            "production files are written by mfg_export_audit".into(),
        ));
    }
    if engine::find(tool).is_none() {
        return Ok(refuse(
            "pcb_shell",
            format!("no engine tool '{tool}'; this runs no system commands"),
        ));
    }
    let saved = checkpoint::create(&project.dir, "pcb_shell", state.phase.name())?;
    record(
        &project,
        json!({ "event": "pcb_shell", "tool": tool, "reason": args["reason"] }),
    )?;
    let outcome = engine::call(&ctx, tool, args["args"].clone(), &project).await;
    Ok(reply(
        json!({ "tool": tool, "result": outcome.body, "checkpoint": saved.id }),
        outcome.images,
        outcome.is_error,
    ))
}

/// The renderer answers with the PNG inside its JSON; send it as a picture.
fn take_png(body: &mut Value) -> Option<ToolContent> {
    let data = body.as_object_mut()?.remove("png_base64")?;
    Some(ToolContent::Image {
        data: data.as_str()?.to_string(),
        mime_type: "image/png".to_string(),
    })
}

async fn handle_design_view(args: Value, ctx: Arc<ToolContext>) -> anyhow::Result<CallToolResult> {
    let (project, _) = match enter(&ctx, "design_view") {
        Ok(entered) => entered,
        Err(refusal) => return Ok(refusal),
    };
    let outcome = if args["view"] == "board" {
        engine::call(&ctx, "get_board_2d_view", json!({}), &project).await
    } else {
        let output = project
            .dir
            .join(".konnect")
            .join("views")
            .join("schematic.png");
        std::fs::create_dir_all(output.parent().unwrap_or(&project.dir))?;
        let mut call = json!({ "output": output, "inline": true });
        if let Some(sheet) = args["sheet"].as_str() {
            call["schematic"] = json!(project.dir.join(sheet));
        }
        engine::call(&ctx, "render_schematic_png", call, &project).await
    };
    let mut body = outcome.body;
    let mut images = outcome.images;
    images.extend(take_png(&mut body));
    Ok(reply(
        json!({ "view": args["view"], "result": body }),
        images,
        outcome.is_error,
    ))
}

async fn handle_mfg_export_audit(
    args: Value,
    ctx: Arc<ToolContext>,
) -> anyhow::Result<CallToolResult> {
    let (project, state) = match enter(&ctx, "mfg_export_audit") {
        Ok(entered) => entered,
        Err(refusal) => return Ok(refusal),
    };
    if state.draft_from.is_some() {
        return Ok(refuse(
            "mfg_export_audit",
            "a draft never writes production files".into(),
        ));
    }
    // Checked again here: the design may have changed since the phase was entered.
    let waiver = args["accept_incomplete_requirements"].as_str();
    let checks = gates::check(&ctx, &project, Phase::Manufacturing, waiver).await;
    if !gates::passed(&checks) {
        return Ok(reply(
            json!({ "export": "refused", "checks": checks }),
            Vec::new(),
            true,
        ));
    }
    let mut call = args.clone();
    if let Some(map) = call.as_object_mut() {
        map.remove("accept_incomplete_requirements");
    }
    let outcome = engine::call(&ctx, "export_manufacturing_package", call, &project).await;
    record(
        &project,
        json!({ "event": "export", "output_dir": args["output_dir"], "ok": !outcome.is_error }),
    )?;
    Ok(reply(
        json!({ "checks": checks, "export": outcome.body }),
        outcome.images,
        outcome.is_error,
    ))
}

fn def<F, Fut>(name: &'static str, description: &'static str, schema: Value, handler: F) -> ToolDef
where
    F: Fn(Value, Arc<ToolContext>) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = anyhow::Result<CallToolResult>> + Send + 'static,
{
    let handler: ToolHandlerFn = Arc::new(move |args, ctx| Box::pin(handler(args.clone(), ctx)));
    ToolDef::new(name, description, schema, handler)
}

fn steps_schema(name: &str) -> Value {
    let ops = ops::spec(name).map(|s| s.ops).unwrap_or(&[]);
    json!({
        "type": "object",
        "properties": {
            "steps": {
                "type": "array",
                "description": "Operations to run in order; the first failure stops the run. schematic, board and project default to the open project.",
                "items": {
                    "type": "object",
                    "properties": {
                        "op": { "type": "string", "enum": ops },
                        "args": {
                            "type": "object",
                            "additionalProperties": true,
                            "description": "Arguments of the operation; learn them with describe."
                        }
                    },
                    "required": ["op"]
                }
            },
            "describe": {
                "type": "array",
                "description": "Operations whose description and argument schema to return.",
                "items": { "type": "string", "enum": ops }
            }
        }
    })
}

fn verify_schema(live: bool) -> Value {
    if live {
        json!({
            "type": "object",
            "properties": {
                "live": { "type": "boolean", "description": "Sync and refill the board open in KiCad first", "default": false }
            }
        })
    } else {
        json!({ "type": "object", "properties": {} })
    }
}

/// `tool!` for handlers that keep the shared context, to call engine tools.
macro_rules! arc_tool {
    ($name:expr, $desc:expr, $schema:expr, $handler:expr) => {
        def($name, $desc, $schema, $handler)
    };
}

/// The names in the order they are documented.
fn tool_names() -> &'static [&'static str] {
    &[
        "project_state",
        "phase_transition",
        "transaction_rollback",
        "query_graph",
        "pcb_shell",
        "catalog_search",
        "datasheet_fetch",
        "design_view",
        "part_ground",
        "part_swap",
        "part_import",
        "rules_declare",
        "schematic_apply",
        "schematic_cleanup",
        "schematic_verify",
        "erc_waiver_audit",
        "board_sync_stackup",
        "placement_apply",
        "placement_verify",
        "routing_analyze",
        "routing_apply",
        "board_verify",
        "mfg_export_audit",
    ]
}

/// The tools offered in every phase (toolset `workflow`).
pub fn tools() -> Vec<ToolDef> {
    vec![
        arc_tool!(
            "project_state",
            "Guided workflow: open a project and report its phase, files, checkpoints and the \
             tools of this phase. Call it first.",
            json!({
                "type": "object",
                "properties": {
                    "project": { "type": "string", "description": "Project folder or .kicad_pro; omit to re-read the open one" }
                }
            }),
            |args, ctx| async move { Ok(handle_project_state(args, ctx).await) }
        ),
        arc_tool!(
            "phase_transition",
            "Guided workflow: move to the next phase once its checks pass, or back to any earlier \
             one. Phases: schematic, verification, board_setup, routing, manufacturing. With \
             draft: true the checks only report, for a rough layout such as sizing a board.",
            json!({
                "type": "object",
                "properties": {
                    "to": { "type": "string", "enum": ["schematic", "verification", "board_setup", "routing", "manufacturing"] },
                    "accept_incomplete_requirements": { "type": "string", "description": "The user's reason for going on although requirements are INCOMPLETE; recorded. Never accepts a FAIL." },
                    "draft": { "type": "boolean", "description": "true starts a draft: only when the user asks for a rough layout. A draft never reaches manufacturing or writes a production package; Gerbers can still be plotted with pcb_shell. false leaves it, with 'to' no later than the last phase really passed. Omit to stay as is." }
                },
                "required": ["to"]
            }),
            handle_phase_transition
        ),
        arc_tool!(
            "transaction_rollback",
            "Guided workflow: restore the design files from a checkpoint; without one, list them. \
             The current state is saved first. KiCad must be closed.",
            json!({
                "type": "object",
                "properties": { "checkpoint": { "type": "string" } }
            }),
            handle_transaction_rollback
        ),
        arc_tool!(
            "query_graph",
            "Guided workflow: answer what is connected to what. Read-only.",
            steps_schema("query_graph"),
            |args, ctx| handle_steps("query_graph", args, ctx)
        ),
        arc_tool!(
            "pcb_shell",
            "Guided workflow: run one engine tool when no guided tool fits. Takes a checkpoint and \
             records the reason. It runs no operating-system commands.",
            json!({
                "type": "object",
                "properties": {
                    "tool": { "type": "string", "description": "Engine tool name" },
                    "args": { "type": "object", "additionalProperties": true },
                    "reason": { "type": "string", "description": "Why no guided tool fits" },
                    "describe": { "type": "boolean", "description": "Return the tool's schema instead of running it" }
                },
                "required": ["tool", "reason"]
            }),
            handle_pcb_shell
        ),
        arc_tool!(
            "catalog_search",
            "Guided workflow: find symbols, footprints, templates and catalog parts. Read-only.",
            steps_schema("catalog_search"),
            |args, ctx| handle_steps("catalog_search", args, ctx)
        ),
        arc_tool!(
            "datasheet_fetch",
            "Guided workflow: find a part's datasheet and list those already saved. Downloads only \
             when the user has set KONNECT_ALLOW_DATASHEET_DOWNLOAD=1.",
            json!({
                "type": "object",
                "properties": {
                    "reference": { "type": "string", "description": "Component whose Datasheet field to read" },
                    "mpn": { "type": "string" },
                    "lcsc_id": { "type": "string" },
                    "url": { "type": "string", "description": "https URL of a PDF" },
                    "download": { "type": "boolean", "default": false }
                }
            }),
            parts::handle_datasheet_fetch
        ),
        arc_tool!(
            "design_view",
            "Guided workflow: return a picture of the schematic (PNG) or of the board.",
            json!({
                "type": "object",
                "properties": {
                    "view": { "type": "string", "enum": ["schematic", "board"], "default": "schematic" },
                    "sheet": { "type": "string", "description": "Sheet file, relative to the project folder" }
                }
            }),
            handle_design_view
        ),
    ]
}

/// The tools of particular phases (toolset `workflow_phases`).
pub fn phase_tools() -> Vec<ToolDef> {
    vec![
        arc_tool!(
            "part_ground",
            "Schematic phase: record a part's pins and ratings with the datasheet page each comes \
             from, and compare the pin numbers with the placed symbol.",
            parts::ground_schema(),
            parts::handle_part_ground
        ),
        arc_tool!(
            "part_swap",
            "Schematic phase: replace a part, qualifying the new one first.",
            steps_schema("part_swap"),
            |args, ctx| handle_steps("part_swap", args, ctx)
        ),
        arc_tool!(
            "part_import",
            "Schematic phase: copy a downloaded symbol, footprint and 3D model into the project's \
             lib folder and register the libraries. Existing files are never replaced.",
            parts::import_schema(),
            parts::handle_part_import
        ),
        arc_tool!(
            "rules_declare",
            "Record requirements, rails, netclasses and design rules.",
            steps_schema("rules_declare"),
            |args, ctx| handle_steps("rules_declare", args, ctx)
        ),
        arc_tool!(
            "schematic_apply",
            "Schematic phase: place parts, connect pins, add and reuse sheets. A failed run is \
             rolled back.",
            steps_schema("schematic_apply"),
            |args, ctx| handle_steps("schematic_apply", args, ctx)
        ),
        arc_tool!(
            "schematic_cleanup",
            "Schematic phase: tidy the drawing. A failed run is rolled back.",
            steps_schema("schematic_cleanup"),
            |args, ctx| handle_steps("schematic_cleanup", args, ctx)
        ),
        arc_tool!(
            "schematic_verify",
            "Verification phase: ERC, requirements, single-pin, shorted and orphan nets, sheet pins.",
            verify_schema(false),
            |args, ctx| handle_verify("schematic_verify", args, ctx)
        ),
        arc_tool!(
            "erc_waiver_audit",
            "Verification phase: list ERC findings and check each exclusion against the saved files.",
            verify_schema(false),
            |args, ctx| handle_verify("erc_waiver_audit", args, ctx)
        ),
        arc_tool!(
            "board_sync_stackup",
            "Board setup: bring the schematic, outline and stackup to the board.",
            steps_schema("board_sync_stackup"),
            |args, ctx| handle_steps("board_sync_stackup", args, ctx)
        ),
        arc_tool!(
            "placement_apply",
            "Board setup: place footprints.",
            steps_schema("placement_apply"),
            |args, ctx| handle_steps("placement_apply", args, ctx)
        ),
        arc_tool!(
            "placement_verify",
            "Board setup: score the placement and run the checks for entering routing.",
            verify_schema(false),
            |args, ctx| handle_verify("placement_verify", args, ctx)
        ),
        arc_tool!(
            "routing_analyze",
            "Measure routes, clearances and geometry. Read-only.",
            steps_schema("routing_analyze"),
            |args, ctx| handle_steps("routing_analyze", args, ctx)
        ),
        arc_tool!(
            "routing_apply",
            "Routing: tracks, vias, pours, differential pairs and the autorouter.",
            steps_schema("routing_apply"),
            |args, ctx| handle_steps("routing_apply", args, ctx)
        ),
        arc_tool!(
            "board_verify",
            "Routing: refill zones and run KiCad's DRC with the checks for manufacturing.",
            verify_schema(true),
            |args, ctx| handle_verify("board_verify", args, ctx)
        ),
        arc_tool!(
            "mfg_export_audit",
            "Manufacturing: run ERC, requirements and DRC again and write the production files only \
             if all pass.",
            json!({
                "type": "object",
                "properties": {
                    "output_dir": { "type": "string" },
                    "fab_house": { "type": "string" },
                    "include_assembly": { "type": "boolean" },
                    "accept_incomplete_requirements": { "type": "string" }
                },
                "required": ["output_dir"]
            }),
            handle_mfg_export_audit
        ),
    ]
}

#[cfg(test)]
mod tests;

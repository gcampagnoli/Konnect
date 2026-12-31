use super::*;
use crate::router::ToolRouter;
use crate::tools::ServerConfig;

fn context() -> Arc<ToolContext> {
    Arc::new(ToolContext::new(
        ServerConfig::default(),
        Arc::new(ToolRouter::new()),
    ))
}

async fn call(ctx: &Arc<ToolContext>, name: &str, args: Value) -> (bool, Value) {
    let def = tools()
        .into_iter()
        .chain(phase_tools())
        .find(|d| d.name == name)
        .unwrap();
    def.input_validator
        .validate(&args)
        .expect("valid arguments");
    let result = (def.handler)(&args, ctx.clone()).await.unwrap();
    let text = match &result.content[0] {
        ToolContent::Text { text } => text.clone(),
        other => panic!("expected text, got {other:?}"),
    };
    let body = serde_json::from_str(&text).unwrap_or(Value::String(text));
    (result.is_error, body)
}

/// A real, empty project made by the engine.
async fn project() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let create = engine::find("create_project").unwrap();
    let args = json!({ "path": dir.path().join("amp"), "name": "amp" });
    let result = (create.handler)(&args, context()).await.unwrap();
    assert!(!result.is_error);
    dir
}

#[test]
fn there_are_twenty_three_tools_and_each_has_phases() {
    let defined: Vec<_> = tools()
        .into_iter()
        .chain(phase_tools())
        .map(|d| d.name)
        .collect();
    assert_eq!(defined.len(), 23);
    assert_eq!(defined, tool_names());
    assert!(defined.iter().all(|n| phases_of(n).is_some()));
}

#[test]
fn every_allowed_operation_is_a_real_engine_tool() {
    for tool in ops::STEP_TOOLS {
        for op in ops::spec(tool).unwrap().ops {
            assert!(engine::find(op).is_some(), "{tool}: {op}");
        }
    }
}

#[tokio::test]
async fn tools_need_an_open_project_and_their_own_phase() {
    let ctx = context();
    let (error, _) = call(&ctx, "routing_apply", json!({ "describe": ["add_via"] })).await;
    assert!(error);

    let dir = project().await;
    let root = dir.path().join("amp");
    let (error, body) = call(&ctx, "project_state", json!({ "project": root })).await;
    assert!(!error, "{body}");
    assert_eq!(body["phase"], "schematic");
    assert!(!listed(&ctx, "routing_apply", false));
    assert!(listed(&ctx, "schematic_apply", false));
    assert!(listed(&ctx, "routing_apply", true));

    let (error, body) = call(&ctx, "routing_apply", json!({ "describe": ["add_via"] })).await;
    assert!(error);
    assert!(body.to_string().contains("routing"), "{body}");

    // Phases are passed one at a time, and an empty schematic does not pass.
    let (error, _) = call(&ctx, "phase_transition", json!({ "to": "routing" })).await;
    assert!(error);
    let (error, body) = call(&ctx, "phase_transition", json!({ "to": "verification" })).await;
    assert!(error, "{body}");
    assert_eq!(body["checks"][0]["status"], "fail");
}

#[tokio::test]
async fn a_failed_run_is_rolled_back_and_paths_stay_inside_the_project() {
    let ctx = context();
    let dir = project().await;
    let root = dir.path().join("amp");
    let (error, state) = call(&ctx, "project_state", json!({ "project": root })).await;
    assert!(!error, "{state}");
    let schematic = PathBuf::from(state["schematic"]["path"].as_str().unwrap());
    let before = std::fs::read(&schematic).unwrap();

    let steps = json!({ "steps": [
        { "op": "add_schematic_text", "args": { "text": "hello", "x": 50.0, "y": 50.0 } },
        { "op": "delete_schematic_component", "args": { "reference": "Z9" } }
    ] });
    let (error, body) = call(&ctx, "schematic_apply", steps).await;
    assert!(error);
    assert_eq!(body["completed"], 1, "{body}");
    assert!(body["after_failure"]["rolled_back"].is_object(), "{body}");
    assert_eq!(std::fs::read(&schematic).unwrap(), before);

    let outside = json!({ "steps": [
        { "op": "add_schematic_text",
          "args": { "schematic": "../x.kicad_sch", "text": "a", "x": 1.0, "y": 1.0 } }
    ] });
    let (error, body) = call(&ctx, "schematic_apply", outside).await;
    assert!(error);
    assert!(body.to_string().contains("outside"), "{body}");

    let (error, _) = call(&ctx, "schematic_apply", json!({ "describe": ["add_wire"] })).await;
    assert!(!error);
}

#[tokio::test]
async fn a_change_can_be_rolled_back() {
    let ctx = context();
    let dir = project().await;
    let root = dir.path().join("amp");
    let (_, state) = call(&ctx, "project_state", json!({ "project": root })).await;
    let schematic = PathBuf::from(state["schematic"]["path"].as_str().unwrap());
    let before = std::fs::read(&schematic).unwrap();

    let steps = json!({ "steps": [
        { "op": "add_schematic_text", "args": { "text": "hello", "x": 50.0, "y": 50.0 } }
    ] });
    let (error, body) = call(&ctx, "schematic_apply", steps).await;
    assert!(!error, "{body}");
    assert_ne!(std::fs::read(&schematic).unwrap(), before);

    let id = body["checkpoint"].clone();
    let (error, body) = call(&ctx, "transaction_rollback", json!({ "checkpoint": id })).await;
    assert!(!error, "{body}");
    assert_eq!(std::fs::read(&schematic).unwrap(), before);
}

#[tokio::test]
async fn components_on_sub_sheets_count() {
    let ctx = context();
    let dir = project().await;
    let root = dir.path().join("amp");
    let (_, state) = call(&ctx, "project_state", json!({ "project": root })).await;
    let project = ctx.workflow.get().unwrap();
    assert!(state["schematic"]["exists"].as_bool().unwrap());
    let sheet = |body: &str| format!("(kicad_sch (version 20250114) (uuid \"0\") {body})");
    std::fs::write(
        &project.schematic,
        sheet("(sheet (property \"Sheetfile\" \"child.kicad_sch\"))"),
    )
    .unwrap();
    std::fs::write(
        project.dir.join("child.kicad_sch"),
        sheet("(symbol (lib_id \"Device:R\") (at 0 0 0) (unit 1) (uuid \"1\") (property \"Reference\" \"R1\"))"),
    )
    .unwrap();
    let found = gates::all_components(&ctx, &project).await.unwrap();
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0]["reference"], "R1");
}

#[test]
fn a_rendered_png_is_sent_as_a_picture_not_as_text() {
    let mut body = json!({ "png_base64": "iVBO", "height_px": 10 });
    assert!(matches!(
        take_png(&mut body),
        Some(ToolContent::Image { .. })
    ));
    assert_eq!(body, json!({ "height_px": 10 }));
    assert!(take_png(&mut body).is_none());
}

async fn open_in_draft(ctx: &Arc<ToolContext>, dir: &tempfile::TempDir) {
    let root = dir.path().join("amp");
    let (error, body) = call(ctx, "project_state", json!({ "project": root })).await;
    assert!(!error, "{body}");
    let (error, body) = call(
        ctx,
        "phase_transition",
        json!({ "to": "schematic", "draft": true }),
    )
    .await;
    assert!(!error, "{body}");
    assert_eq!(body["draft"], true);
}

/// An empty project fails every gate, so reaching routing proves they only report.
#[tokio::test]
async fn a_draft_reports_the_checks_instead_of_stopping() {
    let ctx = context();
    let dir = project().await;
    open_in_draft(&ctx, &dir).await;
    for to in ["verification", "board_setup", "routing"] {
        let (error, body) = call(&ctx, "phase_transition", json!({ "to": to })).await;
        assert!(!error, "{body}");
        assert_eq!(body["phase"], to);
        assert_eq!(body["draft"], true);
        assert!(
            body["checks"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c["status"] != "pass"),
            "{body}"
        );
    }
}

#[tokio::test]
async fn gerbers_can_be_plotted_in_a_draft_only() {
    let ctx = context();
    let dir = project().await;
    let args = json!({ "tool": "export_gerber", "args": {}, "reason": "test" });
    let root = dir.path().join("amp");
    let (error, body) = call(&ctx, "project_state", json!({ "project": root })).await;
    assert!(!error, "{body}");
    let (error, body) = call(&ctx, "pcb_shell", args.clone()).await;
    assert!(
        error && body.to_string().contains("mfg_export_audit"),
        "{body}"
    );
    open_in_draft(&ctx, &dir).await;
    let (_, body) = call(&ctx, "pcb_shell", args).await;
    let said = body.to_string();
    assert!(
        !said.contains("mfg_export_audit") && !said.contains("which a draft never does"),
        "{said}"
    );
}

#[tokio::test]
async fn a_draft_never_writes_production_files() {
    let ctx = context();
    let dir = project().await;
    open_in_draft(&ctx, &dir).await;
    for tool in [
        "export_position_file",
        "export_bom",
        "export_ipc2581",
        "export_odb",
        "export_gencad",
        "export_manufacturing_package",
    ] {
        let args = json!({ "tool": tool, "args": {}, "reason": "test" });
        let (error, body) = call(&ctx, "pcb_shell", args).await;
        assert!(
            error && body.to_string().contains("draft"),
            "{tool}: {body}"
        );
    }
    for to in ["verification", "board_setup", "routing"] {
        call(&ctx, "phase_transition", json!({ "to": to })).await;
    }
    let (error, body) = call(&ctx, "phase_transition", json!({ "to": "manufacturing" })).await;
    assert!(error && body.to_string().contains("draft"), "{body}");
}

#[tokio::test]
async fn leaving_a_draft_does_not_keep_the_phases_it_skipped_to() {
    let ctx = context();
    let dir = project().await;
    open_in_draft(&ctx, &dir).await;
    call(&ctx, "phase_transition", json!({ "to": "verification" })).await;

    let stay = json!({ "to": "verification", "draft": false });
    let (error, body) = call(&ctx, "phase_transition", stay).await;
    assert!(error, "{body}");

    let out = json!({ "to": "schematic", "draft": false });
    let (error, body) = call(&ctx, "phase_transition", out).await;
    assert!(!error, "{body}");
    assert_eq!(body["phase"], "schematic");
    assert_eq!(body["draft"], false);
    // The gates block again.
    let (error, body) = call(&ctx, "phase_transition", json!({ "to": "verification" })).await;
    assert!(error, "{body}");
}

#[tokio::test]
async fn rolling_back_to_a_draft_checkpoint_is_a_draft_again() {
    let ctx = context();
    let dir = project().await;
    open_in_draft(&ctx, &dir).await;
    call(&ctx, "phase_transition", json!({ "to": "verification" })).await;
    let (_, body) = call(&ctx, "phase_transition", json!({ "to": "board_setup" })).await;
    // Taken on leaving verification, inside the draft.
    let checkpoint = body["checkpoint"].clone();
    let out = json!({ "to": "schematic", "draft": false });
    call(&ctx, "phase_transition", out).await;

    let back = json!({ "checkpoint": checkpoint });
    let (error, body) = call(&ctx, "transaction_rollback", back).await;
    assert!(!error, "{body}");
    assert_eq!(body["phase"], "verification");
    assert_eq!(body["draft"], true);
}

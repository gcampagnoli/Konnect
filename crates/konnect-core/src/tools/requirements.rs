//! Design requirements record: `get_design_requirements`,
//! `set_design_requirements` and `check_design_requirements`. Registered in
//! the `design_review` toolset.
//!
//! The record lives in `<project>/.konnect/requirements.json`. No KiCad file
//! is ever written. See `docs/DESIGN_REQUIREMENTS.md` for the format.

use crate::mcp::error::ToolErrorKind;
use crate::mcp::protocol::CallToolResult;
use crate::tool;
use crate::tools::{get_path, ToolContext, ToolDef};
use anyhow::Context;
use konnect_sexp::writer::{write_atomic_if_unchanged, write_new_atomic};
use konnect_sexp::{parse_sexp, SexpNode};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};

pub fn tools() -> Vec<ToolDef> {
    vec![
        tool!(
            "get_design_requirements",
            "Read the project's design requirements record (.konnect/requirements.json: rails, \
             component ratings, unconnected-pin dispositions, requirements and evidence) and its \
             record_sha256. record is null when there is none.",
            json!({
                "type": "object",
                "properties": { "schematic": { "type": "string", "description": "Root .kicad_sch" } },
                "required": ["schematic"]
            }),
            |args, _ctx| async move { handle_get(args).await }
        ),
        tool!(
            "set_design_requirements",
            "Replace the whole design requirements record. Pass the record_sha256 that was read as \
             expected_sha256 (omit only to create). Writes only .konnect/requirements.json.",
            json!({
                "type": "object",
                "properties": {
                    "schematic": { "type": "string", "description": "Root .kicad_sch" },
                    "record": {
                        "type": "object",
                        "properties": {
                            "rails": { "type": "array", "description": "{id,net,volts,source_ma?,budget_ma?}" },
                            "components": { "type": "array", "description": "{reference,role?,max_volts?,load_ma?}" },
                            "unconnected_pins": { "type": "array", "description": "{reference,pin,disposition}" },
                            "requirements": { "type": "array", "description": "{id,statement,subjects[],verdict?,evidence?{subject_sha256,files[{path,sha256}]}}" }
                        },
                        "additionalProperties": false
                    },
                    "expected_sha256": { "type": "string" },
                    "dry_run": { "type": "boolean", "default": false }
                },
                "required": ["schematic", "record"]
            }),
            |args, _ctx| async move { handle_set(args).await }
        ),
        tool!(
            "check_design_requirements",
            "Check the requirements record against KiCad's netlist of the saved design: missing \
             references, pins or nets, voltage ratings below their rail, rail budgets, \
             undisposed unconnected pins, unresolved or stale requirements. Read-only; needs \
             kicad-cli.",
            json!({
                "type": "object",
                "properties": { "schematic": { "type": "string", "description": "Root .kicad_sch" } },
                "required": ["schematic"]
            }),
            |args, ctx| async move { handle_check(args, ctx).await }
        ),
    ]
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Record {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    rails: Vec<Rail>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    components: Vec<Component>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    unconnected_pins: Vec<PinDisposition>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    requirements: Vec<Requirement>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Rail {
    id: String,
    net: String,
    volts: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_ma: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    budget_ma: Option<f64>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Component {
    reference: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_volts: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    load_ma: Option<f64>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PinDisposition {
    reference: String,
    pin: String,
    disposition: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Verdict {
    Pass,
    Fail,
    Unresolved,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Requirement {
    id: String,
    statement: String,
    #[serde(default)]
    subjects: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    verdict: Option<Verdict>,
    #[serde(skip_serializing_if = "Option::is_none")]
    evidence: Option<Evidence>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Evidence {
    subject_sha256: String,
    #[serde(default)]
    files: Vec<EvidenceFile>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct EvidenceFile {
    /// Relative to the project directory.
    path: String,
    sha256: String,
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// Binds a conclusion to the requirement it was reached about.
fn subject_sha256(requirement: &Requirement) -> String {
    let subject = json!([requirement.statement, requirement.subjects]);
    sha256_hex(subject.to_string().as_bytes())
}

fn project_dir(schematic: &Path) -> &Path {
    match schematic.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    }
}

fn record_path(schematic: &Path) -> PathBuf {
    project_dir(schematic)
        .join(".konnect")
        .join("requirements.json")
}

/// The raw text and parsed record, or `None` when there is no file.
fn load(schematic: &Path) -> anyhow::Result<Option<(String, Result<Record, String>)>> {
    let path = record_path(schematic);
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            let record = serde_json::from_str(&text).map_err(|e| e.to_string());
            Ok(Some((text, record)))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
    }
}

fn unusable(schematic: &Path, why: &str) -> CallToolResult {
    let path = record_path(schematic).display().to_string();
    let message = format!("{path} cannot be used: {why}");
    CallToolResult::error_kind(
        ToolErrorKind::InvalidConfiguration {
            path,
            reason: why.to_string(),
        },
        &message,
    )
}

/// The first duplicate or out-of-range entry, as (field, reason).
fn invalid(record: &Record) -> Option<(String, String)> {
    fn duplicate(ids: impl Iterator<Item = String>) -> Option<String> {
        let mut seen = HashSet::new();
        ids.into_iter().find(|id| !seen.insert(id.clone()))
    }
    let checks = [
        (
            "rails.id",
            duplicate(record.rails.iter().map(|r| r.id.clone())),
        ),
        (
            "rails.net",
            duplicate(record.rails.iter().map(|r| r.net.clone())),
        ),
        (
            "components.reference",
            duplicate(record.components.iter().map(|c| c.reference.clone())),
        ),
        (
            "unconnected_pins",
            duplicate(
                record
                    .unconnected_pins
                    .iter()
                    .map(|p| format!("{}.{}", p.reference, p.pin)),
            ),
        ),
        (
            "requirements.id",
            duplicate(record.requirements.iter().map(|r| r.id.clone())),
        ),
    ];
    for (field, found) in checks {
        if let Some(id) = found {
            return Some((field.to_string(), format!("'{id}' appears twice")));
        }
    }
    let numbers = record
        .rails
        .iter()
        .flat_map(|r| [Some(r.volts.abs()), r.source_ma, r.budget_ma])
        .chain(
            record
                .components
                .iter()
                .flat_map(|c| [c.max_volts, c.load_ma]),
        );
    if numbers.flatten().any(|n| n < 0.0) {
        return Some((
            "record".to_string(),
            "ratings and currents cannot be negative".to_string(),
        ));
    }
    None
}

async fn handle_get(args: &Value) -> anyhow::Result<CallToolResult> {
    let schematic = get_path(args, "schematic")?;
    Ok(match load(&schematic)? {
        None => CallToolResult::json(&json!({ "record": null, "record_sha256": null })),
        Some((_, Err(why))) => unusable(&schematic, &why),
        Some((text, Ok(record))) => CallToolResult::json(&json!({
            "record": record,
            "record_sha256": sha256_hex(text.as_bytes()),
            "requirement_subjects": record.requirements.iter()
                .map(|r| (r.id.clone(), subject_sha256(r)))
                .collect::<BTreeMap<_, _>>(),
        })),
    })
}

fn invalid_argument(field: &str, reason: String) -> CallToolResult {
    let message = format!("{field}: {reason}. Nothing was written.");
    CallToolResult::error_kind(
        ToolErrorKind::InvalidArgument {
            field: field.to_string(),
            reason,
        },
        &message,
    )
}

async fn handle_set(args: &Value) -> anyhow::Result<CallToolResult> {
    let schematic = get_path(args, "schematic")?;
    anyhow::ensure!(
        schematic.is_file(),
        "no schematic at {}",
        schematic.display()
    );
    let record: Record = match serde_json::from_value(args["record"].clone()) {
        Ok(record) => record,
        Err(e) => return Ok(invalid_argument("record", e.to_string())),
    };
    if let Some((field, reason)) = invalid(&record) {
        return Ok(invalid_argument(&field, reason));
    }
    let text = format!("{}\n", serde_json::to_string_pretty(&record)?);
    let current = load(&schematic)?.map(|(text, _)| text);
    let current_sha = current.as_ref().map(|t| sha256_hex(t.as_bytes()));
    let expected = args["expected_sha256"].as_str();
    if expected != current_sha.as_deref() {
        let message = format!(
            "The record on disk is not the one that was read (current sha256: {}). Read it again. \
             Nothing was written.",
            current_sha.as_deref().unwrap_or("no record")
        );
        return Ok(CallToolResult::error_kind(
            ToolErrorKind::Conflict {
                paths: vec![record_path(&schematic).display().to_string()],
            },
            &message,
        ));
    }
    let changed = current.as_deref() != Some(text.as_str());
    let dry_run = args["dry_run"].as_bool().unwrap_or(false);
    if changed && !dry_run {
        let path = record_path(&schematic);
        std::fs::create_dir_all(path.parent().context("record path has no parent")?)?;
        match &current {
            Some(before) => write_atomic_if_unchanged(&path, before, &text)?,
            None => write_new_atomic(&path, &text)?,
        }
    }
    Ok(CallToolResult::json(&json!({
        "changed": changed,
        "written": changed && !dry_run,
        "record_sha256": sha256_hex(text.as_bytes()),
    })))
}

/// What the checks need from KiCad's `kicadsexpr` netlist.
#[derive(Debug, Default)]
pub(crate) struct Netlist {
    components: BTreeSet<String>,
    /// (reference, pin) → (net name, pin is unconnected or marked no-connect)
    pins: BTreeMap<(String, String), (String, bool)>,
    nets: BTreeSet<String>,
}

pub(crate) fn parse_netlist(text: &str) -> anyhow::Result<Netlist> {
    let tree = parse_sexp(text).context("cannot parse the netlist")?;
    anyhow::ensure!(tree.head() == Some("export"), "not a KiCad netlist");
    let mut netlist = Netlist::default();
    let entries = |tag: &str, item: &str| -> Vec<SexpNode> {
        tree.find(tag)
            .map(|n| n.find_all(item).into_iter().cloned().collect())
            .unwrap_or_default()
    };
    for comp in entries("components", "comp") {
        if let Some(reference) = comp.find_str("ref") {
            netlist.components.insert(reference.to_string());
        }
    }
    for net in entries("nets", "net") {
        let name = net
            .find_str("name")
            .context("a net has no name")?
            .to_string();
        let nodes = net.find_all("node");
        for node in &nodes {
            let (Some(reference), Some(pin)) = (node.find_str("ref"), node.find_str("pin")) else {
                continue;
            };
            let open = node
                .find_str("pintype")
                .is_some_and(|t| t.contains("no_connect"))
                || (nodes.len() == 1 && name.starts_with("unconnected-"));
            netlist.pins.insert(
                (reference.to_string(), pin.to_string()),
                (name.clone(), open),
            );
        }
        netlist.nets.insert(name);
    }
    Ok(netlist)
}

/// Netlist net names carry a leading `/` for sheet-local nets; a record may
/// name them either way.
fn same_net(netlist_name: &str, wanted: &str) -> bool {
    netlist_name == wanted || netlist_name.strip_prefix('/') == Some(wanted)
}

struct Findings {
    list: Vec<Value>,
    failed: bool,
    incomplete: bool,
}

impl Findings {
    fn fail(&mut self, kind: &str, target: &str, detail: String) {
        self.failed = true;
        self.list
            .push(json!({ "kind": kind, "severity": "error", "target": target, "detail": detail }));
    }

    fn incomplete(&mut self, kind: &str, target: &str, detail: String) {
        self.incomplete = true;
        self.list.push(
            json!({ "kind": kind, "severity": "incomplete", "target": target, "detail": detail }),
        );
    }
}

/// The verdict (`PASS`, `FAIL`, `INCOMPLETE`) with the findings behind it.
pub(crate) fn evaluate(record: &Record, netlist: &Netlist, project: &Path) -> Value {
    let mut f = Findings {
        list: Vec::new(),
        failed: false,
        incomplete: false,
    };

    for rail in &record.rails {
        let on_rail: BTreeSet<&str> = netlist
            .pins
            .iter()
            .filter(|(_, (net, _))| same_net(net, &rail.net))
            .map(|((reference, _), _)| reference.as_str())
            .collect();
        if !netlist.nets.iter().any(|n| same_net(n, &rail.net)) {
            f.fail(
                "dangling_target",
                &rail.id,
                format!("the design has no net '{}'", rail.net),
            );
            continue;
        }
        match (rail.budget_ma, rail.source_ma) {
            (None, _) => f.incomplete(
                "unbudgeted_rail",
                &rail.id,
                "the rail has no current budget".to_string(),
            ),
            (Some(budget), Some(source)) if budget > source => f.fail(
                "unbudgeted_rail",
                &rail.id,
                format!("budget {budget} mA exceeds the source's {source} mA"),
            ),
            _ => {}
        }
        let mut load = 0.0;
        for component in &record.components {
            if !on_rail.contains(component.reference.as_str()) {
                continue;
            }
            load += component.load_ma.unwrap_or(0.0);
            if let Some(max) = component.max_volts {
                if max < rail.volts.abs() {
                    f.fail(
                        "limit_violated",
                        &component.reference,
                        format!(
                            "rated {max} V on the {} V rail '{}' (margin {} V)",
                            rail.volts,
                            rail.id,
                            max - rail.volts.abs()
                        ),
                    );
                }
            }
        }
        if let Some(budget) = rail.budget_ma {
            if load > budget {
                f.fail(
                    "limit_violated",
                    &rail.id,
                    format!("recorded loads draw {load} mA against a budget of {budget} mA"),
                );
            }
        }
    }

    for component in &record.components {
        if !netlist.components.contains(&component.reference) {
            f.fail(
                "dangling_target",
                &component.reference,
                "the design has no such reference".to_string(),
            );
        }
    }

    let disposed: HashSet<(&str, &str)> = record
        .unconnected_pins
        .iter()
        .map(|p| (p.reference.as_str(), p.pin.as_str()))
        .collect();
    for pin in &record.unconnected_pins {
        if !netlist
            .pins
            .contains_key(&(pin.reference.clone(), pin.pin.clone()))
        {
            f.fail(
                "dangling_target",
                &format!("{}.{}", pin.reference, pin.pin),
                "the design has no such pin".to_string(),
            );
        }
    }
    for ((reference, pin), (_, open)) in &netlist.pins {
        if *open && !disposed.contains(&(reference.as_str(), pin.as_str())) {
            f.incomplete(
                "unclassified_pin",
                &format!("{reference}.{pin}"),
                "unconnected pin with no recorded disposition".to_string(),
            );
        }
    }

    let mut verdicts = Vec::new();
    for requirement in &record.requirements {
        let sha = subject_sha256(requirement);
        for subject in &requirement.subjects {
            if !netlist.components.contains(subject)
                && !netlist.nets.iter().any(|n| same_net(n, subject))
            {
                f.fail(
                    "dangling_target",
                    &requirement.id,
                    format!("'{subject}' is neither a reference nor a net"),
                );
            }
        }
        let stale = match &requirement.evidence {
            None => None,
            Some(evidence) if evidence.subject_sha256 != sha => {
                Some("the requirement changed since it was concluded".to_string())
            }
            Some(evidence) => evidence.files.iter().find_map(|file| {
                match std::fs::read(project.join(&file.path)) {
                    Ok(bytes) if sha256_hex(&bytes) == file.sha256 => None,
                    Ok(_) => Some(format!("'{}' changed since it was reviewed", file.path)),
                    Err(_) => Some(format!("'{}' cannot be read", file.path)),
                }
            }),
        };
        let current = match (requirement.verdict, &requirement.evidence, stale) {
            (_, _, Some(why)) => {
                f.incomplete("stale_conclusion", &requirement.id, why);
                "stale"
            }
            (Some(Verdict::Fail), _, _) => {
                f.fail(
                    "limit_violated",
                    &requirement.id,
                    requirement.statement.clone(),
                );
                "fail"
            }
            (Some(Verdict::Pass), Some(_), _) => "pass",
            _ => {
                f.incomplete(
                    "unresolved_requirement",
                    &requirement.id,
                    "no conclusion backed by evidence".to_string(),
                );
                "unresolved"
            }
        };
        verdicts.push(json!({
            "id": requirement.id, "verdict": current, "subject_sha256": sha,
        }));
    }

    let status = if f.failed {
        "FAIL"
    } else if f.incomplete {
        "INCOMPLETE"
    } else {
        "PASS"
    };
    json!({ "status": status, "findings": f.list, "requirements": verdicts })
}

/// Run the whole check: the envelope `check_design_requirements` returns, or
/// `None` when the project has no record.
pub(crate) async fn check(
    ctx: &ToolContext,
    schematic: &Path,
) -> anyhow::Result<Option<Result<Value, String>>> {
    let record = match load(schematic)? {
        None => return Ok(None),
        Some((_, Err(why))) => return Ok(Some(Err(why))),
        Some((_, Ok(record))) => record,
    };
    let scratch = tempfile::tempdir()?;
    let output = scratch.path().join("design.net");
    crate::tools::cli::export_netlist(&ctx.config.kicad_cli, schematic, &output, "kicadsexpr")
        .await?;
    let netlist = parse_netlist(&std::fs::read_to_string(&output)?)?;
    Ok(Some(Ok(evaluate(
        &record,
        &netlist,
        project_dir(schematic),
    ))))
}

async fn handle_check(args: &Value, ctx: &ToolContext) -> anyhow::Result<CallToolResult> {
    let schematic = get_path(args, "schematic")?;
    Ok(match check(ctx, &schematic).await? {
        None => CallToolResult::json(&json!({
            "status": "INCOMPLETE",
            "findings": [],
            "reason": "no requirements record",
        })),
        Some(Err(why)) => unusable(&schematic, &why),
        Some(Ok(result)) => CallToolResult::json(&result),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const NETLIST: &str = r#"(export (version "E")
  (components (comp (ref "U1")) (comp (ref "C1")))
  (nets
    (net (code "1") (name "+5V")
      (node (ref "U1") (pin "1") (pintype "power_in"))
      (node (ref "C1") (pin "1") (pintype "passive")))
    (net (code "2") (name "unconnected-(U1-NC-Pad3)")
      (node (ref "U1") (pin "3") (pintype "passive+no_connect")))))"#;

    fn run(record: Value) -> Value {
        let record: Record = serde_json::from_value(record).unwrap();
        evaluate(&record, &parse_netlist(NETLIST).unwrap(), Path::new("."))
    }

    fn kinds(result: &Value) -> Vec<&str> {
        result["findings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["kind"].as_str().unwrap())
            .collect()
    }

    #[test]
    fn a_complete_record_passes() {
        let result = run(json!({
            "rails": [{ "id": "5v", "net": "+5V", "volts": 5.0, "budget_ma": 100.0 }],
            "components": [{ "reference": "C1", "max_volts": 16.0 }],
            "unconnected_pins": [{ "reference": "U1", "pin": "3", "disposition": "NC per datasheet" }],
        }));
        assert_eq!(result["status"], "PASS", "{result}");
    }

    #[test]
    fn an_under_rated_part_and_a_missing_reference_fail() {
        let result = run(json!({
            "rails": [{ "id": "5v", "net": "+5V", "volts": 5.0, "budget_ma": 10.0 }],
            "components": [
                { "reference": "C1", "max_volts": 4.0, "load_ma": 20.0 },
                { "reference": "R9" }
            ],
        }));
        assert_eq!(result["status"], "FAIL");
        assert_eq!(
            kinds(&result),
            [
                "limit_violated",
                "limit_violated",
                "dangling_target",
                "unclassified_pin"
            ]
        );
    }

    #[test]
    fn a_verdict_without_current_evidence_is_not_a_pass() {
        let base =
            json!({ "id": "r1", "statement": "decoupled", "subjects": ["C1"], "verdict": "pass" });
        let disposed = json!([{ "reference": "U1", "pin": "3", "disposition": "NC" }]);
        let without = run(json!({ "requirements": [base], "unconnected_pins": disposed }));
        assert_eq!(kinds(&without), ["unresolved_requirement"]);

        let mut stale = base.clone();
        stale["evidence"] = json!({ "subject_sha256": "old" });
        let stale = run(json!({ "requirements": [stale], "unconnected_pins": disposed }));
        assert_eq!(kinds(&stale), ["stale_conclusion"]);

        let sha = without["requirements"][0]["subject_sha256"].clone();
        let mut current = base.clone();
        current["evidence"] = json!({ "subject_sha256": sha });
        let current = run(json!({ "requirements": [current], "unconnected_pins": disposed }));
        assert_eq!(current["status"], "PASS", "{current}");
    }

    #[tokio::test]
    async fn set_refuses_a_stale_hash_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let schematic = dir.path().join("a.kicad_sch");
        std::fs::write(&schematic, "(kicad_sch)").unwrap();
        let args = json!({ "schematic": schematic.to_str().unwrap(), "record": {} });
        let created = handle_set(&args).await.unwrap();
        assert!(!created.is_error);
        let again = handle_set(&args).await.unwrap();
        assert_eq!(
            crate::mcp::error::extract_error_kind(&again).as_deref(),
            Some("conflict")
        );
        assert!(load(&schematic).unwrap().unwrap().1.is_ok());
    }
}

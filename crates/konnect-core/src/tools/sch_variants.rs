//! `list_variants`: KiCad 10 design variants, read from the saved files.
//! Registered in the `sch_analysis` toolset.
//!
//! Variant names are registered in the `.kicad_pro` `"variants"` array; the
//! overrides live in each symbol's instance path as
//! `(variant (name "X") (dnp yes) (field (name "Value") (value "22k")))`.
//! See `konnect-sexp/tests/fixtures/variants/README.md`.

use crate::mcp::protocol::CallToolResult;
use crate::tool;
use crate::tools::{get_path, ToolDef};
use anyhow::Context;
use konnect_sexp::{parse_sexp, SexpNode};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

pub fn tools() -> Vec<ToolDef> {
    vec![tool!(
        "list_variants",
        "List a saved schematic's KiCad 10 design variants and, when one is named, resolve every \
         component for it (value, footprint, DNP, in-BOM, on-board and what the variant \
         overrides). Read-only, from the saved files, following sub-sheets.",
        json!({
            "type": "object",
            "properties": {
                "schematic": { "type": "string", "description": "Root .kicad_sch" },
                "variant":   { "type": "string", "description": "Variant to resolve; omit to only list names" }
            },
            "required": ["schematic"]
        }),
        |args, _ctx| async move { handle_list_variants(args).await }
    )]
}

/// One variant clause on one placement.
#[derive(Debug, Default, Clone)]
struct Override {
    dnp: Option<bool>,
    fields: BTreeMap<String, String>,
    /// Clause tokens whose effect is not verified (e.g. `in_bom`).
    unverified: Vec<String>,
}

#[derive(Debug)]
struct Placement {
    reference: String,
    fields: BTreeMap<String, String>,
    dnp: bool,
    in_bom: bool,
    on_board: bool,
    variants: BTreeMap<String, Override>,
}

fn flag(node: &SexpNode, tag: &str, default: bool) -> bool {
    node.find_str(tag).map_or(default, |v| v == "yes")
}

pub(crate) fn properties(node: &SexpNode) -> BTreeMap<String, String> {
    node.find_all("property")
        .into_iter()
        .filter_map(|p| {
            Some((
                p.get(1)?.as_str()?.to_string(),
                p.get(2)?.as_str()?.to_string(),
            ))
        })
        .collect()
}

fn parse_override(node: &SexpNode) -> Option<(String, Override)> {
    let name = node.find_str("name")?.to_string();
    let mut over = Override::default();
    for child in node.children()?.iter().skip(1) {
        match child.head() {
            Some("name") => {}
            Some("dnp") => over.dnp = child.get(1).and_then(SexpNode::as_str).map(|v| v == "yes"),
            Some("field") => {
                if let (Some(key), Some(value)) = (child.find_str("name"), child.find_str("value"))
                {
                    over.fields.insert(key.to_string(), value.to_string());
                }
            }
            Some(other) => over.unverified.push(other.to_string()),
            None => {}
        }
    }
    Some((name, over))
}

struct Walk {
    placements: Vec<Placement>,
    files: BTreeSet<PathBuf>,
}

/// Read one sheet at one hierarchical path, then its children.
fn walk_sheet(
    file: &Path,
    sheet_path: Option<String>,
    ancestors: &mut Vec<PathBuf>,
    out: &mut Walk,
) -> anyhow::Result<()> {
    let text = std::fs::read_to_string(file)
        .with_context(|| format!("cannot read sheet {}", file.display()))?;
    let tree = parse_sexp(&text).with_context(|| format!("cannot parse {}", file.display()))?;
    anyhow::ensure!(
        tree.head() == Some("kicad_sch"),
        "{} is not a KiCad schematic",
        file.display()
    );
    out.files.insert(file.to_path_buf());
    let here = match sheet_path {
        Some(path) => path,
        None => format!(
            "/{}",
            tree.find_str("uuid").context("root sheet has no uuid")?
        ),
    };

    for symbol in tree.find_all("symbol") {
        let Some(instances) = symbol.find("instances") else {
            continue;
        };
        let instance = instances
            .find_all("project")
            .into_iter()
            .flat_map(|project| project.find_all("path"))
            .find(|path| path.get(1).and_then(SexpNode::as_str) == Some(here.as_str()));
        let Some(instance) = instance else {
            continue;
        };
        let Some(reference) = instance.find_str("reference") else {
            continue;
        };
        // Power symbols and flags are not components.
        if reference.starts_with('#') {
            continue;
        }
        out.placements.push(Placement {
            reference: reference.to_string(),
            fields: properties(symbol),
            dnp: flag(symbol, "dnp", false),
            in_bom: flag(symbol, "in_bom", true),
            on_board: flag(symbol, "on_board", true),
            variants: instance
                .find_all("variant")
                .into_iter()
                .filter_map(parse_override)
                .collect(),
        });
    }

    ancestors.push(file.to_path_buf());
    for sheet in tree.find_all("sheet") {
        let props = properties(sheet);
        let child = props
            .get("Sheetfile")
            .or_else(|| props.get("Sheet file"))
            .with_context(|| format!("a sheet in {} names no file", file.display()))?;
        let child = file.parent().unwrap_or(Path::new(".")).join(child);
        anyhow::ensure!(
            !ancestors.contains(&child),
            "sheet {} includes itself",
            child.display()
        );
        let uuid = sheet.find_str("uuid").context("sheet has no uuid")?;
        walk_sheet(&child, Some(format!("{here}/{uuid}")), ancestors, out)?;
    }
    ancestors.pop();
    Ok(())
}

/// Names registered in the project file; `None` when there is no project file.
fn registered(schematic: &Path) -> anyhow::Result<Option<Vec<String>>> {
    let pro = schematic.with_extension("kicad_pro");
    if !pro.exists() {
        return Ok(None);
    }
    let settings: Value = serde_json::from_str(&std::fs::read_to_string(&pro)?)
        .with_context(|| format!("{} is not valid JSON", pro.display()))?;
    Ok(Some(
        settings["variants"]
            .as_array()
            .map(|names| {
                names
                    .iter()
                    .filter_map(|n| n.as_str().or_else(|| n["name"].as_str()))
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default(),
    ))
}

fn report(schematic: &Path, wanted: Option<&str>) -> anyhow::Result<Result<Value, String>> {
    let mut walk = Walk {
        placements: Vec::new(),
        files: BTreeSet::new(),
    };
    walk_sheet(schematic, None, &mut Vec::new(), &mut walk)?;
    let registry = registered(schematic)?;

    let used: BTreeSet<&str> = walk
        .placements
        .iter()
        .flat_map(|p| p.variants.keys().map(String::as_str))
        .collect();
    let known: BTreeSet<&str> = registry
        .iter()
        .flatten()
        .map(String::as_str)
        .chain(used.iter().copied())
        .collect();

    let mut diagnostics = Vec::new();
    if registry.is_none() {
        diagnostics.push(json!({ "kind": "no_project_file" }));
    }
    let listed: BTreeSet<&str> = registry.iter().flatten().map(String::as_str).collect();
    for name in used.difference(&listed) {
        diagnostics.push(json!({ "kind": "unregistered", "variant": name }));
    }
    for name in listed.difference(&used) {
        diagnostics.push(json!({ "kind": "orphaned", "variant": name }));
    }

    let mut result = json!({
        "variants": known,
        "sheets_read": walk.files.len(),
    });

    if let Some(wanted) = wanted {
        if !known.contains(wanted) {
            return Ok(Err(format!(
                "No variant named '{wanted}'. Known variants: {known:?}"
            )));
        }
        // A multi-unit part is one component: merge its units and report any
        // disagreement between them.
        let mut components: BTreeMap<&str, Value> = BTreeMap::new();
        for placement in &walk.placements {
            let over = placement.variants.get(wanted).cloned().unwrap_or_default();
            let mut fields = placement.fields.clone();
            fields.remove("Reference");
            fields.extend(over.fields.clone());
            let component = json!({
                "reference": placement.reference,
                "value": fields.get("Value"),
                "footprint": fields.get("Footprint"),
                "fields": fields,
                "dnp": over.dnp.unwrap_or(placement.dnp),
                "in_bom": placement.in_bom,
                "on_board": placement.on_board,
                "overrides": {
                    "dnp": over.dnp,
                    "fields": over.fields,
                },
            });
            for token in &over.unverified {
                diagnostics.push(json!({
                    "kind": "unverified",
                    "variant": wanted,
                    "reference": placement.reference,
                    "token": token,
                }));
            }
            if let Some(previous) = components.insert(&placement.reference, component.clone()) {
                if previous != component {
                    diagnostics.push(json!({
                        "kind": "inconsistent",
                        "variant": wanted,
                        "reference": placement.reference,
                    }));
                }
            }
        }
        result["variant"] = json!(wanted);
        result["components"] = json!(components.into_values().collect::<Vec<_>>());
    }
    result["diagnostics"] = json!(diagnostics);
    Ok(Ok(result))
}

async fn handle_list_variants(args: &Value) -> anyhow::Result<CallToolResult> {
    let schematic = get_path(args, "schematic")?;
    let wanted = args["variant"].as_str();
    Ok(match report(&schematic, wanted)? {
        Ok(value) => CallToolResult::json(&value),
        Err(message) => CallToolResult::error(message),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../konnect-sexp/tests/fixtures/variants/ecc83-pp.kicad_sch")
    }

    fn component<'a>(report: &'a Value, reference: &str) -> &'a Value {
        report["components"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["reference"] == reference)
            .unwrap()
    }

    #[test]
    fn names_are_listed_without_resolving() {
        let report = report(&fixture(), None).unwrap().unwrap();
        assert_eq!(report["variants"], json!(["Lite"]));
        assert!(report.get("components").is_none());
    }

    /// Matches `bom_lite.golden.csv`, which kicad-cli produced.
    #[test]
    fn the_lite_variant_matches_kicad_clis_bom() {
        let report = report(&fixture(), Some("Lite")).unwrap().unwrap();
        let r1 = component(&report, "R1");
        assert_eq!(r1["value"], "22k");
        assert_eq!(r1["dnp"], true);
        assert_eq!(component(&report, "R2")["dnp"], false);
    }

    #[test]
    fn an_unknown_variant_is_refused() {
        assert!(report(&fixture(), Some("Nope")).unwrap().is_err());
    }
}

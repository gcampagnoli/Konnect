//! `datasheet_fetch`, `part_ground` and `part_import`.

use super::{checkpoint, engine, enter, gates, record, refuse, reply, Project};
use crate::mcp::protocol::CallToolResult;
use crate::tools::requirements::sha256_hex;
use crate::tools::ToolContext;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const DOWNLOAD_SWITCH: &str = "KONNECT_ALLOW_DATASHEET_DOWNLOAD";
const MAX_PDF_BYTES: usize = 40 * 1024 * 1024;

fn datasheets(project: &Project) -> PathBuf {
    project.dir.join(".konnect").join("datasheets")
}

fn saved(project: &Project) -> Vec<PathBuf> {
    std::fs::read_dir(datasheets(project))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .collect()
}

async fn download(url: &str) -> anyhow::Result<Vec<u8>> {
    if !url.starts_with("https://") {
        anyhow::bail!("only https URLs are downloaded");
    }
    let client = reqwest::Client::builder()
        .https_only(true)
        .timeout(std::time::Duration::from_secs(60))
        .build()?;
    let mut response = client.get(url).send().await?.error_for_status()?;
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if bytes.len() + chunk.len() > MAX_PDF_BYTES {
            anyhow::bail!("larger than {MAX_PDF_BYTES} bytes");
        }
        bytes.extend_from_slice(&chunk);
    }
    if !bytes.starts_with(b"%PDF") {
        anyhow::bail!("the server did not send a PDF");
    }
    Ok(bytes)
}

pub async fn handle_datasheet_fetch(
    args: Value,
    ctx: Arc<ToolContext>,
) -> anyhow::Result<CallToolResult> {
    let (project, _) = match enter(&ctx, "datasheet_fetch") {
        Ok(entered) => entered,
        Err(refusal) => return Ok(refusal),
    };
    let mut body = json!({ "saved": saved(&project) });
    if let Some(reference) = args["reference"].as_str() {
        let call = json!({ "reference": reference });
        body["component"] = engine::call(&ctx, "get_schematic_component", call, &project)
            .await
            .body;
    }
    let mut lookup = json!({});
    for key in ["mpn", "lcsc_id"] {
        if args[key].is_string() {
            lookup[key] = args[key].clone();
        }
    }
    if lookup != json!({}) {
        body["catalog"] = engine::call(&ctx, "get_datasheet_url", lookup, &project)
            .await
            .body;
    }
    if args["download"] == true {
        // The user's switch, not an argument: the assistant cannot turn it on.
        if std::env::var(DOWNLOAD_SWITCH).as_deref() != Ok("1") {
            return Ok(refuse(
                "datasheet_fetch",
                format!("downloading is off; the user can set {DOWNLOAD_SWITCH}=1 for the server"),
            ));
        }
        let Some(url) = args["url"].as_str() else {
            return Ok(refuse("datasheet_fetch", "download needs url".into()));
        };
        let bytes = match download(url).await {
            Ok(bytes) => bytes,
            Err(e) => return Ok(refuse("datasheet_fetch", format!("{url}: {e:#}"))),
        };
        std::fs::create_dir_all(datasheets(&project))?;
        let path = datasheets(&project).join(format!("{}.pdf", &sha256_hex(&bytes)[..16]));
        std::fs::write(&path, &bytes)?;
        body["downloaded"] = json!({ "path": path, "bytes": bytes.len(), "url": url });
        body["note"] = json!("Read the file yourself, then record what it says with part_ground.");
    }
    Ok(CallToolResult::json(&body))
}

pub fn ground_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "mpn": { "type": "string", "description": "Manufacturer part number" },
            "datasheet": { "type": "string", "description": "The PDF these values were read from, inside the project folder" },
            "reference": { "type": "string", "description": "Placed component to compare pin numbers with" },
            "pins": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "number": { "type": "string" },
                        "name": { "type": "string" },
                        "page": { "type": "integer", "minimum": 1 }
                    },
                    "required": ["number", "name", "page"]
                }
            },
            "ratings": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "name": { "type": "string" },
                        "min": { "type": "number" },
                        "max": { "type": "number" },
                        "unit": { "type": "string" },
                        "page": { "type": "integer", "minimum": 1 }
                    },
                    "required": ["name", "unit", "page"]
                }
            }
        },
        "required": ["mpn", "datasheet"]
    })
}

/// A part number as a file name.
fn file_stem(mpn: &str) -> String {
    let stem: String = mpn
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(80)
        .collect();
    format!("{stem}-{}", &sha256_hex(mpn.as_bytes())[..6])
}

fn compare_pins(recorded: &[Value], placed: &[Value]) -> Value {
    let numbers = |list: &[Value]| -> std::collections::BTreeSet<String> {
        list.iter()
            .filter_map(|p| p["number"].as_str().map(str::to_string))
            .collect()
    };
    let (datasheet, symbol) = (numbers(recorded), numbers(placed));
    json!({
        "match": datasheet == symbol,
        "only_in_datasheet": datasheet.difference(&symbol).collect::<Vec<_>>(),
        "only_in_symbol": symbol.difference(&datasheet).collect::<Vec<_>>(),
    })
}

pub async fn handle_part_ground(
    args: Value,
    ctx: Arc<ToolContext>,
) -> anyhow::Result<CallToolResult> {
    let (project, _) = match enter(&ctx, "part_ground") {
        Ok(entered) => entered,
        Err(refusal) => return Ok(refusal),
    };
    let datasheet = args["datasheet"].as_str().unwrap_or_default();
    if !engine::inside(&project.dir, datasheet) {
        return Ok(refuse(
            "part_ground",
            "the datasheet must be inside the project folder".into(),
        ));
    }
    let bytes = match std::fs::read(project.dir.join(datasheet)) {
        Ok(bytes) => bytes,
        Err(e) => return Ok(refuse("part_ground", format!("{datasheet}: {e}"))),
    };
    let pins = args["pins"].as_array().cloned().unwrap_or_default();
    let ratings = args["ratings"].as_array().cloned().unwrap_or_default();
    if pins.is_empty() && ratings.is_empty() {
        return Ok(refuse(
            "part_ground",
            "give pins or ratings to record".into(),
        ));
    }
    let mpn = args["mpn"].as_str().unwrap_or_default();
    let mut comparison = Value::Null;
    if let Some(reference) = args["reference"].as_str() {
        let components = match gates::all_components(&ctx, &project).await {
            Ok(components) => components,
            Err(why) => {
                return Ok(refuse(
                    "part_ground",
                    format!("cannot read the schematic: {why}"),
                ))
            }
        };
        // A multi-unit part is listed once per placed unit.
        let units: Vec<_> = components
            .iter()
            .filter(|c| c["reference"] == reference)
            .collect();
        let placed: Vec<Value> = units
            .iter()
            .filter_map(|c| c["pins"].as_array())
            .flatten()
            .cloned()
            .collect();
        comparison = if units.is_empty() {
            json!({ "match": false, "error": format!("no component {reference} in the schematic") })
        } else if pins.is_empty() {
            Value::Null
        } else {
            compare_pins(&pins, &placed)
        };
    }
    let record_body = json!({
        "mpn": mpn,
        "datasheet": { "path": datasheet, "sha256": sha256_hex(&bytes) },
        "reference": args["reference"],
        "pins": pins,
        "ratings": ratings,
        "symbol_comparison": comparison,
    });
    checkpoint::create(&project.dir, "part_ground", "schematic")?;
    let dir = project.dir.join(".konnect").join("parts");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{}.json", file_stem(mpn)));
    std::fs::write(&path, serde_json::to_vec_pretty(&record_body)?)?;
    record(&project, json!({ "event": "part_ground", "mpn": mpn }))?;
    Ok(CallToolResult::json(
        &json!({ "recorded": path, "symbol_comparison": comparison }),
    ))
}

pub fn import_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "library": { "type": "string", "description": "Nickname for the project library" },
            "symbol": { "type": "string", "description": "Downloaded .kicad_sym" },
            "footprint": { "type": "string", "description": "Downloaded .kicad_mod" },
            "model": { "type": "string", "description": "Downloaded .step, .stp or .wrl" }
        },
        "required": ["library"]
    })
}

/// Where each given file goes, or why the import cannot start.
fn plan_import(
    dir: &Path,
    library: &str,
    args: &Value,
) -> Result<Vec<(&'static str, PathBuf, PathBuf)>, String> {
    if library.is_empty()
        || !library
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err("library must be letters, digits, '-' or '_'".into());
    }
    let lib = dir.join("lib");
    let mut plan = Vec::new();
    for (key, extensions) in [
        ("symbol", &["kicad_sym"][..]),
        ("footprint", &["kicad_mod"][..]),
        ("model", &["step", "stp", "wrl"][..]),
    ] {
        let Some(source) = args[key].as_str() else {
            continue;
        };
        let source = PathBuf::from(source);
        let extension = source
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();
        if !extensions.contains(&extension.as_str()) || !source.is_file() {
            return Err(format!(
                "{key}: expected an existing .{} file",
                extensions.join("/.")
            ));
        }
        let name = source
            .file_name()
            .ok_or_else(|| format!("{key}: no file name"))?;
        let target = match key {
            "symbol" => lib.join(format!("{library}.kicad_sym")),
            "footprint" => lib.join(format!("{library}.pretty")).join(name),
            _ => lib.join(format!("{library}.3dshapes")).join(name),
        };
        if target.exists() {
            return Err(format!("{} already exists", target.display()));
        }
        plan.push((key, source, target));
    }
    if plan.is_empty() {
        return Err("give a symbol, footprint or model".into());
    }
    Ok(plan)
}

pub async fn handle_part_import(
    args: Value,
    ctx: Arc<ToolContext>,
) -> anyhow::Result<CallToolResult> {
    let (project, state) = match enter(&ctx, "part_import") {
        Ok(entered) => entered,
        Err(refusal) => return Ok(refusal),
    };
    let library = args["library"].as_str().unwrap_or_default();
    let plan = match plan_import(&project.dir, library, &args) {
        Ok(plan) => plan,
        Err(why) => return Ok(refuse("part_import", why)),
    };
    let saved = checkpoint::create(&project.dir, "part_import", state.phase.name())?;
    let mut steps = Vec::new();
    let mut failed = false;
    for (key, source, target) in plan {
        std::fs::create_dir_all(target.parent().unwrap_or(&project.dir))?;
        std::fs::copy(&source, &target)?;
        let mut step = json!({ "copied": target });
        let register = match key {
            "symbol" => Some(("register_symbol_library", target.clone())),
            "footprint" => target
                .parent()
                .map(|p| ("register_footprint_library", p.to_path_buf())),
            _ => None,
        };
        if let Some((op, library_path)) = register {
            let call =
                json!({ "library_path": library_path, "nickname": library, "scope": "project" });
            let outcome = engine::call(&ctx, op, call, &project).await;
            failed |= outcome.is_error;
            step["registration"] = outcome.body;
        }
        steps.push(step);
    }
    Ok(reply(
        json!({ "imported": steps, "checkpoint": saved.id }),
        Vec::new(),
        failed,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pin_numbers_are_compared_both_ways() {
        let sheet = [json!({ "number": "1" }), json!({ "number": "2" })];
        let symbol = [json!({ "number": "2" }), json!({ "number": "3" })];
        let out = compare_pins(&sheet, &symbol);
        assert_eq!(out["match"], false);
        assert_eq!(out["only_in_datasheet"], json!(["1"]));
        assert_eq!(out["only_in_symbol"], json!(["3"]));
    }

    #[test]
    fn import_never_replaces_and_keeps_to_the_lib_folder() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("x.kicad_mod");
        std::fs::write(&source, "(footprint)").unwrap();
        let args = json!({ "footprint": source });
        assert!(plan_import(dir.path(), "../up", &args).is_err());
        let plan = plan_import(dir.path(), "vendor", &args).unwrap();
        assert!(plan[0].2.ends_with("lib/vendor.pretty/x.kicad_mod"));
        std::fs::create_dir_all(plan[0].2.parent().unwrap()).unwrap();
        std::fs::write(&plan[0].2, "").unwrap();
        assert!(plan_import(dir.path(), "vendor", &args).is_err());
    }
}

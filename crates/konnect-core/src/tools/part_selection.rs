//! `qualify_part` and `set_part_selection`, on the local JLCPCB catalog.
//! Registered in the `integration` toolset.

use crate::mcp::protocol::CallToolResult;
use crate::tool;
use crate::tools::requirements::sha256_hex;
use crate::tools::{get_path, require_str, ToolContext, ToolDef};
use anyhow::Context;
use konnect_sexp::writer::{kicad_editor_lock_path, write_atomic};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};

pub fn tools() -> Vec<ToolDef> {
    vec![
        tool!(
            "qualify_part",
            "Check candidate LCSC parts against required limits, an exact package and the local \
             JLCPCB catalog's stock at the build quantity. Returns the first that qualifies and \
             why each other one was rejected or could not be checked. Read-only; the electrical \
             facts are the caller's.",
            json!({
                "type": "object",
                "properties": {
                    "package":  { "type": "string", "description": "Exact catalog package, e.g. 0402" },
                    "quantity": { "type": "integer", "minimum": 1, "description": "Parts needed for the build" },
                    "limits": {
                        "type": "object",
                        "additionalProperties": true,
                        "description": "name → {min?, max?}, checked against each candidate's facts"
                    },
                    "candidates": {
                        "type": "array",
                        "minItems": 1,
                        "items": {
                            "type": "object",
                            "properties": {
                                "lcsc":  { "type": "string" },
                                "facts": { "type": "object", "additionalProperties": true }
                            },
                            "required": ["lcsc"]
                        }
                    }
                },
                "required": ["package", "quantity", "candidates"]
            }),
            |args, ctx| async move { handle_qualify(args, ctx).await }
        ),
        tool!(
            "set_part_selection",
            "Write a catalog part's Manufacturer, MPN and LCSC fields into every unit of a placed \
             symbol and record dated sourcing evidence in .konnect/part_evidence.json. Checks \
             stock and package first and writes nothing on failure. Eeschema must not have the \
             schematic open.",
            json!({
                "type": "object",
                "properties": {
                    "schematic": { "type": "string" },
                    "reference": { "type": "string" },
                    "lcsc":      { "type": "string" },
                    "quantity":  { "type": "integer", "minimum": 1, "default": 1 }
                },
                "required": ["schematic", "reference", "lcsc"]
            }),
            |args, ctx| async move { handle_set_selection(args, ctx).await }
        ),
    ]
}

#[derive(Debug, Clone)]
struct CatalogPart {
    lcsc: String,
    mpn: String,
    manufacturer: String,
    package: String,
    stock: i64,
    price: f64,
}

/// Look the parts up; a missing database is an error, a missing part is `None`.
fn lookup(db: &Path, ids: &[String]) -> anyhow::Result<Vec<Option<CatalogPart>>> {
    anyhow::ensure!(
        db.is_file(),
        "no JLCPCB catalog at {}; run download_jlcpcb_database first",
        db.display()
    );
    let conn =
        rusqlite::Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut statement = conn.prepare(
        "SELECT LCSC, MFR_Part, Manufacturer, Package, Stock, Price \
         FROM components WHERE LCSC = ?1 LIMIT 1",
    )?;
    ids.iter()
        .map(|id| {
            let mut rows = statement.query([id])?;
            let Some(row) = rows.next()? else {
                return Ok(None);
            };
            Ok(Some(CatalogPart {
                lcsc: row.get(0)?,
                mpn: row.get(1)?,
                manufacturer: row.get(2)?,
                package: row.get(3)?,
                stock: row.get(4)?,
                price: row.get(5)?,
            }))
        })
        .collect()
}

fn database(ctx: &ToolContext) -> PathBuf {
    crate::tools::integration::resolve_db_path(&json!({}), ctx)
}

/// Why a candidate fails (`rejected`) or cannot be judged (`unchecked`).
fn judge(
    limits: &Map<String, Value>,
    facts: &Value,
    part: &CatalogPart,
    package: &str,
    quantity: i64,
) -> (Vec<String>, Vec<String>) {
    let mut rejected = Vec::new();
    let mut unchecked = Vec::new();
    if !part.package.eq_ignore_ascii_case(package) {
        rejected.push(format!("package is '{}', not '{package}'", part.package));
    }
    if part.stock < quantity {
        rejected.push(format!("stock {} below the {quantity} needed", part.stock));
    }
    for (name, limit) in limits {
        let (min, max) = (limit["min"].as_f64(), limit["max"].as_f64());
        if min.is_none() && max.is_none() {
            unchecked.push(format!("limit '{name}' has neither min nor max"));
            continue;
        }
        let Some(value) = facts[name].as_f64() else {
            unchecked.push(format!("no numeric fact '{name}'"));
            continue;
        };
        if min.is_some_and(|min| value < min) {
            rejected.push(format!("{name} {value} is below the minimum"));
        }
        if max.is_some_and(|max| value > max) {
            rejected.push(format!("{name} {value} is above the maximum"));
        }
    }
    (rejected, unchecked)
}

async fn handle_qualify(args: &Value, ctx: &ToolContext) -> anyhow::Result<CallToolResult> {
    let package = match require_str(args, "package") {
        Ok(v) => v.to_string(),
        Err(e) => return Ok(e),
    };
    let quantity = args["quantity"].as_i64().context("quantity is required")?;
    let candidates = args["candidates"]
        .as_array()
        .context("candidates is required")?;
    let ids: Vec<String> = candidates
        .iter()
        .map(|c| c["lcsc"].as_str().unwrap_or_default().to_string())
        .collect();
    let parts = lookup(&database(ctx), &ids)?;
    let limits = args["limits"].as_object().cloned().unwrap_or_default();

    let mut qualified = Value::Null;
    let mut others = Vec::new();
    for ((candidate, part), id) in candidates.iter().zip(parts).zip(&ids) {
        let Some(part) = part else {
            others.push(json!({ "lcsc": id, "unchecked": ["not in the local catalog"] }));
            continue;
        };
        let (rejected, unchecked) = judge(&limits, &candidate["facts"], &part, &package, quantity);
        if rejected.is_empty() && unchecked.is_empty() && qualified.is_null() {
            qualified = json!({
                "lcsc": part.lcsc, "mpn": part.mpn, "manufacturer": part.manufacturer,
                "package": part.package, "stock": part.stock, "price": part.price,
            });
        } else {
            others.push(json!({ "lcsc": id, "rejected": rejected, "unchecked": unchecked }));
        }
    }
    Ok(CallToolResult::json(
        &json!({ "qualified": qualified, "others": others }),
    ))
}

async fn handle_set_selection(args: &Value, ctx: &ToolContext) -> anyhow::Result<CallToolResult> {
    let schematic = get_path(args, "schematic")?;
    let reference = match require_str(args, "reference") {
        Ok(v) => v.to_string(),
        Err(e) => return Ok(e),
    };
    let lcsc = match require_str(args, "lcsc") {
        Ok(v) => v.to_string(),
        Err(e) => return Ok(e),
    };
    let quantity = args["quantity"].as_i64().unwrap_or(1);

    let Some(part) = lookup(&database(ctx), std::slice::from_ref(&lcsc))?.remove(0) else {
        return Ok(CallToolResult::error(format!(
            "{lcsc} is not in the local catalog. Nothing was written."
        )));
    };
    if part.stock < quantity {
        return Ok(CallToolResult::error(format!(
            "{lcsc} has {} in stock, below the {quantity} needed. Nothing was written.",
            part.stock
        )));
    }
    if kicad_editor_lock_path(&schematic).is_some_and(|lock| lock.exists()) {
        return Ok(CallToolResult::error(
            "Eeschema has this schematic open. Close it and retry. Nothing was written.",
        ));
    }

    let dir = match schematic.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let evidence_path = dir.join(".konnect").join("part_evidence.json");
    let mut evidence: Map<String, Value> = match std::fs::read_to_string(&evidence_path) {
        Ok(text) => serde_json::from_str(&text).with_context(|| {
            format!(
                "{} is not valid; nothing was written",
                evidence_path.display()
            )
        })?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Map::new(),
        Err(e) => return Err(e.into()),
    };

    let edit = json!({
        "schematic": schematic.to_string_lossy(),
        "reference": reference,
        "fields": { "Manufacturer": part.manufacturer, "MPN": part.mpn, "LCSC": part.lcsc },
    });
    let edited = crate::tools::sch_components::handle_edit_schematic_component(&edit, ctx).await?;
    if edited.is_error {
        return Ok(edited);
    }

    let checked_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    let database_bytes = std::fs::metadata(database(ctx))?.len();
    evidence.insert(
        reference.clone(),
        json!({
            "lcsc": part.lcsc,
            "mpn": part.mpn,
            "manufacturer": part.manufacturer,
            "package": part.package,
            "stock": part.stock,
            "price": part.price,
            "quantity": quantity,
            "checked_at_unix": checked_at,
            "catalog_bytes": database_bytes,
        }),
    );
    std::fs::create_dir_all(dir.join(".konnect"))?;
    let text = format!("{}\n", serde_json::to_string_pretty(&evidence)?);
    write_atomic(&evidence_path, &text)?;

    Ok(CallToolResult::json(&json!({
        "reference": reference,
        "lcsc": part.lcsc,
        "mpn": part.mpn,
        "manufacturer": part.manufacturer,
        "evidence_sha256": sha256_hex(text.as_bytes()),
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn part() -> CatalogPart {
        CatalogPart {
            lcsc: "C1".into(),
            mpn: "M".into(),
            manufacturer: "Mf".into(),
            package: "0402".into(),
            stock: 100,
            price: 0.01,
        }
    }

    #[test]
    fn stock_package_and_limits_are_all_enforced() {
        let limits = json!({ "volts": { "min": 16 } });
        let limits = limits.as_object().unwrap();
        let ok = judge(limits, &json!({ "volts": 25 }), &part(), "0402", 100);
        assert!(ok.0.is_empty() && ok.1.is_empty());
        let bad = judge(limits, &json!({ "volts": 10 }), &part(), "0603", 101);
        assert_eq!(bad.0.len(), 3);
        let unknown = judge(limits, &json!({}), &part(), "0402", 1);
        assert_eq!(unknown.1, ["no numeric fact 'volts'"]);
    }

    #[test]
    fn the_catalog_is_read_without_being_created() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("jlcpcb.db");
        assert!(lookup(&db, &["C1".into()]).is_err());
        assert!(!db.exists());
    }
}

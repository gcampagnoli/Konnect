//! Running the engine tools on behalf of a guided tool.

use crate::mcp::protocol::{CallToolResult, ToolContent};
use crate::router::registry;
use crate::tools::{ToolContext, ToolDef};
use serde_json::{json, Value};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use super::Project;

/// Arguments that name a design file or folder. A step may not point them
/// outside the open project: a checkpoint could not undo the change.
const PATH_KEYS: &[&str] = &["schematic", "board", "project", "project_dir", "sheet_file"];

pub fn find(name: &str) -> Option<ToolDef> {
    registry::ALL_TOOLSETS
        .iter()
        .filter(|t| !t.name.starts_with("workflow"))
        .filter_map(|t| registry::tools_for(t.name))
        .flatten()
        .find(|d| d.name == name)
}

pub struct Outcome {
    pub is_error: bool,
    /// Parsed JSON when the engine tool answered with JSON, else its text.
    pub body: Value,
    pub images: Vec<ToolContent>,
}

impl Outcome {
    pub fn error(message: impl Into<String>) -> Self {
        Outcome {
            is_error: true,
            body: Value::String(message.into()),
            images: Vec::new(),
        }
    }

    fn from_result(result: CallToolResult) -> Self {
        let mut text = String::new();
        let mut images = Vec::new();
        for content in result.content {
            match content {
                ToolContent::Text { text: t } => text.push_str(&t),
                image => images.push(image),
            }
        }
        Outcome {
            is_error: result.is_error,
            body: serde_json::from_str(&text).unwrap_or(Value::String(text)),
            images,
        }
    }
}

/// Lexically normalised absolute form, so `..` cannot walk out of the project.
fn normalise(base: &Path, path: &str) -> PathBuf {
    let mut out = PathBuf::new();
    for part in base.join(path).components() {
        match part {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

pub fn inside(project: &Path, path: &str) -> bool {
    let fold = |p: PathBuf| {
        let s = p.to_string_lossy().replace('\\', "/");
        let s = s
            .trim_start_matches("//?/")
            .trim_end_matches('/')
            .to_string();
        if cfg!(windows) {
            s.to_lowercase()
        } else {
            s
        }
    };
    let root = fold(normalise(project, "."));
    let target = fold(normalise(project, path));
    target == root || target.starts_with(&format!("{root}/"))
}

/// Fill in the project's own schematic and board where the tool takes them and
/// the caller left them out, and refuse paths outside the project.
fn prepare(def: &ToolDef, mut args: Value, project: &Project) -> Result<Value, String> {
    if args.is_null() {
        args = json!({});
    }
    let Some(map) = args.as_object_mut() else {
        return Err(format!("{}: args must be an object", def.name));
    };
    let defaults = [
        ("schematic", &project.schematic),
        ("board", &project.board),
        ("project", &project.pro),
    ];
    for (key, value) in defaults {
        if def.input_schema["properties"][key]["type"] == "string" && !map.contains_key(key) {
            map.insert(key.into(), json!(value.to_string_lossy()));
        }
    }
    for key in PATH_KEYS {
        if let Some(path) = map.get(*key).and_then(Value::as_str) {
            if !inside(&project.dir, path) {
                return Err(format!(
                    "{}: '{key}' points outside the open project",
                    def.name
                ));
            }
        }
    }
    Ok(args)
}

pub async fn call(ctx: &Arc<ToolContext>, name: &str, args: Value, project: &Project) -> Outcome {
    let Some(def) = find(name) else {
        return Outcome::error(format!("unknown operation '{name}'"));
    };
    let args = match prepare(&def, args, project) {
        Ok(args) => args,
        Err(why) => return Outcome::error(why),
    };
    if let Err(error) = def.input_validator.validate(&args) {
        return Outcome::error(format!(
            "{name}: invalid arguments at '{}': {error}",
            error.instance_path()
        ));
    }
    match (def.handler)(&args, ctx.clone()).await {
        Ok(result) => Outcome::from_result(result),
        Err(error) => Outcome::error(format!("{name}: {error:#}")),
    }
}

/// The description and input schema of an operation, so it can be called
/// without loading its toolset.
pub fn describe(name: &str) -> Value {
    match find(name) {
        Some(def) => json!({
            "op": name,
            "description": def.description,
            "args_schema": def.input_schema,
        }),
        None => json!({ "op": name, "error": "unknown operation" }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_cannot_leave_the_project() {
        let base = Path::new(if cfg!(windows) {
            "C:\\p\\amp"
        } else {
            "/p/amp"
        });
        assert!(inside(base, "amp.kicad_sch"));
        assert!(inside(base, "sub/../amp.kicad_sch"));
        assert!(!inside(base, "../other/amp.kicad_sch"));
        assert!(!inside(base, "../amp-2/x.kicad_sch"));
    }
}

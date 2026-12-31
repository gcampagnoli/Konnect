//! Project checkpoints: byte copies of the design files under
//! `<project>/.konnect/checkpoints/<id>/`, with a hash manifest.

use crate::tools::requirements::sha256_hex;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

const MAX_FILES: usize = 5000;
const EXTENSIONS: &[&str] = &[
    "kicad_pro",
    "kicad_sch",
    "kicad_pcb",
    "kicad_dru",
    "kicad_sym",
    "kicad_mod",
];
const NAMES: &[&str] = &["sym-lib-table", "fp-lib-table"];

#[derive(Debug, Serialize, Deserialize)]
pub struct Manifest {
    pub id: String,
    pub label: String,
    pub created_ms: u128,
    pub phase: String,
    /// The workflow's draft state when the copy was taken.
    #[serde(default)]
    pub draft_from: Option<super::Phase>,
    /// Project-relative path (with `/`) and SHA-256.
    pub files: Vec<(String, String)>,
}

fn root(project: &Path) -> PathBuf {
    project.join(".konnect").join("checkpoints")
}

fn tracked(relative: &str) -> bool {
    let path = Path::new(relative);
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    // Konnect's own records (requirements, part evidence) travel with the design.
    if relative.starts_with(".konnect/") {
        return name.ends_with(".json") && name != "workflow.json";
    }
    NAMES.contains(&name)
        || path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| EXTENSIONS.contains(&e))
}

fn walk(project: &Path, dir: &Path, out: &mut Vec<String>) -> Result<()> {
    for entry in std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let entry = entry?;
        // Symlinks are not followed: a checkpoint never reaches outside the project.
        let kind = entry.file_type()?;
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if kind.is_dir() {
            if name != "checkpoints" && name != ".git" && !name.ends_with("-backups") {
                walk(project, &path, out)?;
            }
        } else if kind.is_file() {
            let relative = path
                .strip_prefix(project)?
                .to_string_lossy()
                .replace('\\', "/");
            if tracked(&relative) {
                if out.len() >= MAX_FILES {
                    bail!(
                        "more than {MAX_FILES} design files under {}",
                        project.display()
                    );
                }
                out.push(relative);
            }
        }
    }
    Ok(())
}

fn snapshot_files(project: &Path) -> Result<Vec<String>> {
    let mut files = Vec::new();
    walk(project, project, &mut files)?;
    files.sort();
    Ok(files)
}

pub fn create(project: &Path, label: &str, phase: &str) -> Result<Manifest> {
    let created_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_millis();
    let label: String = label
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .take(40)
        .collect();
    std::fs::create_dir_all(root(project))?;
    let mut n = 0;
    let (id, dir) = loop {
        let id = format!("{created_ms}-{n}-{label}");
        let dir = root(project).join(&id);
        match std::fs::create_dir(&dir) {
            Ok(()) => break (id, dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => n += 1,
            Err(e) => return Err(e.into()),
        }
    };
    let mut files = Vec::new();
    for relative in snapshot_files(project)? {
        let bytes = std::fs::read(project.join(&relative))?;
        let target = dir.join("files").join(&relative);
        std::fs::create_dir_all(target.parent().context("file without parent")?)?;
        std::fs::write(target, &bytes)?;
        files.push((relative, sha256_hex(&bytes)));
    }
    let manifest = Manifest {
        id,
        label,
        created_ms,
        phase: phase.to_string(),
        draft_from: super::load_state(project)?.draft_from,
        files,
    };
    std::fs::write(
        dir.join("manifest.json"),
        serde_json::to_vec_pretty(&manifest)?,
    )?;
    Ok(manifest)
}

pub fn load(project: &Path, id: &str) -> Result<Manifest> {
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        bail!("invalid checkpoint id '{id}'");
    }
    let path = root(project).join(id).join("manifest.json");
    let text = std::fs::read(&path).with_context(|| format!("no checkpoint '{id}'"))?;
    Ok(serde_json::from_slice(&text)?)
}

/// Newest first.
pub fn list(project: &Path) -> Vec<Manifest> {
    let mut all: Vec<Manifest> = std::fs::read_dir(root(project))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| load(project, &e.file_name().to_string_lossy()).ok())
        .collect();
    all.sort_by(|a, b| b.id.cmp(&a.id));
    all
}

/// KiCad lock files (`~name.lck`) anywhere among the project's folders.
pub fn lock_files(project: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut pending = vec![project.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                if name != ".konnect" && name != ".git" {
                    pending.push(entry.path());
                }
            } else if name.starts_with('~') && name.ends_with(".lck") {
                found.push(entry.path());
            }
        }
    }
    found
}

#[derive(Debug, Serialize)]
pub struct Restored {
    pub restored: Vec<String>,
    pub removed: Vec<String>,
}

/// Put the design files back as they were. Every stored copy is verified
/// before the first write. The caller takes a safety checkpoint first.
pub fn restore(project: &Path, manifest: &Manifest) -> Result<Restored> {
    let locks = lock_files(project);
    if !locks.is_empty() {
        bail!(
            "KiCad has files open ({}); close it first",
            locks[0].display()
        );
    }
    let dir = root(project).join(&manifest.id).join("files");
    let mut contents = Vec::new();
    for (relative, hash) in &manifest.files {
        if relative
            .split('/')
            .any(|part| part == ".." || part.is_empty())
            || relative.contains(':')
            || !tracked(relative)
        {
            bail!("checkpoint manifest names an unexpected path '{relative}'");
        }
        let bytes = std::fs::read(dir.join(relative))
            .with_context(|| format!("checkpoint copy of {relative} is missing"))?;
        if &sha256_hex(&bytes) != hash {
            bail!("checkpoint copy of {relative} does not match its hash");
        }
        contents.push((relative, bytes));
    }
    let mut done = Restored {
        restored: Vec::new(),
        removed: Vec::new(),
    };
    for (relative, bytes) in contents {
        let target = project.join(relative);
        if std::fs::read(&target).ok().as_deref() == Some(bytes.as_slice()) {
            continue;
        }
        std::fs::create_dir_all(target.parent().context("file without parent")?)?;
        let mut partial = target.clone().into_os_string();
        partial.push(".konnect-restore");
        std::fs::write(&partial, &bytes)?;
        std::fs::rename(&partial, &target)?;
        done.restored.push(relative.clone());
    }
    for relative in snapshot_files(project)? {
        if !manifest.files.iter().any(|(f, _)| *f == relative) {
            std::fs::remove_file(project.join(&relative))?;
            done.removed.push(relative);
        }
    }
    Ok(done)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restore_puts_files_back_and_removes_later_ones() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        std::fs::write(p.join("a.kicad_sch"), "one").unwrap();
        std::fs::write(p.join("notes.txt"), "mine").unwrap();
        let saved = create(p, "before edit", "schematic").unwrap();

        std::fs::write(p.join("a.kicad_sch"), "two").unwrap();
        std::fs::write(p.join("b.kicad_sch"), "new sheet").unwrap();
        std::fs::write(p.join("notes.txt"), "changed").unwrap();
        let done = restore(p, &load(p, &saved.id).unwrap()).unwrap();

        assert_eq!(done.restored, ["a.kicad_sch"]);
        assert_eq!(done.removed, ["b.kicad_sch"]);
        assert_eq!(
            std::fs::read_to_string(p.join("a.kicad_sch")).unwrap(),
            "one"
        );
        // Not a design file: left alone.
        assert_eq!(
            std::fs::read_to_string(p.join("notes.txt")).unwrap(),
            "changed"
        );
    }

    #[test]
    fn restore_refuses_while_kicad_holds_a_lock_or_a_copy_is_damaged() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        std::fs::write(p.join("a.kicad_pcb"), "one").unwrap();
        let saved = create(p, "x", "routing").unwrap();
        std::fs::write(p.join("a.kicad_pcb"), "two").unwrap();

        std::fs::write(p.join("~a.kicad_pcb.lck"), "").unwrap();
        assert!(restore(p, &saved).is_err());
        std::fs::remove_file(p.join("~a.kicad_pcb.lck")).unwrap();

        std::fs::write(root(p).join(&saved.id).join("files/a.kicad_pcb"), "bad").unwrap();
        assert!(restore(p, &saved).is_err());
        assert_eq!(
            std::fs::read_to_string(p.join("a.kicad_pcb")).unwrap(),
            "two"
        );
        assert!(load(p, "../escape").is_err());
    }
}

//! `close_kicad_ui`: save a board through IPC, then ask the standalone PCB
//! editor that has it open to close. Windows only; registered in the
//! `project` toolset.
//!
//! The editor is asked to close (`taskkill` without `/F`), never killed: if it
//! stays open, for instance on a dialog, that is what gets reported.

use crate::mcp::protocol::CallToolResult;
use crate::tool;
use crate::tools::{get_path, with_board_ipc_classified, ToolContext, ToolDef};
use serde_json::{json, Value};
use std::path::Path;

pub fn tools() -> Vec<ToolDef> {
    vec![tool!(
        "close_kicad_ui",
        "Save the board through IPC and close the standalone PCB editor started on it, waiting \
         for its lock file to disappear. closed:false with reason not_open when KiCad does not \
         hold the board. Windows only. Never force-kills KiCad.",
        json!({
            "type": "object",
            "properties": { "board": { "type": "string" } },
            "required": ["board"]
        }),
        |args, ctx| async move { handle_close(args, ctx).await }
    )]
}

/// Process ids of standalone PCB editors whose command line names this board.
/// `listing` is `<pid>\t<command line>` per line.
fn editors_holding(listing: &str, board: &Path) -> Vec<u32> {
    let wanted = board.to_string_lossy().replace('/', "\\").to_lowercase();
    listing
        .lines()
        .filter_map(|line| {
            let (pid, command) = line.split_once('\t')?;
            let command = command.replace('/', "\\").to_lowercase();
            // The path must end where an argument ends.
            let holds = command.match_indices(&wanted).any(|(at, _)| {
                matches!(
                    command[at + wanted.len()..].chars().next(),
                    None | Some('"' | ' ')
                )
            });
            holds.then(|| pid.trim().parse().ok()).flatten()
        })
        .collect()
}

fn not_closed(reason: &str) -> CallToolResult {
    CallToolResult::json(&json!({ "closed": false, "reason": reason }))
}

async fn run(program: &str, args: &[&str]) -> anyhow::Result<std::process::Output> {
    Ok(tokio::process::Command::new(program)
        .args(args)
        .output()
        .await?)
}

async fn handle_close(args: &Value, ctx: &ToolContext) -> anyhow::Result<CallToolResult> {
    if !cfg!(windows) {
        return Ok(CallToolResult::error(
            "close_kicad_ui is only implemented on Windows.",
        ));
    }
    let board = std::path::absolute(get_path(args, "board")?)?;
    let Some(lock) = konnect_sexp::writer::kicad_editor_lock_path(&board) else {
        return Ok(CallToolResult::error(
            "The board path has no lock file name.",
        ));
    };
    if !lock.exists() {
        return Ok(not_closed("not_open"));
    }

    let listing = run(
        "powershell",
        &[
            "-NoProfile",
            "-Command",
            "[Console]::OutputEncoding=[Text.Encoding]::UTF8; \
             Get-CimInstance Win32_Process -Filter \"Name='pcbnew.exe'\" | \
             ForEach-Object { \"$($_.ProcessId)`t$($_.CommandLine)\" }",
        ],
    )
    .await?;
    anyhow::ensure!(listing.status.success(), "could not list KiCad processes");
    let pids = editors_holding(&String::from_utf8_lossy(&listing.stdout), &board);
    let [pid] = pids[..] else {
        return Ok(not_closed(if pids.is_empty() {
            "no standalone PCB editor was started on this board; close it in KiCad"
        } else {
            "several PCB editors were started on this board"
        }));
    };

    let board_ipc = board.clone();
    let saved = with_board_ipc_classified(ctx, &board, move |client, _| {
        client.ensure_board_is_active(&board_ipc)?;
        client.save_board()
    })
    .await?;
    if let Err(error) = saved {
        return Ok(CallToolResult::error(format!(
            "The board could not be saved, so KiCad was left open (IPC error: {})",
            error.message()
        )));
    }

    let closed = run("taskkill", &["/PID", &pid.to_string()]).await?;
    if !closed.status.success() {
        return Ok(not_closed("Windows refused the close request"));
    }
    for _ in 0..60 {
        if !lock.exists() {
            return Ok(CallToolResult::json(
                &json!({ "closed": true, "saved": true }),
            ));
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    Ok(not_closed(
        "the editor is still open after 15 s; it may be showing a dialog",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_editor_started_on_exactly_this_board_matches() {
        let listing = "12\t\"C:\\KiCad\\pcbnew.exe\" \"C:\\p\\a.kicad_pcb\"\n\
                       13\tpcbnew.exe C:/p/a.kicad_pcb.bak\n\
                       14\tpcbnew.exe C:\\p\\other.kicad_pcb\n";
        assert_eq!(
            editors_holding(listing, Path::new("C:/p/a.kicad_pcb")),
            [12]
        );
    }
}

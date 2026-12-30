//! `modify_via` and `delete_via`: edits to one via, addressed by UUID, over
//! KiCad's IPC API. Registered in the `pcb_routing` toolset.
//!
//! Both refuse anything they cannot prove safe (not a via, locked, inside a
//! group or footprint) and both read the board back before reporting success.

use crate::mcp::error::ToolErrorKind;
use crate::mcp::protocol::CallToolResult;
use crate::tool;
use crate::tools::{
    get_path, opt_f64, require_str, with_board_ipc_classified, ToolContext, ToolDef,
};
use anyhow::Context;
use kiapi::board::types::{Arc as PcbArc, PadStackType, Track, Via};
use kiapi::common::types::{DocumentSpecifier, KiCadObjectType, LockedState, Vector2};
use konnect_ipc::builders::{any_is, mm_to_nm, nm_to_mm, pack_any};
use konnect_ipc::client::KiCadIpcClient;
use konnect_ipc::gen::kiapi;
use prost::Message;
use serde_json::{json, Value};
use std::path::Path;

pub fn tools() -> Vec<ToolDef> {
    vec![
        tool!(
            "modify_via",
            "Move and/or resize one via by UUID via KiCad IPC, as one undo step. A move also \
             moves the same-net straight track ends lying exactly on the via centre. Refuses a \
             non-via UUID, a locked or grouped via, a locked or grouped attached track, a track \
             that would become zero length, and an arc ending on the centre. Does not check \
             clearance: run run_drc afterwards.",
            json!({
                "type": "object",
                "properties": {
                    "board":    { "type": "string" },
                    "uuid":     { "type": "string", "description": "UUID of the via" },
                    "x":        { "type": "number", "description": "New centre X in mm (with y)" },
                    "y":        { "type": "number", "description": "New centre Y in mm (with x)" },
                    "drill":    { "type": "number", "description": "New drill diameter in mm" },
                    "pad_size": { "type": "number", "description": "New pad diameter in mm" }
                },
                "required": ["board", "uuid"]
            }),
            |args, ctx| async move { handle_modify_via(args, ctx).await }
        )
        .with_board_access(crate::tools::BoardAccess::LiveOnly),
        tool!(
            "delete_via",
            "Delete one via by UUID via KiCad IPC. Refuses a non-via UUID and a locked or grouped \
             via. Tracks are left in place: those ending on the via centre are listed in \
             left_attached.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string" },
                    "uuid":  { "type": "string", "description": "UUID of the via" }
                },
                "required": ["board", "uuid"]
            }),
            |args, ctx| async move { handle_delete_via(args, ctx).await }
        )
        .with_board_access(crate::tools::BoardAccess::LiveOnly),
    ]
}

/// A requested change, in the board's own nanometres.
#[derive(Debug, Clone, Copy, Default)]
struct ViaEdit {
    position: Option<(i64, i64)>,
    drill: Option<i64>,
    pad_size: Option<i64>,
}

/// Why nothing was written.
#[derive(Debug)]
enum Refusal {
    NotAVia,
    Blocked(Vec<String>),
}

struct Modified {
    before: Via,
    after: Via,
    moved_ends: Vec<Value>,
}

fn id_of(id: &Option<kiapi::common::types::Kiid>) -> &str {
    id.as_ref().map(|id| id.value.as_str()).unwrap_or("")
}

fn point(v: &Option<Vector2>) -> (i64, i64) {
    v.as_ref().map(|p| (p.x_nm, p.y_nm)).unwrap_or((0, 0))
}

fn net_name(net: &Option<kiapi::board::types::Net>) -> &str {
    net.as_ref().map(|n| n.name.as_str()).unwrap_or("")
}

fn locked(value: i32) -> bool {
    value == LockedState::LsLocked as i32
}

fn items_of<T: Message + Default>(
    client: &KiCadIpcClient,
    document: &DocumentSpecifier,
    object: KiCadObjectType,
    type_name: &str,
) -> anyhow::Result<Vec<T>> {
    client
        .get_items_in(document.clone(), object)?
        .iter()
        // Object types are family selectors and protobuf decoding is
        // permissive, so check the declared type before decoding.
        .filter(|item| any_is(item, type_name))
        .map(|item| T::decode(item.value.as_slice()).with_context(|| format!("decode {type_name}")))
        .collect()
}

fn vias(client: &KiCadIpcClient, document: &DocumentSpecifier) -> anyhow::Result<Vec<Via>> {
    items_of(
        client,
        document,
        KiCadObjectType::KotPcbVia,
        "kiapi.board.types.Via",
    )
}

fn tracks(client: &KiCadIpcClient, document: &DocumentSpecifier) -> anyhow::Result<Vec<Track>> {
    items_of(
        client,
        document,
        KiCadObjectType::KotPcbTrace,
        "kiapi.board.types.Track",
    )
}

fn arcs(client: &KiCadIpcClient, document: &DocumentSpecifier) -> anyhow::Result<Vec<PcbArc>> {
    items_of(
        client,
        document,
        KiCadObjectType::KotPcbArc,
        "kiapi.board.types.Arc",
    )
}

/// The via with this UUID, or why it must not be touched.
fn editable_via(all: Vec<Via>, uuid: &str) -> Result<Via, Refusal> {
    let via = all
        .into_iter()
        .find(|via| id_of(&via.id) == uuid)
        .ok_or(Refusal::NotAVia)?;
    let mut reasons = Vec::new();
    if locked(via.locked) {
        reasons.push("the via is locked in KiCad".to_string());
    }
    if via.parent.as_ref().is_some_and(|p| !p.value.is_empty()) {
        reasons.push(
            "the via belongs to a group or footprint, whose lock state cannot be verified"
                .to_string(),
        );
    }
    if reasons.is_empty() {
        Ok(via)
    } else {
        Err(Refusal::Blocked(reasons))
    }
}

/// Drill and pad diameters of a via, in nanometres.
fn sizes(via: &Via) -> (Option<i64>, Option<i64>) {
    let stack = via.pad_stack.as_ref();
    let drill = stack
        .and_then(|s| s.drill.as_ref())
        .and_then(|d| d.diameter.as_ref())
        .map(|d| d.x_nm);
    let pad = stack
        .and_then(|s| s.copper_layers.first())
        .and_then(|l| l.size.as_ref())
        .map(|s| s.x_nm);
    (drill, pad)
}

/// The via as it should read after the edit.
fn edited_via(before: &Via, edit: ViaEdit) -> Result<Via, Refusal> {
    let blocked = |reason: &str| Refusal::Blocked(vec![reason.to_string()]);
    let mut after = before.clone();
    if let Some((x_nm, y_nm)) = edit.position {
        after.position = Some(Vector2 { x_nm, y_nm });
    }
    if edit.drill.is_none() && edit.pad_size.is_none() {
        return Ok(after);
    }
    let stack = after
        .pad_stack
        .as_mut()
        .ok_or_else(|| blocked("KiCad reported no pad stack for this via"))?;
    if stack.r#type != PadStackType::PstNormal as i32 || stack.copper_layers.len() != 1 {
        return Err(blocked(
            "the via has a per-layer pad stack; resizing it is not supported",
        ));
    }
    if let Some(size) = edit.pad_size {
        stack.copper_layers[0].size = Some(Vector2 {
            x_nm: size,
            y_nm: size,
        });
    }
    if let Some(diameter) = edit.drill {
        let drill = stack
            .drill
            .as_mut()
            .ok_or_else(|| blocked("KiCad reported no drill for this via"))?;
        drill.diameter = Some(Vector2 {
            x_nm: diameter,
            y_nm: diameter,
        });
    }
    match sizes(&after) {
        (Some(drill), Some(pad)) if drill < pad => Ok(after),
        _ => Err(blocked("the drill must be smaller than the via pad")),
    }
}

/// Track ends that must follow a moved via: same net, exactly on its old
/// centre. Returns the rewritten tracks and a description of each moved end.
///
/// Konnect only emits through vias, but a blind or buried via spans fewer
/// layers; a same-net end on such a via's centre on a layer outside its span
/// is not connected to it. Vias of those types are therefore refused when any
/// end coincides, rather than guessing the span.
fn follow_tracks(
    tracks: &[Track],
    arcs: &[PcbArc],
    before: &Via,
    to: (i64, i64),
) -> Result<(Vec<Track>, Vec<Value>), Refusal> {
    let centre = point(&before.position);
    let net = net_name(&before.net);
    if to == centre {
        return Ok((Vec::new(), Vec::new()));
    }
    let mut reasons = Vec::new();
    let arc_attached = arcs.iter().any(|arc| {
        net_name(&arc.net) == net && (point(&arc.start) == centre || point(&arc.end) == centre)
    });
    if arc_attached {
        reasons.push("an arc ends on the via centre".to_string());
    }
    let through = before.r#type == kiapi::board::types::ViaType::VtThrough as i32;
    let mut rewritten = Vec::new();
    let mut moved = Vec::new();
    for track in tracks.iter().filter(|t| net_name(&t.net) == net) {
        let at_start = point(&track.start) == centre;
        let at_end = point(&track.end) == centre;
        if !at_start && !at_end {
            continue;
        }
        let uuid = id_of(&track.id);
        if !through {
            reasons.push(format!(
                "track {uuid} ends on a blind, buried or micro via, whose layer span is not checked"
            ));
            continue;
        }
        if locked(track.locked) {
            reasons.push(format!("attached track {uuid} is locked"));
        }
        if track.parent.as_ref().is_some_and(|p| !p.value.is_empty()) {
            reasons.push(format!("attached track {uuid} belongs to a group"));
        }
        let mut next = track.clone();
        let target = Vector2 {
            x_nm: to.0,
            y_nm: to.1,
        };
        if at_start {
            next.start = Some(target);
            moved.push(json!({ "track": uuid, "end": "start" }));
        }
        if at_end {
            next.end = Some(target);
            moved.push(json!({ "track": uuid, "end": "end" }));
        }
        if point(&next.start) == point(&next.end) {
            reasons.push(format!("track {uuid} would become zero length"));
        }
        rewritten.push(next);
    }
    if reasons.is_empty() {
        Ok((rewritten, moved))
    } else {
        Err(Refusal::Blocked(reasons))
    }
}

fn modify(
    client: &KiCadIpcClient,
    board: &Path,
    uuid: &str,
    edit: ViaEdit,
) -> anyhow::Result<Result<Modified, Refusal>> {
    let document = client.find_open_board(board)?;
    let before = match editable_via(vias(client, &document)?, uuid) {
        Ok(via) => via,
        Err(refusal) => return Ok(Err(refusal)),
    };
    let after = match edited_via(&before, edit) {
        Ok(via) => via,
        Err(refusal) => return Ok(Err(refusal)),
    };
    let (moved_tracks, moved_ends) = if edit.position.is_some() {
        let followed = follow_tracks(
            &tracks(client, &document)?,
            &arcs(client, &document)?,
            &before,
            point(&after.position),
        );
        match followed {
            Ok(followed) => followed,
            Err(refusal) => return Ok(Err(refusal)),
        }
    } else {
        Default::default()
    };

    let mut items = vec![pack_any(&after, "kiapi.board.types.Via")];
    items.extend(
        moved_tracks
            .iter()
            .map(|track| pack_any(track, "kiapi.board.types.Track")),
    );
    client.run_commit("Konnect: modify via", |client| {
        client.update_items_in(document.clone(), items)
    })?;

    let unproven = "KiCad accepted the via edit but read-back does not confirm it; \
                    the change may have committed";
    let read = vias(client, &document)
        .context(unproven)?
        .into_iter()
        .find(|via| id_of(&via.id) == uuid)
        .context(unproven)?;
    anyhow::ensure!(
        point(&read.position) == point(&after.position) && sizes(&read) == sizes(&after),
        unproven
    );
    if !moved_tracks.is_empty() {
        let now = tracks(client, &document).context(unproven)?;
        for want in &moved_tracks {
            let ok = now.iter().any(|got| {
                id_of(&got.id) == id_of(&want.id)
                    && point(&got.start) == point(&want.start)
                    && point(&got.end) == point(&want.end)
            });
            anyhow::ensure!(ok, unproven);
        }
    }
    Ok(Ok(Modified {
        before,
        after: read,
        moved_ends,
    }))
}

fn delete(
    client: &KiCadIpcClient,
    board: &Path,
    uuid: &str,
) -> anyhow::Result<Result<(Via, Vec<String>), Refusal>> {
    let document = client.find_open_board(board)?;
    let via = match editable_via(vias(client, &document)?, uuid) {
        Ok(via) => via,
        Err(refusal) => return Ok(Err(refusal)),
    };
    let centre = point(&via.position);
    let mut attached: Vec<String> = tracks(client, &document)?
        .iter()
        .filter(|t| point(&t.start) == centre || point(&t.end) == centre)
        .map(|t| id_of(&t.id).to_string())
        .collect();
    attached.extend(
        arcs(client, &document)?
            .iter()
            .filter(|a| point(&a.start) == centre || point(&a.end) == centre)
            .map(|a| id_of(&a.id).to_string()),
    );

    client.delete_items_in(document.clone(), vec![uuid.to_string()])?;
    let remains = vias(client, &document)
        .context("via deletion was accepted but read-back failed; it may have committed")?
        .iter()
        .any(|v| id_of(&v.id) == uuid);
    anyhow::ensure!(
        !remains,
        "KiCad accepted deletion of via '{uuid}' but read-back still reports it"
    );
    Ok(Ok((via, attached)))
}

fn describe(via: &Via) -> Value {
    let (x, y) = point(&via.position);
    let (drill, pad) = sizes(via);
    json!({
        "uuid": id_of(&via.id),
        "net": net_name(&via.net),
        "x": nm_to_mm(x),
        "y": nm_to_mm(y),
        "drill": drill.map(nm_to_mm),
        "pad_size": pad.map(nm_to_mm),
    })
}

fn refusal_result(refusal: Refusal, operation: &str, uuid: String) -> CallToolResult {
    match refusal {
        Refusal::NotAVia => CallToolResult::error_kind(
            ToolErrorKind::StaleTarget {
                target: uuid,
                reason: "the UUID is not an observed via on the requested board".to_string(),
            },
            "The requested UUID is not a via on the requested board. Nothing was changed.",
        ),
        Refusal::Blocked(reasons) => {
            let message = format!("Nothing was changed: {}.", reasons.join("; "));
            CallToolResult::error_kind(
                ToolErrorKind::PlanBlocked {
                    operation: operation.to_string(),
                    reasons,
                },
                &message,
            )
        }
    }
}

async fn handle_modify_via(args: &Value, ctx: &ToolContext) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let uuid = match require_str(args, "uuid") {
        Ok(v) => v.to_string(),
        Err(e) => return Ok(e),
    };
    let (x, y) = (opt_f64(args, "x"), opt_f64(args, "y"));
    let drill = opt_f64(args, "drill");
    let pad_size = opt_f64(args, "pad_size");
    if x.is_some() != y.is_some() {
        return Ok(CallToolResult::error("Give x and y together."));
    }
    if x.is_none() && drill.is_none() && pad_size.is_none() {
        return Ok(CallToolResult::error(
            "Nothing to change: give x and y, drill or pad_size.",
        ));
    }
    if [drill, pad_size].into_iter().flatten().any(|v| v <= 0.0) {
        return Ok(CallToolResult::error(
            "drill and pad_size must be greater than zero.",
        ));
    }
    let edit = ViaEdit {
        position: x.zip(y).map(|(x, y)| (mm_to_nm(x), mm_to_nm(y))),
        drill: drill.map(mm_to_nm),
        pad_size: pad_size.map(mm_to_nm),
    };

    let (board_ipc, uuid_ipc) = (board.clone(), uuid.clone());
    let outcome = with_board_ipc_classified(ctx, &board, move |client, _| {
        modify(client, &board_ipc, &uuid_ipc, edit)
    })
    .await?;
    Ok(match outcome {
        Ok(Ok(done)) => CallToolResult::json(&json!({
            "before": describe(&done.before),
            "after": describe(&done.after),
            "moved_track_ends": done.moved_ends,
        })),
        Ok(Err(refusal)) => refusal_result(refusal, "modify_via", uuid),
        Err(error) => CallToolResult::error(format!(
            "modify_via failed (KiCad IPC error: {})",
            error.message()
        )),
    })
}

async fn handle_delete_via(args: &Value, ctx: &ToolContext) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let uuid = match require_str(args, "uuid") {
        Ok(v) => v.to_string(),
        Err(e) => return Ok(e),
    };
    let (board_ipc, uuid_ipc) = (board.clone(), uuid.clone());
    let outcome = with_board_ipc_classified(ctx, &board, move |client, _| {
        delete(client, &board_ipc, &uuid_ipc)
    })
    .await?;
    Ok(match outcome {
        Ok(Ok((via, attached))) => CallToolResult::json(&json!({
            "deleted": describe(&via),
            "left_attached": attached,
            "postcondition": "absent_from_via_readback",
        })),
        Ok(Err(refusal)) => refusal_result(refusal, "delete_via", uuid),
        Err(error) => CallToolResult::error(format!(
            "delete_via failed (KiCad IPC error: {})",
            error.message()
        )),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use konnect_ipc::builders::{build_track, build_via};

    fn via(uuid: &str) -> Via {
        let mut via = build_via("GND", 1, 10.0, 10.0, 0.4, 0.8);
        via.id = Some(kiapi::common::types::Kiid { value: uuid.into() });
        via
    }

    fn track(uuid: &str, net: &str, from: (f64, f64), to: (f64, f64)) -> Track {
        let mut track = build_track(net, 1, "F.Cu", 0.25, from.0, from.1, to.0, to.1);
        track.id = Some(kiapi::common::types::Kiid { value: uuid.into() });
        track
    }

    fn mm(x: f64, y: f64) -> (i64, i64) {
        (mm_to_nm(x), mm_to_nm(y))
    }

    #[test]
    fn a_missing_uuid_is_not_a_via() {
        assert!(matches!(
            editable_via(vec![via("a")], "b"),
            Err(Refusal::NotAVia)
        ));
    }

    #[test]
    fn a_locked_or_grouped_via_is_refused() {
        let mut held = via("a");
        held.locked = LockedState::LsLocked as i32;
        assert!(matches!(
            editable_via(vec![held], "a"),
            Err(Refusal::Blocked(_))
        ));
        let mut grouped = via("a");
        grouped.parent = Some(kiapi::common::types::Kiid { value: "g".into() });
        assert!(matches!(
            editable_via(vec![grouped], "a"),
            Err(Refusal::Blocked(_))
        ));
    }

    #[test]
    fn resize_changes_only_the_requested_size() {
        let edit = ViaEdit {
            pad_size: Some(mm_to_nm(1.0)),
            ..ViaEdit::default()
        };
        let after = edited_via(&via("a"), edit).unwrap();
        assert_eq!(sizes(&after), (Some(mm_to_nm(0.4)), Some(mm_to_nm(1.0))));
        assert_eq!(point(&after.position), mm(10.0, 10.0));
    }

    #[test]
    fn a_drill_not_smaller_than_the_pad_is_refused() {
        let edit = ViaEdit {
            drill: Some(mm_to_nm(0.8)),
            ..ViaEdit::default()
        };
        assert!(edited_via(&via("a"), edit).is_err());
    }

    #[test]
    fn only_same_net_ends_on_the_centre_follow_a_move() {
        let tracks = [
            track("on", "GND", (0.0, 10.0), (10.0, 10.0)),
            track("other-net", "VCC", (10.0, 10.0), (20.0, 10.0)),
            track("near", "GND", (10.1, 10.0), (20.0, 10.0)),
        ];
        let (rewritten, moved) = follow_tracks(&tracks, &[], &via("a"), mm(10.0, 12.0)).unwrap();
        assert_eq!(rewritten.len(), 1);
        assert_eq!(id_of(&rewritten[0].id), "on");
        assert_eq!(point(&rewritten[0].start), mm(0.0, 10.0));
        assert_eq!(point(&rewritten[0].end), mm(10.0, 12.0));
        assert_eq!(moved, vec![json!({ "track": "on", "end": "end" })]);
    }

    #[test]
    fn a_move_that_collapses_or_drags_a_locked_track_is_refused() {
        let short = [track("t", "GND", (10.0, 12.0), (10.0, 10.0))];
        assert!(follow_tracks(&short, &[], &via("a"), mm(10.0, 12.0)).is_err());

        let mut held = track("t", "GND", (0.0, 10.0), (10.0, 10.0));
        held.locked = LockedState::LsLocked as i32;
        assert!(follow_tracks(&[held], &[], &via("a"), mm(10.0, 12.0)).is_err());
    }
}

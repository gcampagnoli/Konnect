//! `tidy_reference_designators`: move footprint Reference texts off pads,
//! other silkscreen, other references and the board edge. Registered in the
//! `pcb_board` toolset.
//!
//! Works on the saved board with KiCad closed. Text extents are estimated from
//! the font size (on the generous side), not measured by KiCad, so `run_drc`
//! remains the verdict.

use crate::mcp::protocol::CallToolResult;
use crate::tool;
use crate::tools::{get_path, BoardAccess, ToolContext, ToolDef};
use anyhow::Context;
use konnect_sexp::geometry::transform_pad;
use konnect_sexp::writer::{
    apply_edits, find_balanced_block, find_block_starts, write_atomic_if_unchanged, SexpEdit,
};
use konnect_sexp::{parse_sexp, SexpNode};
use serde_json::{json, Value};
use std::path::Path;

pub fn tools() -> Vec<ToolDef> {
    vec![tool!(
        "tidy_reference_designators",
        "Move footprint Reference texts that overlap pads, silkscreen, other references or the \
         board edge to a clear spot beside their footprint (upright, then turned a quarter). \
         Edits the saved .kicad_pcb, so the board must be closed in KiCad. Text sizes are \
         estimated: run run_drc afterwards. Text is never hidden or resized.",
        json!({
            "type": "object",
            "properties": {
                "board": { "type": "string" },
                "apply": { "type": "boolean", "default": true, "description": "false plans only" }
            },
            "required": ["board"]
        }),
        |args, ctx| async move { handle_tidy(args, ctx).await }
    )
    .with_board_access(BoardAccess::ApplyModeDependent)]
}

const EXTRA_GAP_MM: f64 = 0.1;

/// Axis-aligned box in board millimetres.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Rect {
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
}

impl Rect {
    fn centred(x: f64, y: f64, w: f64, h: f64) -> Self {
        Rect {
            x0: x - w / 2.0,
            y0: y - h / 2.0,
            x1: x + w / 2.0,
            y1: y + h / 2.0,
        }
    }

    fn around(points: &[(f64, f64)], margin: f64) -> Option<Self> {
        let mut points = points.iter();
        let &(x, y) = points.next()?;
        let mut r = Rect {
            x0: x,
            y0: y,
            x1: x,
            y1: y,
        };
        for &(x, y) in points {
            r.x0 = r.x0.min(x);
            r.y0 = r.y0.min(y);
            r.x1 = r.x1.max(x);
            r.y1 = r.y1.max(y);
        }
        Some(r.grown(margin))
    }

    fn grown(self, by: f64) -> Self {
        Rect {
            x0: self.x0 - by,
            y0: self.y0 - by,
            x1: self.x1 + by,
            y1: self.y1 + by,
        }
    }

    fn union(self, other: Rect) -> Self {
        Rect {
            x0: self.x0.min(other.x0),
            y0: self.y0.min(other.y0),
            x1: self.x1.max(other.x1),
            y1: self.y1.max(other.y1),
        }
    }

    fn overlaps(&self, other: &Rect) -> bool {
        self.x0 < other.x1 && other.x0 < self.x1 && self.y0 < other.y1 && other.y0 < self.y1
    }

    fn contains(&self, other: &Rect) -> bool {
        other.x0 >= self.x0 && other.y0 >= self.y0 && other.x1 <= self.x1 && other.y1 <= self.y1
    }
}

/// Which silkscreen side an obstacle matters to.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Side {
    Front,
    Back,
    Both,
}

impl Side {
    fn meets(self, other: Side) -> bool {
        self == Side::Both || other == Side::Both || self == other
    }
}

struct Obstacle {
    side: Side,
    rect: Rect,
}

fn silk_side(layer: &str) -> Option<Side> {
    match layer {
        "F.SilkS" | "F.Silkscreen" => Some(Side::Front),
        "B.SilkS" | "B.Silkscreen" => Some(Side::Back),
        _ => None,
    }
}

fn xy(node: &SexpNode, tag: &str) -> Option<(f64, f64)> {
    let n = node.find(tag)?;
    Some((n.get_f64(1)?, n.get_f64(2)?))
}

fn angle_of(node: &SexpNode) -> f64 {
    node.find("at").and_then(|a| a.get_f64(3)).unwrap_or(0.0)
}

fn atom_present(node: &SexpNode, atom: &str) -> bool {
    node.children()
        .is_some_and(|c| c.iter().any(|n| n.as_str() == Some(atom)))
}

fn hidden(text: &SexpNode) -> bool {
    text.find_str("hide") == Some("yes")
        || text
            .find("effects")
            .is_some_and(|e| atom_present(e, "hide") || e.find_str("hide") == Some("yes"))
}

/// Estimated extent of a centred stroke-font text, before rotation.
fn text_size(text: &str, node: &SexpNode) -> (f64, f64) {
    let font = node.find("effects").and_then(|e| e.find("font"));
    let size = font.and_then(|f| xy(f, "size"));
    let (height, width) = size.unwrap_or((1.0, 1.0));
    let thickness = font.and_then(|f| f.find_f64("thickness")).unwrap_or(0.15);
    let chars = text.chars().count().max(1) as f64;
    (chars * width * 0.95 + thickness, height + thickness)
}

fn text_rect(x: f64, y: f64, angle: f64, size: (f64, f64)) -> Rect {
    let (s, c) = angle.to_radians().sin_cos();
    let (w, h) = size;
    Rect::centred(x, y, w * c.abs() + h * s.abs(), w * s.abs() + h * c.abs())
}

/// Points that bound a drawing item, in its own coordinate frame.
fn shape_points(node: &SexpNode) -> Vec<(f64, f64)> {
    if let (Some(centre), Some(end)) = (xy(node, "center"), xy(node, "end")) {
        let r = (end.0 - centre.0).hypot(end.1 - centre.1);
        return vec![
            (centre.0 - r, centre.1 - r),
            (centre.0 + r, centre.1 - r),
            (centre.0 - r, centre.1 + r),
            (centre.0 + r, centre.1 + r),
        ];
    }
    if let Some(pts) = node.find("pts") {
        return pts
            .find_all("xy")
            .iter()
            .filter_map(|p| Some((p.get_f64(1)?, p.get_f64(2)?)))
            .collect();
    }
    let (start, mid, end) = (xy(node, "start"), xy(node, "mid"), xy(node, "end"));
    match (node.head(), start, end) {
        // A rectangle's other two corners matter once it is rotated.
        (Some("fp_rect" | "gr_rect"), Some(a), Some(b)) => vec![a, (b.0, a.1), b, (a.0, b.1)],
        _ => [start, mid, end].into_iter().flatten().collect(),
    }
}

const PIECE_MM: f64 = 0.5;

/// The small boxes covered by a silkscreen drawing's ink. An outline is only
/// its edges: text inside a large part's outline overlaps nothing.
fn ink(node: &SexpNode, place: impl Fn((f64, f64)) -> (f64, f64)) -> Vec<Rect> {
    let half = stroke_half_width(node);
    let filled = matches!(node.find_str("fill"), Some("yes" | "solid"));
    let mut points = shape_points(node);
    let head = node.head().unwrap_or("");
    let closed = head.ends_with("_rect") || head.ends_with("_poly") || head.ends_with("_circle");
    if head.ends_with("_circle") {
        if let (Some(c), Some(end)) = (xy(node, "center"), xy(node, "end")) {
            let r = (end.0 - c.0).hypot(end.1 - c.1);
            points = (0..24)
                .map(|i| {
                    let a = f64::from(i) * std::f64::consts::TAU / 24.0;
                    (c.0 + r * a.cos(), c.1 + r * a.sin())
                })
                .collect();
        }
    }
    let points: Vec<_> = points.into_iter().map(place).collect();
    if filled {
        return Rect::around(&points, half).into_iter().collect();
    }
    let mut edges: Vec<_> = points.windows(2).map(|w| (w[0], w[1])).collect();
    if closed && points.len() > 2 {
        edges.push((points[points.len() - 1], points[0]));
    }
    let mut out = Vec::new();
    for (a, b) in edges {
        let count = ((b.0 - a.0).hypot(b.1 - a.1) / PIECE_MM).ceil().max(1.0) as usize;
        let at = |i: usize| {
            let k = i as f64 / count as f64;
            (a.0 + (b.0 - a.0) * k, a.1 + (b.1 - a.1) * k)
        };
        out.extend((0..count).filter_map(|i| Rect::around(&[at(i), at(i + 1)], half)));
    }
    out
}

/// The part of a text's estimated box that is surely ink. Deciding whether to
/// move uses this, so a text KiCad accepts is left where it is.
fn tight((w, h): (f64, f64)) -> (f64, f64) {
    (w * 0.8, (h - 0.1).max(0.1))
}

fn stroke_half_width(node: &SexpNode) -> f64 {
    node.find("stroke")
        .and_then(|s| s.find_f64("width"))
        .or_else(|| node.find_f64("width"))
        .unwrap_or(0.12)
        / 2.0
}

struct Reference {
    name: String,
    side: Side,
    locked: bool,
    at: (f64, f64),
    angle: f64,
    size: (f64, f64),
    /// Pads and drawings of the footprint: what the text is placed around.
    body: Rect,
    /// Footprint origin and rotation, to write a new local position.
    origin: (f64, f64),
    rotation: f64,
    /// Byte span of the text's `(at …)` in the board file.
    span: (usize, usize),
}

/// The byte span of the `(at …)` inside the Reference property of the
/// footprint block at `start..end`.
fn reference_at_span(content: &str, start: usize, end: usize) -> Option<(usize, usize)> {
    let block = &content[start..end];
    let property = find_block_starts(block, "property")
        .into_iter()
        .find(|&p| {
            block[p..]
                .trim_start_matches("(property")
                .trim_start()
                .starts_with("\"Reference\"")
        })?;
    let (p0, p1) = find_balanced_block(block, property)?;
    let at = find_block_starts(&block[p0..p1], "at").into_iter().next()?;
    let (a0, a1) = find_balanced_block(&block[p0..p1], at)?;
    Some((start + p0 + a0, start + p0 + a1))
}

struct Board {
    references: Vec<Reference>,
    obstacles: Vec<Obstacle>,
    outline: Option<Rect>,
}

fn read_board(content: &str) -> anyhow::Result<Board> {
    let tree = parse_sexp(content).context("cannot parse the board")?;
    anyhow::ensure!(tree.head() == Some("kicad_pcb"), "not a KiCad board");
    let mut board = Board {
        references: Vec::new(),
        obstacles: Vec::new(),
        outline: None,
    };

    let spans: Vec<(usize, usize)> = find_block_starts(content, "footprint")
        .into_iter()
        .filter_map(|p| find_balanced_block(content, p))
        .collect();
    for (start, end) in spans {
        let fp = parse_sexp(&content[start..end]).context("cannot parse a footprint")?;
        read_footprint(content, (start, end), &fp, &mut board);
    }

    for item in tree.children().unwrap_or(&[]) {
        let Some(head) = item.head() else { continue };
        if !head.starts_with("gr_") {
            continue;
        }
        let layer = item.find_str("layer").unwrap_or("");
        if layer == "Edge.Cuts" {
            if let Some(rect) = Rect::around(&shape_points(item), 0.0) {
                board.outline = Some(board.outline.map_or(rect, |o| o.union(rect)));
                // Each segment is also an obstacle, so cut-outs are avoided.
                // A rectangle or circle outline encloses the board, so only
                // its containment matters.
                if matches!(head, "gr_line" | "gr_arc") {
                    board.obstacles.push(Obstacle {
                        side: Side::Both,
                        rect,
                    });
                }
            }
            continue;
        }
        let Some(side) = silk_side(layer) else {
            continue;
        };
        let rects = if head == "gr_text" {
            item.get(1)
                .and_then(SexpNode::as_str)
                .and_then(|text| {
                    let (x, y) = xy(item, "at")?;
                    Some(text_rect(x, y, angle_of(item), text_size(text, item)))
                })
                .into_iter()
                .collect()
        } else {
            ink(item, |p| p)
        };
        board
            .obstacles
            .extend(rects.into_iter().map(|rect| Obstacle { side, rect }));
    }
    Ok(board)
}

fn read_footprint(content: &str, span: (usize, usize), fp: &SexpNode, board: &mut Board) {
    let Some(origin) = xy(fp, "at") else { return };
    let rotation = angle_of(fp);
    let place = |(x, y): (f64, f64)| transform_pad(x, y, origin.0, origin.1, rotation);
    let locked = fp.find_str("locked") == Some("yes") || atom_present(fp, "locked");
    let own_side = if fp.find_str("layer") == Some("B.Cu") {
        Side::Back
    } else {
        Side::Front
    };
    let mut body: Option<Rect> = None;
    let mut extend = |rect: Rect| body = Some(body.map_or(rect, |b| b.union(rect)));

    for pad in fp.find_all("pad") {
        let (Some(local), Some(size)) = (xy(pad, "at"), xy(pad, "size")) else {
            continue;
        };
        let (x, y) = place(local);
        // Pad angles are stored absolute, footprint rotation included.
        let rect = text_rect(x, y, angle_of(pad), size);
        extend(rect);
        let through = matches!(
            pad.get(2).and_then(SexpNode::as_str),
            Some("thru_hole" | "np_thru_hole")
        );
        board.obstacles.push(Obstacle {
            side: if through { Side::Both } else { own_side },
            rect,
        });
    }

    for item in fp.children().unwrap_or(&[]) {
        let Some(head) = item.head() else { continue };
        let layer = item.find_str("layer").unwrap_or("");
        if matches!(
            head,
            "fp_line" | "fp_rect" | "fp_circle" | "fp_arc" | "fp_poly"
        ) {
            let points: Vec<_> = shape_points(item).into_iter().map(place).collect();
            let Some(rect) = Rect::around(&points, stroke_half_width(item)) else {
                continue;
            };
            if let Some(side) = silk_side(layer) {
                extend(rect);
                board.obstacles.extend(
                    ink(item, place)
                        .into_iter()
                        .map(|rect| Obstacle { side, rect }),
                );
            } else if layer.ends_with(".CrtYd") || layer.ends_with(".Fab") {
                extend(rect);
            }
        }
    }

    for property in fp.find_all("property") {
        let name = property.get(1).and_then(SexpNode::as_str);
        let value = property.get(2).and_then(SexpNode::as_str);
        let (Some(name), Some(value)) = (name, value) else {
            continue;
        };
        let Some(side) = silk_side(property.find_str("layer").unwrap_or("")) else {
            continue;
        };
        let Some(local) = xy(property, "at") else {
            continue;
        };
        if hidden(property) {
            continue;
        }
        let at = place(local);
        let angle = angle_of(property);
        let size = text_size(value, property);
        if name != "Reference" {
            board.obstacles.push(Obstacle {
                side,
                rect: text_rect(at.0, at.1, angle, size),
            });
            continue;
        }
        let Some(span) = reference_at_span(content, span.0, span.1) else {
            continue;
        };
        board.references.push(Reference {
            name: value.to_string(),
            side,
            locked,
            at,
            angle,
            size,
            body: Rect::centred(origin.0, origin.1, 0.0, 0.0),
            origin,
            rotation,
            span,
        });
    }

    // Pads and drawings were all seen before the properties were visited.
    if let (Some(body), Some(reference)) = (body, board.references.last_mut()) {
        if reference.span.0 >= span.0 && reference.span.1 <= span.1 {
            reference.body = body;
        }
    }
}

#[derive(Debug)]
struct Move {
    name: String,
    from: (f64, f64, f64),
    to: (f64, f64, f64),
}

struct Plan {
    moved: Vec<Move>,
    unplaced: Vec<(String, &'static str)>,
    unchanged: usize,
    edits: Vec<SexpEdit>,
}

fn round(v: f64) -> f64 {
    let r = (v * 10_000.0).round() / 10_000.0;
    if r == 0.0 {
        0.0
    } else {
        r
    }
}

/// Positions to try around a footprint, nearest first.
fn candidates(body: Rect, size: (f64, f64), clearance: f64) -> Vec<(f64, f64, f64)> {
    let (cx, cy) = ((body.x0 + body.x1) / 2.0, (body.y0 + body.y1) / 2.0);
    let mut out = Vec::new();
    for step in 0..6 {
        let gap = clearance + 0.05 + f64::from(step) * 0.5;
        for angle in [0.0, 90.0] {
            let rect = text_rect(0.0, 0.0, angle, size);
            let (half_w, half_h) = (rect.x1, rect.y1);
            out.extend([
                (cx, body.y0 - gap - half_h, angle),
                (cx, body.y1 + gap + half_h, angle),
                (body.x0 - gap - half_w, cy, angle),
                (body.x1 + gap + half_w, cy, angle),
            ]);
        }
    }
    out
}

fn plan(board: &Board, clearance: f64) -> Plan {
    // Each reference's current box; updated as they move.
    let mut boxes: Vec<Rect> = board
        .references
        .iter()
        .map(|r| text_rect(r.at.0, r.at.1, r.angle, tight(r.size)))
        .collect();
    let mut plan = Plan {
        moved: Vec::new(),
        unplaced: Vec::new(),
        unchanged: 0,
        edits: Vec::new(),
    };

    for (index, reference) in board.references.iter().enumerate() {
        let clear = |rect: Rect, gap: f64, boxes: &[Rect]| {
            let grown = rect.grown(gap);
            board.outline.is_none_or(|o| o.contains(&grown))
                && !board
                    .obstacles
                    .iter()
                    .any(|o| o.side.meets(reference.side) && o.rect.overlaps(&grown))
                && !board.references.iter().enumerate().any(|(other, r)| {
                    other != index && r.side.meets(reference.side) && boxes[other].overlaps(&grown)
                })
        };
        if clear(boxes[index], clearance, &boxes) {
            plan.unchanged += 1;
            continue;
        }
        if reference.locked {
            plan.unplaced
                .push((reference.name.clone(), "footprint is locked"));
            continue;
        }
        let gap = clearance + EXTRA_GAP_MM;
        let spot = candidates(reference.body, reference.size, gap)
            .into_iter()
            .find(|&(x, y, angle)| clear(text_rect(x, y, angle, reference.size), gap, &boxes));
        let Some((x, y, angle)) = spot else {
            plan.unplaced
                .push((reference.name.clone(), "no clear spot around the footprint"));
            continue;
        };
        boxes[index] = text_rect(x, y, angle, reference.size);
        // Back to the footprint's frame: the inverse of `transform_pad`.
        let (s, c) = reference.rotation.to_radians().sin_cos();
        let (dx, dy) = (x - reference.origin.0, y - reference.origin.1);
        let local = (round(dx * c - dy * s), round(dx * s + dy * c));
        plan.edits.push(SexpEdit {
            start: reference.span.0,
            end: reference.span.1,
            replacement: format!("(at {} {} {})", local.0, local.1, angle),
        });
        plan.moved.push(Move {
            name: reference.name.clone(),
            from: (
                round(reference.at.0),
                round(reference.at.1),
                reference.angle,
            ),
            to: (round(x), round(y), angle),
        });
    }
    plan
}

/// The project's `min_silk_clearance`, or 0 when there is none.
fn silk_clearance(board: &Path) -> anyhow::Result<f64> {
    let pro = board.with_extension("kicad_pro");
    if !pro.exists() {
        return Ok(0.0);
    }
    let settings: Value = serde_json::from_str(&std::fs::read_to_string(&pro)?)
        .with_context(|| format!("{} is not valid JSON", pro.display()))?;
    Ok(
        settings["board"]["design_settings"]["rules"]["min_silk_clearance"]
            .as_f64()
            .unwrap_or(0.0)
            .max(0.0),
    )
}

fn tidy(board: &Path, apply: bool) -> anyhow::Result<Value> {
    let content = std::fs::read_to_string(board)
        .with_context(|| format!("cannot read {}", board.display()))?;
    let model = read_board(&content)?;
    let plan = plan(&model, silk_clearance(board)?);
    let pose = |(x, y, angle): (f64, f64, f64)| json!({ "x": x, "y": y, "angle": angle });
    let result = json!({
        "applied": apply && !plan.edits.is_empty(),
        "moved": plan.moved.iter().map(|m| json!({
            "reference": m.name, "from": pose(m.from), "to": pose(m.to),
        })).collect::<Vec<_>>(),
        "unplaced": plan.unplaced.iter().map(|(name, why)| json!({
            "reference": name, "reason": why,
        })).collect::<Vec<_>>(),
        "unchanged": plan.unchanged,
        "text_extents": "estimated",
    });
    if apply && !plan.edits.is_empty() {
        let updated = apply_edits(content.clone(), plan.edits);
        parse_sexp(&updated).context("the edited board does not parse; nothing written")?;
        write_atomic_if_unchanged(board, &content, &updated)?;
    }
    Ok(result)
}

async fn handle_tidy(args: &Value, ctx: &ToolContext) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let apply = args["apply"].as_bool().unwrap_or(true);
    if apply {
        let refused =
            crate::tools::pcb_board::refuse_if_board_open_in_kicad(ctx, &board, "reference move")
                .await?;
        if let Some(refused) = refused {
            return Ok(refused);
        }
    }
    Ok(CallToolResult::json(&tidy(&board, apply)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn footprint(reference: &str, x: f64, y: f64, rotation: f64, text_at: &str) -> String {
        format!(
            r#"  (footprint "R" (layer "F.Cu") (at {x} {y} {rotation})
    (property "Reference" "{reference}" (at {text_at}) (layer "F.SilkS")
      (effects (font (size 1 1) (thickness 0.15))))
    (pad "1" smd rect (at -1 0 {rotation}) (size 1 1.2) (layers "F.Cu"))
    (pad "2" smd rect (at 1 0 {rotation}) (size 1 1.2) (layers "F.Cu"))
  )
"#
        )
    }

    fn board(footprints: &[String]) -> String {
        format!(
            "(kicad_pcb (version 20260206)\n{}  (gr_rect (start 0 0) (end 40 40) (layer \"Edge.Cuts\"))\n)\n",
            footprints.concat()
        )
    }

    #[test]
    fn a_clear_reference_is_left_alone() {
        let content = board(&[footprint("R1", 20.0, 20.0, 0.0, "0 -2 0")]);
        let plan = plan(&read_board(&content).unwrap(), 0.0);
        assert_eq!(plan.unchanged, 1);
        assert!(plan.edits.is_empty());
    }

    #[test]
    fn a_reference_on_its_pads_is_moved_clear_and_stays_clear() {
        for rotation in [0.0, 90.0, 180.0, 270.0, 30.0] {
            let content = board(&[footprint("R1", 20.0, 20.0, rotation, "0 0 0")]);
            let first = plan(&read_board(&content).unwrap(), 0.0);
            assert_eq!(first.moved.len(), 1, "at {rotation}");
            let updated = apply_edits(content, first.edits);
            // Re-reading the file finds the text where the plan said, clear.
            let again = plan(&read_board(&updated).unwrap(), 0.0);
            assert_eq!(again.unchanged, 1, "at {rotation}");
            let read = read_board(&updated).unwrap();
            let (x, y, _) = first.moved[0].to;
            assert!((read.references[0].at.0 - x).abs() < 1e-3, "at {rotation}");
            assert!((read.references[0].at.1 - y).abs() < 1e-3, "at {rotation}");
        }
    }

    #[test]
    fn text_inside_a_silk_outline_overlaps_nothing() {
        let outline = "  (footprint \"BIG\" (layer \"F.Cu\") (at 20 20 0)
    (property \"Reference\" \"U1\" (at 0 0 0) (layer \"F.SilkS\")
      (effects (font (size 1 1) (thickness 0.15))))
    (fp_rect (start -8 -8) (end 8 8) (stroke (width 0.12)) (fill no) (layer \"F.SilkS\"))
  )\n";
        let content = board(&[outline.to_string()]);
        assert_eq!(plan(&read_board(&content).unwrap(), 0.0).unchanged, 1);
    }

    #[test]
    fn two_references_do_not_land_on_each_other() {
        let content = board(&[
            footprint("R1", 20.0, 20.0, 0.0, "0 0 0"),
            footprint("R2", 20.0, 22.0, 0.0, "0 0 0"),
        ]);
        let first = plan(&read_board(&content).unwrap(), 0.0);
        assert_eq!(first.moved.len(), 2);
        let updated = apply_edits(content, first.edits);
        assert_eq!(plan(&read_board(&updated).unwrap(), 0.0).unchanged, 2);
    }

    #[test]
    fn a_reference_off_the_board_is_brought_inside() {
        let content = board(&[footprint("R1", 2.0, 2.0, 0.0, "0 -5 0")]);
        let first = plan(&read_board(&content).unwrap(), 0.0);
        assert_eq!(first.moved.len(), 1);
        assert!(first.moved[0].to.1 > 0.0);
    }
}

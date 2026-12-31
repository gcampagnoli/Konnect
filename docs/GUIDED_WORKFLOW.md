# Guided workflow

23 tools in six phases, with a checked gate between phases and a checkpoint
before every change. They drive the ordinary engine tools.

## Turning it on

Any one of:

- start the server with `konnect --guided`;
- set the environment variable `KONNECT_GUIDED=1`;
- put `guided = true` in the Konnect configuration file.

In guided mode only the workflow tools are offered, filtered by the phase of the
open project. A client that never re-reads `tools/list` is given all 23 and the
phase is enforced when a tool is called. Without guided mode nothing changes;
the same tools can be loaded as the toolsets `workflow` and `workflow_phases`.

## Phases and gates

Call `project_state` first. `phase_transition` moves forward one phase at a
time, and back to any earlier phase freely.

| Entering | Must pass |
|---|---|
| `verification` | every sheet read; at least one component; none unannotated |
| `board_setup` | the above; ERC without errors; design requirements `PASS` |
| `routing` | a drawn board outline and footprints; DRC without errors (unrouted nets allowed) |
| `manufacturing` | ERC, requirements, outline, DRC without errors and no unconnected items |

A check that could not run does not pass. Requirements that are `INCOMPLETE` or
absent can be accepted with `accept_incomplete_requirements` and the user's
reason, which is recorded; a `FAIL` cannot. `mfg_export_audit` runs the
manufacturing checks again before writing any file.

## Draft

For a rough layout ("I only want to size the board"), call `phase_transition`
with `draft: true`. It is meant to be used only when the user asks for it.

- The gates still run and their results are returned, but none of them blocks.
  Phases are still passed one at a time.
- A draft never writes a production package: the `manufacturing` phase and
  `mfg_export_audit` are refused, and so are the position, BOM, IPC-2581, ODB++
  and GenCAD exports through `pcb_shell`.
- Gerbers can be plotted in a draft with `pcb_shell` (`export_gerber`). No gate
  has to pass first, so they are not checked for fabrication. PDF, SVG, DXF and
  3D exports stay available too.
- `draft: false` leaves the draft. The design changes stay, but the phase goes
  back to the last one whose gates were really passed, or earlier.
- Every state reply says `draft: true` or `false`, and checkpoints remember it.

## Steps

The action tools take `steps: [{"op": ..., "args": {...}}]`, where `op` is an
engine tool allowed in that tool. `describe: [op, ...]` returns an operation's
argument schema. `schematic`, `board` and `project` default to the open
project, and may not point outside it.

## Checkpoints

A checkpoint copies the project's design files and library tables to
`.konnect/checkpoints/`. `transaction_rollback` restores one; it saves the
current state first and refuses while KiCad holds a lock file. A failed
`schematic_apply`, `schematic_cleanup` or `part_swap` run of several steps is
rolled back by itself. Board tools may have changed KiCad's memory, so their
earlier steps stay applied and the reply says so.

Restoring also removes design files created since the checkpoint, anywhere
under the project folder; the safety checkpoint keeps a copy. Keep one project
per folder. Checkpoints are never deleted automatically.

## Limits

- `pcb_shell` runs engine tools only, never operating-system commands.
- `datasheet_fetch` downloads only when the user has set
  `KONNECT_ALLOW_DATASHEET_DOWNLOAD=1`. It does not extract text: the assistant
  reads the PDF and records pins and ratings with `part_ground`.
- The DRC gate trusts the saved board. Save in KiCad before moving on.
- The state in `.konnect/workflow.json` is a working aid, not a security
  boundary: anything that can edit project files can edit it.

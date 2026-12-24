//! Edits of a placed footprint that KiCad 10's IPC API cannot carry, made in
//! the saved board file and loaded back into a running KiCad.
//!
//! KiCad's IPC `Pad` message has no field for a pad's fabrication property
//! (`pad_prop_heatsink`, `pad_prop_fiducial_glob`, …), and every IPC edit of a
//! footprint sends the whole footprint, so a footprint that is placed, moved
//! or synced over IPC comes back without it. A single field cannot be removed
//! or changed over IPC either: KiCad 10.0.8 refuses a `Field` item
//! (`PCB_FIELD_T … unhandled`) and ignores a `BoardText` sent for a field's
//! id. What the IPC does offer is `RevertDocument`: KiCad loads the saved file
//! again. So these tools save the open board, edit its file, and have KiCad
//! revert to it; with no KiCad holding the board they edit the file alone.

use crate::mcp::protocol::CallToolResult;
use crate::tool;
use crate::tools::{
    pcb_board::{attempt_ipc_write, BoardWrite},
    BoardAccess, ToolContext, ToolDef,
};
use anyhow::{anyhow, bail, Context, Result};
use konnect_sexp::writer::{
    apply_edits, find_direct_child_blocks, read_consistent, write_atomic_if_unchanged,
    write_atomic_if_unchanged_under_editor, SexpEdit,
};
use konnect_sexp::SexpNode;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Pad tokens a library footprint owns and an IPC placement can lose, in the
/// order KiCad writes them.
const PAD_TOKENS: &[&str] = &[
    "property",
    "solder_mask_margin",
    "solder_paste_margin",
    "solder_paste_margin_ratio",
    "clearance",
    "zone_connect",
    "thermal_bridge_width",
    "thermal_bridge_angle",
    "thermal_gap",
];

/// Footprint-level overrides a library footprint owns, in KiCad's order.
const FOOTPRINT_TOKENS: &[&str] = &[
    "solder_mask_margin",
    "solder_paste_margin",
    "solder_paste_margin_ratio",
    "solder_paste_ratio",
    "clearance",
    "zone_connect",
];

/// Children of a placed footprint that a footprint-level override goes ahead of.
const FOOTPRINT_ANCHORS: &[&str] = &[
    "attr",
    "fp_text",
    "fp_line",
    "fp_rect",
    "fp_circle",
    "fp_arc",
    "fp_poly",
    "fp_curve",
    "pad",
    "zone",
    "group",
    "model",
];

/// The fields every footprint has; KiCad does not let them go.
const MANDATORY_FIELDS: &[&str] = &["Reference", "Value", "Datasheet", "Description"];

/// How many changes a response lists; the rest are counted.
const LISTED_ENTRIES: usize = 40;

/// Pad positions of a placed footprint and its library copy agree within this.
const POSITION_TOLERANCE_MM: f64 = 0.005;

/// What one pass over a board's text would change.
#[derive(Debug, Default)]
struct FilePlan {
    edits: Vec<SexpEdit>,
    changes: Vec<Value>,
    kept: Vec<Value>,
    diagnostics: Vec<Value>,
    footprints_checked: usize,
    /// A diagnostic that makes the whole plan unusable (a named reference that
    /// is not on the board): nothing is edited.
    conflict: bool,
    /// The plan describes a rewrite, not a difference: planning the edited
    /// board again names the same footprints, so "nothing is left to do"
    /// cannot be the check that the edit took.
    repeats: bool,
}

impl FilePlan {
    fn revision(&self, tool: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(tool.as_bytes());
        hasher.update([0]);
        hasher.update(
            serde_json::to_string(&self.changes)
                .unwrap_or_default()
                .as_bytes(),
        );
        format!("{:x}", hasher.finalize())
    }
}

type Planner = Arc<dyn Fn(&str) -> Result<FilePlan> + Send + Sync>;

pub(crate) fn tools() -> Vec<ToolDef> {
    vec![
        tool!(
            "restore_library_pad_data",
            "Give placed footprints back what their library footprints define and an IPC placement, \
             move or schematic sync loses: each pad's fabrication property (heatsink, fiducial, \
             BGA, …), zone connection, clearance, mask and paste margins and thermal-spoke \
             settings, and the footprint's own clearance, margin and zone-connection overrides. \
             Only what the library has and the board lacks is added; a value the board already \
             holds is kept and reported. Defaults to a dry run; apply requires its plan revision. \
             KiCad's IPC API cannot carry a pad's fabrication property, so the apply saves the \
             open board, edits the saved file and has KiCad revert to it: unsaved edits are saved \
             and KiCad's undo history ends. With no KiCad holding the board, the file alone is \
             edited. Run it after the last IPC edit of the footprints concerned: a later IPC edit \
             of a footprint drops its pads' fabrication property again.",
            json!({
                "type": "object",
                "properties": {
                    "board": {
                        "type": "string",
                        "description": ".kicad_pcb path, open in KiCad or closed"
                    },
                    "references": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional exact reference allowlist; omitted means every footprint"
                    },
                    "dry_run": {
                        "type": "boolean",
                        "default": true,
                        "description": "Plan and report without changing anything"
                    },
                    "expected_plan_revision": {
                        "type": "string",
                        "description": "Required for apply; the revision the latest dry run returned"
                    }
                },
                "required": ["board"],
                "additionalProperties": false
            }),
            |args, ctx| async move { handle_restore_library_pad_data(args, ctx).await }
        )
        .with_board_access(BoardAccess::LivePreferredWithFallback),
        tool!(
            "remove_footprint_fields",
            "Remove one named field from footprints placed on the board (for example a \
             KiLib_Generator field left with a wrong value), on every footprint or on the named \
             references. Reference, Value, Datasheet and Description cannot be removed. Defaults \
             to a dry run; apply requires its plan revision. KiCad's IPC API cannot remove a \
             field, so the apply saves the open board, edits the saved file and has KiCad revert \
             to it: unsaved edits are saved and KiCad's undo history ends. With no KiCad holding \
             the board, the file alone is edited. A field the schematic's symbol has comes back \
             with the next update_pcb_from_schematic.",
            json!({
                "type": "object",
                "properties": {
                    "board": {
                        "type": "string",
                        "description": ".kicad_pcb path, open in KiCad or closed"
                    },
                    "field": {
                        "type": "string",
                        "description": "Exact field name, e.g. 'KiLib_Generator'"
                    },
                    "references": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional exact reference allowlist; omitted means every footprint"
                    },
                    "dry_run": {
                        "type": "boolean",
                        "default": true,
                        "description": "Plan and report without changing anything"
                    },
                    "expected_plan_revision": {
                        "type": "string",
                        "description": "Required for apply; the revision the latest dry run returned"
                    }
                },
                "required": ["board", "field"],
                "additionalProperties": false
            }),
            |args, ctx| async move { handle_remove_footprint_fields(args, ctx).await }
        )
        .with_board_access(BoardAccess::LivePreferredWithFallback),
        tool!(
            "set_board_stackup",
            "Write the board's physical stackup (Board Setup > Board Stackup): the copper layers \
             and the dielectrics between them, top to bottom, with thickness, material, εr and \
             loss tangent, the solder mask, the copper finish and impedance control. The whole \
             stackup is replaced, and the board thickness becomes the stack's sum. The copper \
             layers must be the board's own, in its order; layers are not added or removed. \
             Defaults to a dry run; apply requires its plan revision. KiCad 10 does not implement \
             UpdateBoardStackup over IPC, so the apply saves the open board, edits the saved file \
             and has KiCad revert to it: unsaved edits are saved and KiCad's undo history ends. \
             With no KiCad holding the board, the file alone is edited. Read it back with \
             get_board_stackup.",
            json!({
                "type": "object",
                "properties": {
                    "board": {
                        "type": "string",
                        "description": ".kicad_pcb path, open in KiCad or closed"
                    },
                    "layers": {
                        "type": "array",
                        "description": "Copper and dielectric layers in turn from F.Cu to B.Cu",
                        "items": {
                            "type": "object",
                            "properties": {
                                "copper": { "type": "string", "description": "A copper layer's name, e.g. 'In1.Cu'; leave out for a dielectric" },
                                "dielectric": { "type": "string", "enum": ["prepreg", "core"], "description": "A dielectric's kind; leave out for copper" },
                                "thickness_mm": { "type": "number", "exclusiveMinimum": 0, "maximum": 10 },
                                "material": { "type": "string", "description": "Dielectric only, e.g. '3313' or 'FR4'" },
                                "epsilon_r": { "type": "number", "minimum": 1, "description": "Dielectric only" },
                                "loss_tangent": { "type": "number", "minimum": 0, "description": "Dielectric only" }
                            },
                            "required": ["thickness_mm"],
                            "additionalProperties": false
                        }
                    },
                    "mask_thickness_mm": { "type": "number", "minimum": 0, "maximum": 1, "default": 0.01, "description": "Solder mask on each side" },
                    "finish": { "type": "string", "default": "None", "description": "KiCad's finish name, e.g. 'ENIG' or 'HAL lead-free'" },
                    "impedance_controlled": { "type": "boolean", "default": false },
                    "dry_run": { "type": "boolean", "default": true, "description": "Plan and report without changing anything" },
                    "expected_plan_revision": { "type": "string", "description": "Required for apply; the revision the latest dry run returned" }
                },
                "required": ["board", "layers"],
                "additionalProperties": false
            }),
            |args, ctx| async move { handle_set_board_stackup(args, ctx).await }
        )
        .with_board_access(BoardAccess::LivePreferredWithFallback),
        tool!(
            "set_board_solder_mask",
            "Set the board's own solder-mask values (Board Setup > Solder Mask/Paste): the \
             mask's expansion round every pad that carries no margin of its own \
             (pad_to_mask_clearance) and the narrowest web of mask KiCad keeps between two \
             openings (solder_mask_min_width). A value left out stays as it is; pads and \
             footprints with a margin of their own keep it. Defaults to a dry run; apply \
             requires its plan revision. KiCad 10's IPC API does not carry these values, so the \
             apply saves the open board, edits the saved file and has KiCad revert to it: \
             unsaved edits are saved and KiCad's undo history ends. With no KiCad holding the \
             board, the file alone is edited. Refill the zones and plot again afterwards: the \
             mask layers follow the values.",
            json!({
                "type": "object",
                "properties": {
                    "board": {
                        "type": "string",
                        "description": ".kicad_pcb path, open in KiCad or closed"
                    },
                    "pad_to_mask_clearance_mm": {
                        "type": "number", "minimum": -1, "maximum": 2,
                        "description": "Mask expansion round a pad in mm; 0 opens the mask at the pad's own size"
                    },
                    "solder_mask_min_width_mm": {
                        "type": "number", "minimum": 0, "maximum": 1,
                        "description": "Narrowest web of mask between two openings in mm; 0 keeps every web"
                    },
                    "dry_run": { "type": "boolean", "default": true, "description": "Plan and report without changing anything" },
                    "expected_plan_revision": { "type": "string", "description": "Required for apply; the revision the latest dry run returned" }
                },
                "required": ["board"],
                "additionalProperties": false
            }),
            |args, ctx| async move { handle_set_board_solder_mask(args, ctx).await }
        )
        .with_board_access(BoardAccess::LivePreferredWithFallback),
        tool!(
            "set_board_title_block",
            "Set the title, date, revision and company of the board's title block (KiCad's Page \
             Settings); the Gerber job file takes the revision from it. Fields left out and the \
             comments stay; an empty text clears a field. Defaults to a dry run; apply requires \
             its plan revision. The apply saves the open board, edits the saved file and has \
             KiCad revert to it: unsaved edits are saved and KiCad's undo history ends. With no \
             KiCad holding the board, the file alone is edited. set_schematic_title_block does \
             the same for a sheet.",
            {
                let mut properties = crate::tools::title_block::schema_properties();
                properties["board"] = json!({
                    "type": "string",
                    "description": ".kicad_pcb path, open in KiCad or closed"
                });
                properties["dry_run"] = json!({
                    "type": "boolean", "default": true,
                    "description": "Plan and report without changing anything"
                });
                properties["expected_plan_revision"] = json!({
                    "type": "string",
                    "description": "Required for apply; the revision the latest dry run returned"
                });
                json!({
                    "type": "object",
                    "properties": properties,
                    "required": ["board"],
                    "additionalProperties": false
                })
            },
            |args, ctx| async move { handle_set_board_title_block(args, ctx).await }
        )
        .with_board_access(BoardAccess::LivePreferredWithFallback),
    ]
}

// ─── Handlers ───────────────────────────────────────────────────────────────

struct CommonArgs {
    board: PathBuf,
    references: Option<BTreeSet<String>>,
    dry_run: bool,
    expected_revision: Option<String>,
    /// Apply the plan this call makes itself, with no reviewed revision: only
    /// for a caller inside Konnect that has just changed the board.
    apply_own_plan: bool,
}

fn invalid_argument(field: &str, reason: impl Into<String>) -> CallToolResult {
    let reason = reason.into();
    CallToolResult::error_kind(
        crate::mcp::error::ToolErrorKind::InvalidArgument {
            field: field.to_string(),
            reason: reason.clone(),
        },
        format!("Argument '{field}' is invalid: {reason}"),
    )
}

fn parse_common_args(args: &Value) -> Result<std::result::Result<CommonArgs, CallToolResult>> {
    let board = crate::tools::get_path(args, "board")?;
    let dry_run = args["dry_run"].as_bool().unwrap_or(true);
    let expected_revision = args["expected_plan_revision"].as_str().map(str::to_string);
    if !dry_run && expected_revision.is_none() {
        return Ok(Err(invalid_argument(
            "expected_plan_revision",
            "required when dry_run is false",
        )));
    }
    if !board.is_file() {
        return Ok(Err(CallToolResult::error_kind(
            crate::mcp::error::ToolErrorKind::FileNotFound {
                path: board.display().to_string(),
            },
            format!("Board file not found: {}", board.display()),
        )));
    }
    let references = match &args["references"] {
        Value::Null => None,
        Value::Array(items) => {
            let mut set = BTreeSet::new();
            for item in items {
                match item.as_str().map(str::trim) {
                    Some(reference) if !reference.is_empty() => {
                        set.insert(reference.to_string());
                    }
                    _ => {
                        return Ok(Err(invalid_argument(
                            "references",
                            "every entry must be a non-empty reference designator",
                        )))
                    }
                }
            }
            if set.is_empty() {
                return Ok(Err(invalid_argument(
                    "references",
                    "an empty list selects nothing; omit it to select every footprint",
                )));
            }
            Some(set)
        }
        _ => {
            return Ok(Err(invalid_argument(
                "references",
                "must be an array of reference designators",
            )))
        }
    };
    Ok(Ok(CommonArgs {
        board,
        references,
        dry_run,
        expected_revision,
        apply_own_plan: false,
    }))
}

async fn handle_restore_library_pad_data(
    args: &Value,
    ctx: &ToolContext,
) -> Result<CallToolResult> {
    let common = match parse_common_args(args)? {
        Ok(common) => common,
        Err(result) => return Ok(result),
    };
    let board_path = common.board.clone();
    let references = common.references.clone();
    let planner: Planner = Arc::new(move |board: &str| {
        let resolve = |library_id: &str| {
            crate::tools::pcb_components::resolve_footprint_source(library_id, &board_path)
        };
        plan_restore(board, references.as_ref(), &resolve)
    });
    run_saved_board_edit(ctx, common, "restore_library_pad_data", planner).await
}

async fn handle_remove_footprint_fields(args: &Value, ctx: &ToolContext) -> Result<CallToolResult> {
    let common = match parse_common_args(args)? {
        Ok(common) => common,
        Err(result) => return Ok(result),
    };
    let field = match args["field"].as_str() {
        Some(field) if !field.trim().is_empty() => field.to_string(),
        _ => return Ok(invalid_argument("field", "must be a non-empty field name")),
    };
    if MANDATORY_FIELDS.contains(&field.as_str()) {
        return Ok(invalid_argument(
            "field",
            format!("'{field}' is one of the fields every footprint has and cannot be removed"),
        ));
    }
    let references = common.references.clone();
    let planner: Planner =
        Arc::new(move |board: &str| plan_field_removal(board, &field, references.as_ref()));
    run_saved_board_edit(ctx, common, "remove_footprint_fields", planner).await
}

/// For `update_pcb_from_schematic`, which has just rewritten footprints over
/// IPC: restore every footprint's library pad data, applying the plan this
/// makes itself, and hand back the report (or why it could not be done).
pub(crate) async fn restore_after_ipc_rewrite(ctx: &ToolContext, board: &Path) -> Value {
    let board_path = board.to_path_buf();
    let planner: Planner = Arc::new(move |content: &str| {
        let resolve = |library_id: &str| {
            crate::tools::pcb_components::resolve_footprint_source(library_id, &board_path)
        };
        plan_restore(content, None, &resolve)
    });
    let common = CommonArgs {
        board: board.to_path_buf(),
        references: None,
        dry_run: false,
        expected_revision: None,
        apply_own_plan: true,
    };
    match run_saved_board_edit(ctx, common, "restore_library_pad_data", planner).await {
        Ok(result) => {
            let text = result
                .content
                .iter()
                .find_map(|content| match content {
                    crate::mcp::protocol::ToolContent::Text { text } => Some(text.clone()),
                    _ => None,
                })
                .unwrap_or_default();
            if result.is_error {
                json!({ "status": "failed", "message": text })
            } else {
                serde_json::from_str(&text)
                    .unwrap_or_else(|_| json!({ "status": "failed", "message": text }))
            }
        }
        Err(error) => json!({ "status": "failed", "message": format!("{error:#}") }),
    }
}

/// Plan against the live board (or the file when no KiCad holds it) and, for
/// an apply, save, edit the file, and have KiCad load it again.
async fn run_saved_board_edit(
    ctx: &ToolContext,
    common: CommonArgs,
    tool: &'static str,
    planner: Planner,
) -> Result<CallToolResult> {
    let CommonArgs {
        board,
        dry_run,
        expected_revision,
        apply_own_plan,
        ..
    } = common;

    let live_board = board.clone();
    let live_planner = planner.clone();
    let live_expected = expected_revision.clone();
    let outcome = attempt_ipc_write(ctx, &board, tool, move |client| {
        let document = client.find_open_board(&live_board)?;
        let live = client.save_document_to_string_in(document.clone())?;
        let plan = live_planner(&live)?;
        let revision = plan.revision(tool);
        if let Some(early) =
            early_response(&plan, &revision, dry_run, &live_expected, apply_own_plan, "live")
        {
            return Ok(early);
        }

        client
            .save_document_in(document.clone())
            .context("KiCad did not save the open board; nothing was changed")?;
        edit_board_file(&live_board, &live_planner, tool, &revision, true)?;
        client.revert_document_in(document.clone()).with_context(|| {
            format!(
                "The board file {} was edited, but KiCad did not load it again. Use File > \
                 Revert in the PCB editor before any other edit there: KiCad still holds the \
                 board as it was, and its next save would undo this change",
                live_board.display()
            )
        })?;
        let reloaded = client
            .save_document_to_string_in(document)
            .context("the board file was edited and KiCad reverted to it, but its reloaded copy could not be read back")?;
        let mut remaining = live_planner(&reloaded)?;
        if plan.repeats {
            // A rewrite is held to what it wrote: every footprint is still
            // there and its pads are as many as its library copy's.
            let rewritten = remaining.changes.len();
            remaining
                .changes
                .retain(|change| change["pads_before"] != change["pads_after"]);
            if rewritten != plan.changes.len() {
                remaining.changes.push(json!({
                    "message": format!(
                        "{} footprints were rewritten and {rewritten} are found after the reload",
                        plan.changes.len()
                    )
                }));
            }
        }
        let mut body = plan_body(&plan, &revision, "applied", "live");
        body["saved"] = json!(true);
        body["reloaded_in_kicad"] = json!(true);
        body["remaining_after_reload"] = json!(remaining.changes.len());
        body["undo"] = json!(
            "KiCad's undo history ended with the reload; the change is in the saved file \
             (version control is the way back)."
        );
        if !remaining.changes.is_empty() {
            return Ok(CallToolResult::error(format!(
                "The board file was edited and KiCad loaded it again, but {} planned change(s) \
                 still show on the reloaded board; inspect it before relying on the result. {}",
                remaining.changes.len(),
                body
            )));
        }
        Ok(CallToolResult::json(&body))
    })
    .await?;

    Ok(match outcome {
        BoardWrite::Ipc(result) => result,
        BoardWrite::Refused(result) => result,
        BoardWrite::File(reason) => {
            let content = read_consistent(&board)
                .map_err(|error| anyhow!("failed to read {}: {error}", board.display()))?;
            let plan = planner(&content)?;
            let revision = plan.revision(tool);
            if let Some(early) = early_response(
                &plan,
                &revision,
                dry_run,
                &expected_revision,
                apply_own_plan,
                "file",
            ) {
                return Ok(early);
            }
            edit_board_file(&board, &planner, tool, &revision, false)?;
            let mut body = plan_body(&plan, &revision, "applied", "file");
            body["saved"] = json!(true);
            body["reloaded_in_kicad"] = json!(false);
            body["fallback_reason"] = reason.evidence();
            body["warning"] = json!(reason.warning());
            CallToolResult::json(&body)
        }
    })
}

/// The response of a dry run, a conflict, a stale revision or a plan with
/// nothing to do; `None` when the apply goes ahead.
fn early_response(
    plan: &FilePlan,
    revision: &str,
    dry_run: bool,
    expected_revision: &Option<String>,
    apply_own_plan: bool,
    source: &str,
) -> Option<CallToolResult> {
    if plan.conflict {
        return Some(CallToolResult::json(&plan_body(
            plan, revision, "conflict", source,
        )));
    }
    if plan.changes.is_empty() {
        return Some(CallToolResult::json(&plan_body(
            plan, revision, "noop", source,
        )));
    }
    if dry_run {
        return Some(CallToolResult::json(&plan_body(
            plan, revision, "ready", source,
        )));
    }
    if !apply_own_plan && expected_revision.as_deref() != Some(revision) {
        let mut body = plan_body(plan, revision, "conflict", source);
        if let Some(diagnostics) = body["diagnostics"].as_array_mut() {
            diagnostics.push(json!({
                "code": "stale_plan_revision",
                "message": "The board, its libraries or the selection changed since the dry run; \
                            run the dry run again and apply its new plan revision."
            }));
        }
        return Some(CallToolResult::json(&body));
    }
    None
}

fn plan_body(plan: &FilePlan, revision: &str, status: &str, source: &str) -> Value {
    json!({
        "status": status,
        "source": source,
        "plan_revision": revision,
        "counts": {
            "footprints_checked": plan.footprints_checked,
            "changes": plan.changes.len(),
            "kept_board_values": plan.kept.len(),
        },
        // A board-wide plan can run to hundreds of entries; the counts above
        // and the revision cover them all, the listing shows the first.
        "changes": listed(&plan.changes),
        "changes_omitted": plan.changes.len().saturating_sub(LISTED_ENTRIES),
        "kept_board_values": listed(&plan.kept),
        "kept_board_values_omitted": plan.kept.len().saturating_sub(LISTED_ENTRIES),
        "diagnostics": plan.diagnostics,
    })
}

fn listed(entries: &[Value]) -> &[Value] {
    &entries[..entries.len().min(LISTED_ENTRIES)]
}

/// Apply the plan to the saved file: read it, plan it again (it must be the
/// plan that was reviewed), write it only if nobody changed it meanwhile, and
/// check that nothing is left to do.
fn edit_board_file(
    board: &Path,
    planner: &Planner,
    tool: &str,
    expected_revision: &str,
    editor_holds_it: bool,
) -> Result<()> {
    let content = read_consistent(board)
        .map_err(|error| anyhow!("failed to read {}: {error}", board.display()))?;
    let plan = planner(&content)?;
    if plan.conflict || plan.revision(tool) != expected_revision {
        bail!(
            "The saved board file {} plans differently from the board the plan was made on; \
             nothing was changed. Run the dry run again.",
            board.display()
        );
    }
    let repeats = plan.repeats;
    let updated = apply_edits(content.clone(), plan.edits);
    let root = konnect_sexp::parse_sexp(&updated).map_err(|error| {
        anyhow!("the edited board would not parse ({error}); nothing was changed")
    })?;
    if root.head() != Some("kicad_pcb") {
        bail!("the edited board would not be a (kicad_pcb …) form; nothing was changed");
    }
    let after = planner(&updated)?;
    if !repeats && !after.changes.is_empty() {
        bail!(
            "the edit would leave {} planned change(s) undone; nothing was changed",
            after.changes.len()
        );
    }
    // With the board open in KiCad, the caller has just made KiCad save it
    // and makes it revert to the file next: the one case a file under an
    // editor's lock may be written.
    let written = if editor_holds_it {
        write_atomic_if_unchanged_under_editor(board, &content, &updated)
    } else {
        write_atomic_if_unchanged(board, &content, &updated)
    };
    written.map_err(|error| anyhow!("failed to write {}: {error}", board.display()))?;
    Ok(())
}

// ─── Reading the board ──────────────────────────────────────────────────────

struct PlacedFootprint<'a> {
    /// Byte offset of the footprint block in the board.
    start: usize,
    text: &'a str,
    library_id: String,
    reference: String,
}

fn placed_footprints(board: &str) -> Result<Vec<PlacedFootprint<'_>>> {
    let mut footprints = Vec::new();
    for (start, end) in find_direct_child_blocks(board, "kicad_pcb") {
        let text = &board[start..end];
        if block_head(text) != "footprint" {
            continue;
        }
        let node = konnect_sexp::parse_sexp(text)
            .map_err(|error| anyhow!("a footprint on the board does not parse: {error}"))?;
        let library_id = node
            .get(1)
            .and_then(SexpNode::as_str)
            .unwrap_or_default()
            .to_string();
        let reference = node
            .find_all("property")
            .into_iter()
            .find(|property| property.get(1).and_then(SexpNode::as_str) == Some("Reference"))
            .and_then(|property| property.get(2))
            .and_then(SexpNode::as_str)
            .unwrap_or_default()
            .to_string();
        footprints.push(PlacedFootprint {
            start,
            text,
            library_id,
            reference,
        });
    }
    Ok(footprints)
}

/// The tag of an S-expression block's text, `pad` for `(pad "1" …)`.
fn block_head(text: &str) -> &str {
    text.strip_prefix('(')
        .unwrap_or("")
        .split(|c: char| c.is_whitespace() || c == '(' || c == ')')
        .next()
        .unwrap_or("")
}

/// Diagnostics for named references the board does not have; they make the
/// plan a conflict.
fn missing_reference_diagnostics(
    footprints: &[PlacedFootprint<'_>],
    references: Option<&BTreeSet<String>>,
) -> Vec<Value> {
    let Some(references) = references else {
        return Vec::new();
    };
    let present: BTreeSet<&str> = footprints.iter().map(|f| f.reference.as_str()).collect();
    references
        .iter()
        .filter(|reference| !present.contains(reference.as_str()))
        .map(|reference| {
            json!({
                "code": "reference_not_found",
                "reference": reference,
                "message": format!("footprint reference '{reference}' is not on the board"),
            })
        })
        .collect()
}

fn selected(references: Option<&BTreeSet<String>>, reference: &str) -> bool {
    references.is_none_or(|set| set.contains(reference))
}

// ─── Restoring library pad data ─────────────────────────────────────────────

#[derive(Debug, Clone)]
struct PadTokens {
    number: String,
    x: f64,
    y: f64,
    /// Tag to the token's text as the file has it, `(zone_connect 2)`.
    tokens: BTreeMap<&'static str, String>,
    /// Type, shape, size and layers: what tells apart pads that share a
    /// number and a place (an exposed pad and the paste apertures over it).
    kind: String,
}

#[derive(Debug, Clone, Default)]
struct LibraryData {
    pads: Vec<PadTokens>,
    footprint_tokens: BTreeMap<&'static str, String>,
}

fn known_tag(tags: &'static [&'static str], head: &str) -> Option<&'static str> {
    tags.iter().copied().find(|tag| *tag == head)
}

/// The tokens of `tags` among the direct children of the `parent` block.
fn direct_tokens(
    text: &str,
    parent: &str,
    tags: &'static [&'static str],
) -> BTreeMap<&'static str, String> {
    let mut tokens = BTreeMap::new();
    for (start, end) in find_direct_child_blocks(text, parent) {
        let child = &text[start..end];
        if let Some(tag) = known_tag(tags, block_head(child)) {
            tokens
                .entry(tag)
                .or_insert_with(|| child.trim().to_string());
        }
    }
    tokens
}

fn pad_tokens(pad_text: &str) -> Result<PadTokens> {
    let node = konnect_sexp::parse_sexp(pad_text)
        .map_err(|error| anyhow!("a pad does not parse: {error}"))?;
    let at = node.find("at");
    Ok(PadTokens {
        number: node
            .get(1)
            .and_then(SexpNode::as_str)
            .unwrap_or_default()
            .to_string(),
        x: at.and_then(|at| at.get_f64(1)).unwrap_or(0.0),
        y: at.and_then(|at| at.get_f64(2)).unwrap_or(0.0),
        tokens: direct_tokens(pad_text, "pad", PAD_TOKENS),
        kind: {
            let word = |index: usize| {
                node.get(index)
                    .and_then(SexpNode::as_str)
                    .unwrap_or_default()
                    .to_string()
            };
            let list = |tag: &str| {
                node.find(tag)
                    .and_then(SexpNode::children)
                    .map(|children| {
                        children
                            .iter()
                            .skip(1)
                            .map(|child| match child.as_str() {
                                Some(text) => match text.parse::<f64>() {
                                    Ok(number) => format!("{number:.4}"),
                                    Err(_) => text.to_string(),
                                },
                                None => String::new(),
                            })
                            .collect::<Vec<_>>()
                            .join(",")
                    })
                    .unwrap_or_default()
            };
            format!(
                "{} {} [{}] [{}]",
                word(2),
                word(3),
                list("size"),
                list("layers")
            )
        },
    })
}

fn parse_library_data(source: &str) -> Result<LibraryData> {
    let mut data = LibraryData {
        footprint_tokens: direct_tokens(source, "footprint", FOOTPRINT_TOKENS),
        ..LibraryData::default()
    };
    if data.footprint_tokens.is_empty() && find_direct_child_blocks(source, "footprint").is_empty()
    {
        // A pre-KiCad-6 `(module …)` library file.
        data.footprint_tokens = direct_tokens(source, "module", FOOTPRINT_TOKENS);
        for (start, end) in find_direct_child_blocks(source, "module") {
            if block_head(&source[start..end]) == "pad" {
                data.pads.push(pad_tokens(&source[start..end])?);
            }
        }
        return Ok(data);
    }
    for (start, end) in find_direct_child_blocks(source, "footprint") {
        if block_head(&source[start..end]) == "pad" {
            data.pads.push(pad_tokens(&source[start..end])?);
        }
    }
    Ok(data)
}

/// Whether two tokens of one tag say the same thing, however they are spaced
/// and however a number is written (`0.50` and `0.5`).
fn same_token(a: &str, b: &str) -> bool {
    let squeeze = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    if squeeze(a) == squeeze(b) {
        return true;
    }
    match (konnect_sexp::parse_sexp(a), konnect_sexp::parse_sexp(b)) {
        (Ok(a), Ok(b)) => match (a.get_f64(1), b.get_f64(1)) {
            (Some(a), Some(b)) => (a - b).abs() < 1e-9,
            _ => false,
        },
        _ => false,
    }
}

/// The text to put in at `anchor` so that `tokens` stand ahead of the block
/// there, each on a line of its own when the board is written that way.
fn insertion_ahead_of(content: &str, anchor: usize, tokens: &[String]) -> String {
    let line_start = content[..anchor].rfind('\n').map_or(0, |index| index + 1);
    let indent = &content[line_start..anchor];
    let own_line = indent.chars().all(|c| c == ' ' || c == '\t');
    let mut text = String::new();
    for token in tokens {
        text.push_str(token);
        if own_line {
            text.push('\n');
            text.push_str(indent);
        } else {
            text.push(' ');
        }
    }
    text
}

fn mirror(mode: usize, x: f64, y: f64) -> (f64, f64) {
    match mode {
        1 => (-x, y),
        2 => (x, -y),
        _ => (x, y),
    }
}

fn near(a: (f64, f64), b: (f64, f64)) -> bool {
    (a.0 - b.0).abs() <= POSITION_TOLERANCE_MM && (a.1 - b.1).abs() <= POSITION_TOLERANCE_MM
}

/// The library pad a placed pad is a copy of. A number that names one pad on
/// both sides decides it; pads that share a number (thermal vias, unnumbered
/// holes) are told apart by where they sit, in the footprint's own frame, as
/// placed or mirrored by a flip to the back.
fn matching_library_pad<'a>(
    pad: &PadTokens,
    board_pads: &[PadTokens],
    library: &'a [PadTokens],
    mode: usize,
) -> Option<&'a PadTokens> {
    let same_number: Vec<&PadTokens> = library
        .iter()
        .filter(|candidate| candidate.number == pad.number)
        .collect();
    let on_board = board_pads
        .iter()
        .filter(|other| other.number == pad.number)
        .count();
    if same_number.len() == 1 && on_board == 1 {
        return Some(same_number[0]);
    }
    let here = mirror(mode, pad.x, pad.y);
    let at_position: Vec<&PadTokens> = same_number
        .into_iter()
        .filter(|candidate| near(here, (candidate.x, candidate.y)))
        .collect();
    if at_position.len() <= 1 {
        return at_position.first().copied();
    }
    // Several library pads of this number at this place: the one of the same
    // make, or any of them when they all carry the same data.
    let same_kind: Vec<&PadTokens> = at_position
        .iter()
        .copied()
        .filter(|candidate| candidate.kind == pad.kind)
        .collect();
    if same_kind.len() == 1 {
        return Some(same_kind[0]);
    }
    at_position
        .iter()
        .all(|candidate| candidate.tokens == at_position[0].tokens)
        .then_some(at_position[0])
}

fn plan_restore(
    board: &str,
    references: Option<&BTreeSet<String>>,
    resolve: &dyn Fn(&str) -> Result<String>,
) -> Result<FilePlan> {
    let footprints = placed_footprints(board)?;
    let mut plan = FilePlan {
        diagnostics: missing_reference_diagnostics(&footprints, references),
        ..FilePlan::default()
    };
    if !plan.diagnostics.is_empty() {
        plan.conflict = true;
        return Ok(plan);
    }

    let mut libraries: BTreeMap<String, Option<LibraryData>> = BTreeMap::new();
    for footprint in &footprints {
        if !selected(references, &footprint.reference) {
            continue;
        }
        plan.footprints_checked += 1;
        if !footprint.library_id.contains(':') {
            // A footprint with no library link has nothing to be restored from.
            continue;
        }
        let library = libraries
            .entry(footprint.library_id.clone())
            .or_insert_with(|| {
                match resolve(&footprint.library_id).and_then(|source| parse_library_data(&source))
                {
                    Ok(data) => Some(data),
                    Err(error) => {
                        plan.diagnostics.push(json!({
                            "code": "library_footprint_unavailable",
                            "library_id": footprint.library_id,
                            "message": format!(
                                "{} cannot be read, so its footprints are left as they are: {error:#}",
                                footprint.library_id
                            ),
                        }));
                        None
                    }
                }
            });
        let Some(library) = library.as_ref() else {
            continue;
        };
        restore_one_footprint(footprint, library, board, &mut plan)?;
    }
    Ok(plan)
}

fn restore_one_footprint(
    footprint: &PlacedFootprint<'_>,
    library: &LibraryData,
    board: &str,
    plan: &mut FilePlan,
) -> Result<()> {
    let children = find_direct_child_blocks(footprint.text, "footprint");

    // The footprint's own overrides.
    let have = direct_tokens(footprint.text, "footprint", FOOTPRINT_TOKENS);
    let mut missing = Vec::new();
    for tag in FOOTPRINT_TOKENS {
        let Some(wanted) = library.footprint_tokens.get(tag) else {
            continue;
        };
        match have.get(tag) {
            None => missing.push(wanted.clone()),
            Some(held) if !same_token(held, wanted) => plan.kept.push(json!({
                "reference": footprint.reference,
                "token": tag,
                "board": held,
                "library": wanted,
            })),
            Some(_) => {}
        }
    }
    if !missing.is_empty() {
        let anchor = children
            .iter()
            .find(|(start, end)| {
                FOOTPRINT_ANCHORS.contains(&block_head(&footprint.text[*start..*end]))
            })
            .map(|(start, _)| footprint.start + start);
        match anchor {
            Some(anchor) => {
                plan.edits.push(SexpEdit::insert(
                    anchor,
                    insertion_ahead_of(board, anchor, &missing),
                ));
                plan.changes.push(json!({
                    "reference": footprint.reference,
                    "library_id": footprint.library_id,
                    "added": missing,
                }));
            }
            None => plan.diagnostics.push(json!({
                "code": "no_place_for_override",
                "reference": footprint.reference,
                "message": format!(
                    "{} has no attributes, graphics or pads to put its overrides ahead of; left as it is",
                    footprint.reference
                ),
            })),
        }
    }

    // Its pads.
    let pad_ranges: Vec<(usize, usize)> = children
        .iter()
        .copied()
        .filter(|(start, end)| block_head(&footprint.text[*start..*end]) == "pad")
        .collect();
    let board_pads = pad_ranges
        .iter()
        .map(|(start, end)| pad_tokens(&footprint.text[*start..*end]))
        .collect::<Result<Vec<_>>>()?;
    let mode = (0..3)
        .max_by_key(|mode| {
            let hits = board_pads
                .iter()
                .filter(|pad| {
                    let here = mirror(*mode, pad.x, pad.y);
                    library.pads.iter().any(|candidate| {
                        candidate.number == pad.number && near(here, (candidate.x, candidate.y))
                    })
                })
                .count();
            // Ties go to the unmirrored reading.
            (hits, 2 - *mode)
        })
        .unwrap_or(0);

    for ((pad_start, pad_end), pad) in pad_ranges.iter().zip(&board_pads) {
        let pad_text = &footprint.text[*pad_start..*pad_end];
        let Some(source) = matching_library_pad(pad, &board_pads, &library.pads, mode) else {
            if library
                .pads
                .iter()
                .any(|candidate| candidate.number == pad.number && !candidate.tokens.is_empty())
            {
                plan.diagnostics.push(json!({
                    "code": "pad_not_matched",
                    "reference": footprint.reference,
                    "pad": pad.number,
                    "message": format!(
                        "pad '{}' of {} at ({}, {}) has no single library pad at its place; left as it is",
                        pad.number, footprint.reference, pad.x, pad.y
                    ),
                }));
            }
            continue;
        };
        let pad_children = find_direct_child_blocks(pad_text, "pad");
        let anchor_of = |tag: &str| {
            pad_children
                .iter()
                .find(|(start, end)| block_head(&pad_text[*start..*end]) == tag)
                .map(|(start, _)| footprint.start + pad_start + start)
        };
        let mut ahead_of_layers = Vec::new();
        let mut ahead_of_uuid = Vec::new();
        for tag in PAD_TOKENS {
            let Some(wanted) = source.tokens.get(tag) else {
                continue;
            };
            match pad.tokens.get(tag) {
                None if *tag == "property" => ahead_of_layers.push(wanted.clone()),
                None => ahead_of_uuid.push(wanted.clone()),
                Some(held) if !same_token(held, wanted) => plan.kept.push(json!({
                    "reference": footprint.reference,
                    "pad": pad.number,
                    "token": tag,
                    "board": held,
                    "library": wanted,
                })),
                Some(_) => {}
            }
        }
        let mut added = Vec::new();
        for (tokens, tag) in [(ahead_of_layers, "layers"), (ahead_of_uuid, "uuid")] {
            if tokens.is_empty() {
                continue;
            }
            // A pad always has its layers; one written before KiCad 8 has no uuid.
            let Some(anchor) = anchor_of(tag).or_else(|| anchor_of("layers")) else {
                plan.diagnostics.push(json!({
                    "code": "no_place_in_pad",
                    "reference": footprint.reference,
                    "pad": pad.number,
                    "message": format!(
                        "pad '{}' of {} has no layers to put {} ahead of; left as it is",
                        pad.number, footprint.reference, tokens.join(" ")
                    ),
                }));
                continue;
            };
            plan.edits.push(SexpEdit::insert(
                anchor,
                insertion_ahead_of(board, anchor, &tokens),
            ));
            added.extend(tokens);
        }
        if !added.is_empty() {
            plan.changes.push(json!({
                "reference": footprint.reference,
                "library_id": footprint.library_id,
                "pad": pad.number,
                "at": [pad.x, pad.y],
                "added": added,
            }));
        }
    }
    Ok(())
}

// ─── Replacing placed footprints by their library copies ────────────────────

/// What a placed footprint takes from its library footprint when it is
/// replaced, by the tag of the child.
const REPLACED_CHILDREN: &[&str] = &[
    "descr",
    "tags",
    "solder_mask_margin",
    "solder_paste_margin",
    "solder_paste_margin_ratio",
    "solder_paste_ratio",
    "clearance",
    "zone_connect",
    "attr",
    "net_tie_pad_groups",
    "private_layers",
    "duplicate_pad_numbers_are_jumpers",
    "jumper_pad_groups",
    "fp_line",
    "fp_rect",
    "fp_circle",
    "fp_arc",
    "fp_poly",
    "fp_curve",
    "fp_text",
    "pad",
];

/// Children of a placed footprint that are the instance's own and stay.
const KEPT_BOARD_CHILDREN: &[&str] = &[
    "layer",
    "uuid",
    "at",
    "property",
    "path",
    "sheetname",
    "sheetfile",
    "locked",
    "placed",
    "units",
    "component_classes",
    "embedded_fonts",
    "model",
    "tedit",
    "tstamp",
    // KiCad's live board text (SaveDocumentToString) heads every footprint
    // with these three; the saved file does not.
    "version",
    "generator",
    "generator_version",
];

/// Children of a library footprint that describe the file, not the part.
const LIBRARY_FILE_CHILDREN: &[&str] = &[
    "version",
    "generator",
    "generator_version",
    "layer",
    "property",
    "embedded_fonts",
    "uuid",
    "tedit",
    "tstamp",
    "at",
    "locked",
    "placed",
];

const GRAPHIC_CHILDREN: &[&str] = &[
    "fp_line",
    "fp_rect",
    "fp_circle",
    "fp_arc",
    "fp_poly",
    "fp_curve",
    "fp_text",
];

/// An angle as KiCad writes it, in (-180, 180].
fn normalized_angle(degrees: f64) -> f64 {
    let turned = degrees.rem_euclid(360.0);
    if turned > 180.0 {
        turned - 360.0
    } else {
        turned
    }
}

/// A direct child's range with the line break and indentation ahead of it,
/// when it stands on a line of its own: what to take out to remove the child.
fn with_its_line(content: &str, start: usize, end: usize) -> (usize, usize) {
    match content[..start].rfind('\n') {
        Some(newline)
            if content[newline + 1..start]
                .chars()
                .all(|c| c == ' ' || c == '\t') =>
        {
            (newline, end)
        }
        _ => (start, end),
    }
}

/// Rewrite the `(at x y [angle] [unlocked])` of a pad or text for a footprint
/// turned by `rotation`: KiCad stores a child's angle on the board, the
/// library's angle plus the footprint's.
fn turned_at(at: &str, rotation: f64) -> Result<String> {
    let inner = at
        .strip_prefix('(')
        .and_then(|rest| rest.strip_suffix(')'))
        .context("a position is not a list")?;
    let mut words = inner.split_whitespace();
    if words.next() != Some("at") {
        bail!("a position does not start with 'at'");
    }
    let x = words.next().context("a position has no x")?;
    let y = words.next().context("a position has no y")?;
    let mut angle = 0.0;
    let mut unlocked = false;
    for word in words {
        if word == "unlocked" {
            unlocked = true;
        } else {
            angle = word
                .parse::<f64>()
                .with_context(|| format!("'{word}' in a position is not an angle"))?;
        }
    }
    let angle = normalized_angle(angle + rotation);
    let mut text = format!("(at {x} {y}");
    if angle != 0.0 {
        text.push_str(&format!(" {angle}"));
    }
    if unlocked {
        text.push_str(" unlocked");
    }
    text.push(')');
    Ok(text)
}

/// A library child made ready for a placed footprint: its angle turned with
/// the footprint (pads and texts), its uuid new, a pad's net and pin data
/// from the pad it replaces.
fn placed_child(
    text: &str,
    head: &str,
    rotation: f64,
    pad_tokens: &[String],
    new_uuid: &dyn Fn() -> String,
) -> Result<String> {
    let mut edits = Vec::new();
    let mut has_uuid = false;
    let mut child_indent: Option<String> = None;
    for (start, end) in find_direct_child_blocks(text, head) {
        let child = &text[start..end];
        let line_start = text[..start].rfind('\n').map_or(0, |index| index + 1);
        let ahead = &text[line_start..start];
        if child_indent.is_none() && line_start > 0 && ahead.chars().all(|c| c == ' ' || c == '\t')
        {
            child_indent = Some(ahead.to_string());
        }
        match block_head(child) {
            "at" if head == "pad" || head == "fp_text" => {
                edits.push(SexpEdit::replace(start, end, turned_at(child, rotation)?));
            }
            "uuid" => {
                has_uuid = true;
                edits.push(SexpEdit::replace(
                    start,
                    end,
                    format!("(uuid \"{}\")", new_uuid()),
                ));
            }
            // A library pad carries no net; one copied from a board might.
            "net" | "pinfunction" | "pintype" if head == "pad" => {
                let (from, to) = with_its_line(text, start, end);
                edits.push(SexpEdit::delete(from, to));
            }
            _ => {}
        }
    }
    let mut tail: Vec<String> = pad_tokens.to_vec();
    if !has_uuid {
        tail.push(format!("(uuid \"{}\")", new_uuid()));
    }
    if !tail.is_empty() {
        let close = text.len() - 1;
        let last_line = text[..close].rfind('\n');
        match (last_line, child_indent) {
            (Some(newline), Some(indent))
                if text[newline + 1..close]
                    .chars()
                    .all(|c| c == ' ' || c == '\t') =>
            {
                let lines: String = tail
                    .iter()
                    .map(|token| format!("\n{indent}{token}"))
                    .collect();
                edits.push(SexpEdit::insert(newline, lines));
            }
            _ => {
                let words: String = tail.iter().map(|token| format!(" {token}")).collect();
                edits.push(SexpEdit::insert(close, words));
            }
        }
    }
    Ok(apply_edits(text.to_string(), edits))
}

/// The `(attr …)` of a replaced footprint: how it is mounted and what its
/// courtyard and mask may do come from the library; whether it is fitted,
/// listed and placed is the board's own.
fn merged_attr(library: Option<&str>, board: Option<&str>) -> Option<String> {
    let words = |text: Option<&str>| -> BTreeSet<String> {
        text.and_then(|text| text.strip_prefix('(')?.strip_suffix(')'))
            .map(|inner| {
                inner
                    .split_whitespace()
                    .skip(1)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    };
    let (library, board) = (words(library), words(board));
    let mut attr = Vec::new();
    for mounting in ["smd", "through_hole"] {
        if library.contains(mounting) {
            attr.push(mounting);
        }
    }
    for (flag, from_library) in [
        ("board_only", false),
        ("exclude_from_pos_files", false),
        ("exclude_from_bom", false),
        ("allow_missing_courtyard", true),
        ("dnp", false),
        ("allow_soldermask_bridges", true),
    ] {
        let source = if from_library { &library } else { &board };
        if source.contains(flag) {
            attr.push(flag);
        }
    }
    (!attr.is_empty()).then(|| format!("(attr {})", attr.join(" ")))
}

/// A library child's text set one level deeper, as the children of a placed
/// footprint stand.
fn one_level_deeper(text: &str) -> String {
    let mut lines = text.lines();
    let mut deeper = lines.next().unwrap_or_default().to_string();
    for line in lines {
        deeper.push_str("\n\t");
        deeper.push_str(line);
    }
    deeper
}

fn short_hash(text: &str) -> String {
    let squeezed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let digest = format!("{:x}", Sha256::digest(squeezed.as_bytes()));
    digest[..12].to_string()
}

struct ReplaceSelection<'a> {
    references: Option<&'a BTreeSet<String>>,
    library_ids: Option<&'a BTreeSet<String>>,
    reset_3d_models: bool,
}

fn plan_replacement(
    board: &str,
    selection: &ReplaceSelection<'_>,
    resolve: &dyn Fn(&str) -> Result<String>,
    new_uuid: &dyn Fn() -> String,
) -> Result<FilePlan> {
    let footprints = placed_footprints(board)?;
    let mut plan = FilePlan {
        diagnostics: missing_reference_diagnostics(&footprints, selection.references),
        repeats: true,
        ..FilePlan::default()
    };
    let mut libraries: BTreeMap<String, std::result::Result<String, String>> = BTreeMap::new();
    for footprint in &footprints {
        let by_reference = selection
            .references
            .is_some_and(|set| set.contains(&footprint.reference));
        let by_library = selection
            .library_ids
            .is_some_and(|set| set.contains(&footprint.library_id));
        if !by_reference && !by_library {
            continue;
        }
        plan.footprints_checked += 1;
        let source = libraries
            .entry(footprint.library_id.clone())
            .or_insert_with(|| {
                resolve(&footprint.library_id).map_err(|error| format!("{error:#}"))
            });
        let source = match source {
            Ok(source) => source.as_str(),
            Err(message) => {
                plan.diagnostics.push(json!({
                    "code": "library_footprint_unavailable",
                    "reference": footprint.reference,
                    "library_id": footprint.library_id,
                    "message": format!("{} cannot be read: {message}", footprint.library_id),
                }));
                continue;
            }
        };
        if let Err(error) = replace_one_footprint(footprint, source, selection, new_uuid, &mut plan)
        {
            plan.diagnostics.push(json!({
                "code": "footprint_not_replaceable",
                "reference": footprint.reference,
                "library_id": footprint.library_id,
                "message": format!("{} is left as it is: {error:#}", footprint.reference),
            }));
        }
    }
    if !plan.diagnostics.is_empty() {
        // Nothing is rewritten while one named footprint cannot be: the
        // caller narrows the selection or mends the cause.
        plan.conflict = true;
        plan.edits.clear();
        plan.changes.clear();
    }
    Ok(plan)
}

fn replace_one_footprint(
    footprint: &PlacedFootprint<'_>,
    library: &str,
    selection: &ReplaceSelection<'_>,
    new_uuid: &dyn Fn() -> String,
    plan: &mut FilePlan,
) -> Result<()> {
    let text = footprint.text;
    let children = find_direct_child_blocks(text, "footprint");
    let child = |range: &(usize, usize)| &text[range.0..range.1];

    // What the placed footprint is: front side only, with nothing this
    // rewrite would lose or leave dangling.
    let mut rotation = 0.0;
    let mut indent = "\t\t".to_string();
    for (index, range) in children.iter().enumerate() {
        let head = block_head(child(range));
        if index == 0 {
            let line_start = text[..range.0].rfind('\n').map_or(0, |at| at + 1);
            let ahead = &text[line_start..range.0];
            if line_start > 0 && ahead.chars().all(|c| c == ' ' || c == '\t') {
                indent = ahead.to_string();
            }
        }
        match head {
            "layer" => {
                let layer = konnect_sexp::parse_sexp(child(range))
                    .ok()
                    .and_then(|node| node.get(1).and_then(SexpNode::as_str).map(str::to_string))
                    .unwrap_or_default();
                if layer != "F.Cu" {
                    bail!(
                        "it is on {layer}, and a library copy is written for the front side only"
                    );
                }
            }
            "at" => {
                rotation = konnect_sexp::parse_sexp(child(range))
                    .ok()
                    .and_then(|node| node.get_f64(3))
                    .unwrap_or(0.0);
            }
            head if REPLACED_CHILDREN.contains(&head) || KEPT_BOARD_CHILDREN.contains(&head) => {}
            other => bail!("the placed footprint holds '{other}', which this rewrite cannot carry"),
        }
    }

    // What the library gives.
    let library_children = find_direct_child_blocks(library, "footprint");
    if library_children.is_empty() {
        bail!("its library file is not a (footprint …) of KiCad 6 or later");
    }
    let library_child = |range: &(usize, usize)| &library[range.0..range.1];
    let mut net_tokens: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut pads_before = 0usize;
    let mut graphics_before = 0usize;
    for range in &children {
        let block = child(range);
        match block_head(block) {
            "pad" => {
                pads_before += 1;
                let number = konnect_sexp::parse_sexp(block)
                    .ok()
                    .and_then(|node| node.get(1).and_then(SexpNode::as_str).map(str::to_string))
                    .unwrap_or_default();
                let tokens: Vec<String> = find_direct_child_blocks(block, "pad")
                    .into_iter()
                    .map(|(start, end)| &block[start..end])
                    .filter(|token| matches!(block_head(token), "net" | "pinfunction" | "pintype"))
                    .map(|token| token.trim().to_string())
                    .collect();
                if !tokens.is_empty() {
                    net_tokens.entry(number).or_insert(tokens);
                }
            }
            head if GRAPHIC_CHILDREN.contains(&head) => graphics_before += 1,
            _ => {}
        }
    }

    let old_attr = children
        .iter()
        .map(child)
        .find(|block| block_head(block) == "attr");
    let library_attr = library_children
        .iter()
        .map(library_child)
        .find(|block| block_head(block) == "attr");
    let attr = merged_attr(library_attr, old_attr);

    let mut heading = Vec::new(); // descr, tags
    let mut body = Vec::new(); // overrides, attr, graphics, pads
    let mut models = Vec::new();
    let mut library_pads = BTreeSet::new();
    let mut pads_after = 0usize;
    let mut graphics_after = 0usize;
    let mut attr_placed = false;
    for range in &library_children {
        let block = library_child(range);
        let head = block_head(block);
        match head {
            "descr" | "tags" => heading.push(one_level_deeper(block.trim())),
            "attr" => {
                if let Some(attr) = &attr {
                    body.push(attr.clone());
                }
                attr_placed = true;
            }
            "pad" => {
                let number = konnect_sexp::parse_sexp(block)
                    .ok()
                    .and_then(|node| node.get(1).and_then(SexpNode::as_str).map(str::to_string))
                    .unwrap_or_default();
                let tokens = net_tokens.get(&number).cloned().unwrap_or_default();
                library_pads.insert(number);
                pads_after += 1;
                body.push(one_level_deeper(&placed_child(
                    block, "pad", rotation, &tokens, new_uuid,
                )?));
            }
            "fp_text" => {
                // Before KiCad 8 the reference and value were texts of the
                // library footprint; on a board they are fields, which stay.
                let kind = block
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or_default()
                    .trim_end_matches(')');
                if kind != "user" {
                    continue;
                }
                graphics_after += 1;
                body.push(one_level_deeper(&placed_child(
                    block,
                    "fp_text",
                    rotation,
                    &[],
                    new_uuid,
                )?));
            }
            head if GRAPHIC_CHILDREN.contains(&head) => {
                graphics_after += 1;
                body.push(one_level_deeper(&placed_child(
                    block,
                    head,
                    rotation,
                    &[],
                    new_uuid,
                )?));
            }
            head if REPLACED_CHILDREN.contains(&head) => body.push(one_level_deeper(block.trim())),
            "model" => {
                if selection.reset_3d_models {
                    models.push(one_level_deeper(block.trim()));
                }
            }
            head if LIBRARY_FILE_CHILDREN.contains(&head) => {}
            other => {
                bail!("its library footprint holds '{other}', which this rewrite cannot carry")
            }
        }
    }
    if !attr_placed {
        if let Some(attr) = attr {
            body.insert(0, attr);
        }
    }
    let lost: Vec<&str> = net_tokens
        .keys()
        .filter(|number| !library_pads.contains(*number))
        .map(String::as_str)
        .collect();
    if !lost.is_empty() {
        bail!(
            "pad(s) {} carry a net or pin and are not in {} any more",
            lost.join(", "),
            footprint.library_id
        );
    }

    // The edits: each group goes where the first child it replaces stood.
    let lines = |texts: &[String]| -> String {
        texts
            .iter()
            .map(|text| format!("\n{indent}{text}"))
            .collect()
    };
    let absolute = |range: &(usize, usize)| {
        let (from, to) = with_its_line(text, range.0, range.1);
        (footprint.start + from, footprint.start + to)
    };
    let before_closing = || {
        let close = text.len() - 1;
        match text[..close].rfind('\n') {
            Some(newline)
                if text[newline + 1..close]
                    .chars()
                    .all(|c| c == ' ' || c == '\t') =>
            {
                footprint.start + newline
            }
            _ => footprint.start + close,
        }
    };
    let place =
        |old: Vec<(usize, usize)>, new: String, fallback: usize, edits: &mut Vec<SexpEdit>| {
            let mut old = old.into_iter();
            match old.next() {
                Some((from, to)) => edits.push(SexpEdit::replace(from, to, new)),
                None if !new.is_empty() => edits.push(SexpEdit::insert(fallback, new)),
                None => {}
            }
            for (from, to) in old {
                edits.push(SexpEdit::delete(from, to));
            }
        };

    let old_heading: Vec<(usize, usize)> = children
        .iter()
        .filter(|range| matches!(block_head(child(range)), "descr" | "tags"))
        .map(absolute)
        .collect();
    let old_body: Vec<(usize, usize)> = children
        .iter()
        .filter(|range| {
            let head = block_head(child(range));
            REPLACED_CHILDREN.contains(&head) && !matches!(head, "descr" | "tags")
        })
        .map(absolute)
        .collect();
    let old_models: Vec<(usize, usize)> = children
        .iter()
        .filter(|range| block_head(child(range)) == "model")
        .map(absolute)
        .collect();
    // Ahead of what closes a footprint: its embedded fonts and its models.
    let body_fallback = children
        .iter()
        .find(|range| matches!(block_head(child(range)), "embedded_fonts" | "model"))
        .map(|range| absolute(range).0)
        .unwrap_or_else(before_closing);

    let mut edits = Vec::new();
    if old_heading.is_empty() {
        // No place of their own: the description and tags lead the body.
        let mut all = heading;
        all.append(&mut body);
        body = all;
    } else {
        place(old_heading, lines(&heading), body_fallback, &mut edits);
    }
    place(old_body, lines(&body), body_fallback, &mut edits);
    if selection.reset_3d_models {
        place(old_models, lines(&models), before_closing(), &mut edits);
    }
    plan.edits.append(&mut edits);
    plan.changes.push(json!({
        "reference": footprint.reference,
        "library_id": footprint.library_id,
        "pads_before": pads_before,
        "pads_after": pads_after,
        "graphics_before": graphics_before,
        "graphics_after": graphics_after,
        // Which footprint and where, not its text: KiCad's live board text
        // and its saved file write the same footprint differently (a file
        // header per footprint, angles), and both must plan alike.
        "placed": children
            .iter()
            .map(child)
            .filter(|block| matches!(block_head(block), "uuid" | "at"))
            .map(|block| block.split_whitespace().collect::<Vec<_>>().join(" "))
            .collect::<Vec<_>>()
            .join(" "),
        "library": short_hash(library),
    }));
    Ok(())
}

pub(crate) fn replace_tool() -> ToolDef {
    tool!(
        "replace_footprints_from_library",
        "After a library footprint was edited: rewrite the footprints placed from it as copies of \
         the library file as it is now, in one call. Names the footprints by `references`, \
         `library_ids` (Library:Footprint), or both. The library gives description and tags, \
         pads (with their fabrication properties, zone connection, margins and custom shapes), \
         graphics and texts, the footprint's own overrides, how it is mounted, and with \
         reset_3d_models its 3D models; the placed footprint keeps its position, rotation, lock, \
         symbol link, fields and where they stand, pad nets, its DNP and exclusion flags, and its \
         3D models. The library's text is written into the saved board file, so the copy is \
         exact where an IPC placement is not. Refuses, changing nothing, when a named footprint \
         is on the back side, holds a zone, group or text box, has a net on a pad its library \
         footprint no longer has, or its library cannot be read. Defaults to a dry run; apply \
         requires its plan revision. The apply saves the open board, edits the saved file and \
         has KiCad revert to it: unsaved edits are saved and KiCad's undo history ends. With no \
         KiCad holding the board, the file alone is edited.",
        json!({
            "type": "object",
            "properties": {
                "board": {
                    "type": "string",
                    "description": ".kicad_pcb path, open in KiCad or closed"
                },
                "references": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Exact reference designators to replace"
                },
                "library_ids": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Replace every footprint placed from these Library:Footprint ids"
                },
                "reset_3d_models": {
                    "type": "boolean",
                    "default": false,
                    "description": "Take the 3D models from the library instead of keeping the placed footprint's"
                },
                "dry_run": {
                    "type": "boolean",
                    "default": true,
                    "description": "Plan and report without changing anything"
                },
                "expected_plan_revision": {
                    "type": "string",
                    "description": "Required for apply; the revision the latest dry run returned"
                }
            },
            "required": ["board"],
            "additionalProperties": false
        }),
        |args, ctx| async move { handle_replace_footprints_from_library(args, ctx).await }
    )
    .with_board_access(BoardAccess::LivePreferredWithFallback)
}

async fn handle_replace_footprints_from_library(
    args: &Value,
    ctx: &ToolContext,
) -> Result<CallToolResult> {
    let common = match parse_common_args(args)? {
        Ok(common) => common,
        Err(result) => return Ok(result),
    };
    let library_ids = match &args["library_ids"] {
        Value::Null => None,
        Value::Array(items) => {
            let mut set = BTreeSet::new();
            for item in items {
                match item.as_str().map(str::trim) {
                    Some(id) if id.contains(':') => {
                        set.insert(id.to_string());
                    }
                    _ => {
                        return Ok(invalid_argument(
                            "library_ids",
                            "every entry must be a Library:Footprint id",
                        ))
                    }
                }
            }
            (!set.is_empty()).then_some(set)
        }
        _ => {
            return Ok(invalid_argument(
                "library_ids",
                "must be an array of Library:Footprint ids",
            ))
        }
    };
    if common.references.is_none() && library_ids.is_none() {
        return Ok(invalid_argument(
            "references",
            "name the footprints by `references`, `library_ids`, or both: this tool rewrites \
             only the footprints it is pointed at",
        ));
    }
    let reset_3d_models = args["reset_3d_models"].as_bool().unwrap_or(false);
    let board_path = common.board.clone();
    let references = common.references.clone();
    let planner: Planner = Arc::new(move |board: &str| {
        let resolve = |library_id: &str| {
            crate::tools::pcb_components::resolve_footprint_source(library_id, &board_path)
        };
        let selection = ReplaceSelection {
            references: references.as_ref(),
            library_ids: library_ids.as_ref(),
            reset_3d_models,
        };
        plan_replacement(board, &selection, &resolve, &|| {
            uuid::Uuid::new_v4().to_string()
        })
    });
    run_saved_board_edit(ctx, common, "replace_footprints_from_library", planner).await
}

// ─── Removing a field ───────────────────────────────────────────────────────

fn plan_field_removal(
    board: &str,
    field: &str,
    references: Option<&BTreeSet<String>>,
) -> Result<FilePlan> {
    let footprints = placed_footprints(board)?;
    let mut plan = FilePlan {
        diagnostics: missing_reference_diagnostics(&footprints, references),
        ..FilePlan::default()
    };
    if !plan.diagnostics.is_empty() {
        plan.conflict = true;
        return Ok(plan);
    }
    for footprint in &footprints {
        if !selected(references, &footprint.reference) {
            continue;
        }
        plan.footprints_checked += 1;
        for (start, end) in find_direct_child_blocks(footprint.text, "footprint") {
            let child = &footprint.text[start..end];
            if block_head(child) != "property" {
                continue;
            }
            let node = konnect_sexp::parse_sexp(child).map_err(|error| {
                anyhow!("a field of {} does not parse: {error}", footprint.reference)
            })?;
            if node.get(1).and_then(SexpNode::as_str) != Some(field) {
                continue;
            }
            let absolute_start = footprint.start + start;
            let absolute_end = footprint.start + end;
            // Take the field's whole line when it stands on one of its own.
            let line_start = board[..absolute_start].rfind('\n');
            let from = match line_start {
                Some(newline)
                    if board[newline + 1..absolute_start]
                        .chars()
                        .all(|c| c == ' ' || c == '\t') =>
                {
                    newline
                }
                _ => absolute_start,
            };
            plan.edits.push(SexpEdit::delete(from, absolute_end));
            plan.changes.push(json!({
                "reference": footprint.reference,
                "field": field,
                "value": node.get(2).and_then(SexpNode::as_str).unwrap_or_default(),
            }));
        }
    }
    Ok(plan)
}

// ─── Stackup ────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
enum StackLayer {
    Copper {
        name: String,
        thickness: f64,
    },
    Dielectric {
        kind: String,
        thickness: f64,
        material: Option<String>,
        epsilon_r: Option<f64>,
        loss_tangent: Option<f64>,
    },
}

#[derive(Debug, Clone)]
struct StackupSpec {
    layers: Vec<StackLayer>,
    mask_thickness: f64,
    finish: String,
    impedance_controlled: bool,
}

fn sexp_quote(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

/// A number as KiCad writes a millimetre value: at most six decimals, no
/// trailing zeros.
fn sexp_number(value: f64) -> String {
    let text = format!("{value:.6}");
    let text = text.trim_end_matches('0').trim_end_matches('.');
    if text.is_empty() || text == "-0" {
        "0".to_string()
    } else {
        text.to_string()
    }
}

impl StackupSpec {
    fn from_args(args: &Value) -> std::result::Result<Self, CallToolResult> {
        let entries = match args["layers"].as_array() {
            Some(entries) if !entries.is_empty() => entries,
            _ => {
                return Err(invalid_argument(
                    "layers",
                    "must list the layers from F.Cu to B.Cu",
                ))
            }
        };
        let mut layers = Vec::new();
        for (index, entry) in entries.iter().enumerate() {
            let field = format!("layers[{index}]");
            let thickness = match entry["thickness_mm"].as_f64() {
                Some(value) if value.is_finite() && value > 0.0 && value <= 10.0 => value,
                _ => {
                    return Err(invalid_argument(
                        &field,
                        "thickness_mm must be above 0 and at most 10",
                    ))
                }
            };
            let property = |name: &str, least: f64| match &entry[name] {
                Value::Null => Ok(None),
                value => match value.as_f64() {
                    Some(number) if number.is_finite() && number >= least => Ok(Some(number)),
                    _ => Err(invalid_argument(
                        &field,
                        format!("{name} must be a number of at least {least}"),
                    )),
                },
            };
            layers.push(
                match (entry["copper"].as_str(), entry["dielectric"].as_str()) {
                    (Some(name), None) => {
                        if ["material", "epsilon_r", "loss_tangent"]
                            .iter()
                            .any(|key| !entry[*key].is_null())
                        {
                            return Err(invalid_argument(
                                &field,
                                "a copper layer takes only thickness_mm",
                            ));
                        }
                        StackLayer::Copper {
                            name: name.to_string(),
                            thickness,
                        }
                    }
                    (None, Some(kind)) if kind == "prepreg" || kind == "core" => {
                        StackLayer::Dielectric {
                            kind: kind.to_string(),
                            thickness,
                            material: entry["material"].as_str().map(str::to_string),
                            epsilon_r: property("epsilon_r", 1.0)?,
                            loss_tangent: property("loss_tangent", 0.0)?,
                        }
                    }
                    _ => return Err(invalid_argument(
                        &field,
                        "must name either 'copper' (a layer) or 'dielectric' ('prepreg' or 'core')",
                    )),
                },
            );
        }
        let alternates = layers.len() % 2 == 1
            && layers.iter().enumerate().all(|(index, layer)| {
                matches!(layer, StackLayer::Copper { .. }) == (index % 2 == 0)
            });
        if !alternates {
            return Err(invalid_argument(
                "layers",
                "copper and dielectric layers must take turns, copper first and last",
            ));
        }
        let mask_thickness = match &args["mask_thickness_mm"] {
            Value::Null => 0.01,
            value => match value.as_f64() {
                Some(number) if (0.0..=1.0).contains(&number) => number,
                _ => {
                    return Err(invalid_argument(
                        "mask_thickness_mm",
                        "must be between 0 and 1",
                    ))
                }
            },
        };
        Ok(StackupSpec {
            layers,
            mask_thickness,
            finish: args["finish"].as_str().unwrap_or("None").to_string(),
            impedance_controlled: args["impedance_controlled"].as_bool().unwrap_or(false),
        })
    }

    fn board_thickness(&self) -> f64 {
        2.0 * self.mask_thickness
            + self
                .layers
                .iter()
                .map(|layer| match layer {
                    StackLayer::Copper { thickness, .. }
                    | StackLayer::Dielectric { thickness, .. } => *thickness,
                })
                .sum::<f64>()
    }

    fn copper_names(&self) -> Vec<&str> {
        self.layers
            .iter()
            .filter_map(|layer| match layer {
                StackLayer::Copper { name, .. } => Some(name.as_str()),
                StackLayer::Dielectric { .. } => None,
            })
            .collect()
    }

    /// The `(stackup …)` block as KiCad 10 writes it inside `(setup …)`. A
    /// board edge setting the old block held is kept.
    fn block(&self, kept_edge_settings: &[String]) -> String {
        fn layer(out: &mut String, name: &str, kind: &str, rest: &[String]) {
            out.push_str(&format!(
                "\n\t\t\t(layer {}\n\t\t\t\t(type {})",
                sexp_quote(name),
                sexp_quote(kind)
            ));
            for item in rest {
                out.push_str(&format!("\n\t\t\t\t{item}"));
            }
            out.push_str("\n\t\t\t)");
        }
        let mask = [format!("(thickness {})", sexp_number(self.mask_thickness))];
        let mut out = String::from("(stackup");
        layer(&mut out, "F.SilkS", "Top Silk Screen", &[]);
        layer(&mut out, "F.Paste", "Top Solder Paste", &[]);
        layer(&mut out, "F.Mask", "Top Solder Mask", &mask);
        let mut dielectrics = 0;
        for entry in &self.layers {
            match entry {
                StackLayer::Copper { name, thickness } => layer(
                    &mut out,
                    name,
                    "copper",
                    &[format!("(thickness {})", sexp_number(*thickness))],
                ),
                StackLayer::Dielectric {
                    kind,
                    thickness,
                    material,
                    epsilon_r,
                    loss_tangent,
                } => {
                    dielectrics += 1;
                    let mut rest = vec![format!("(thickness {})", sexp_number(*thickness))];
                    if let Some(material) = material {
                        rest.push(format!("(material {})", sexp_quote(material)));
                    }
                    if let Some(value) = epsilon_r {
                        rest.push(format!("(epsilon_r {})", sexp_number(*value)));
                    }
                    if let Some(value) = loss_tangent {
                        rest.push(format!("(loss_tangent {})", sexp_number(*value)));
                    }
                    layer(&mut out, &format!("dielectric {dielectrics}"), kind, &rest);
                }
            }
        }
        layer(&mut out, "B.Mask", "Bottom Solder Mask", &mask);
        layer(&mut out, "B.Paste", "Bottom Solder Paste", &[]);
        layer(&mut out, "B.SilkS", "Bottom Silk Screen", &[]);
        out.push_str(&format!(
            "\n\t\t\t(copper_finish {})\n\t\t\t(dielectric_constraints {})",
            sexp_quote(&self.finish),
            if self.impedance_controlled {
                "yes"
            } else {
                "no"
            }
        ));
        for setting in kept_edge_settings {
            out.push_str(&format!("\n\t\t\t{setting}"));
        }
        out.push_str("\n\t\t)");
        out
    }
}

/// Two S-expression texts say the same when only their layout differs.
fn same_sexp(left: &str, right: &str) -> bool {
    match (
        konnect_sexp::parse_sexp(left),
        konnect_sexp::parse_sexp(right),
    ) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

fn plan_stackup(board: &str, spec: &StackupSpec) -> Result<FilePlan> {
    let mut plan = FilePlan::default();
    let blocks = find_direct_child_blocks(board, "kicad_pcb");
    let block = |head: &str| {
        blocks
            .iter()
            .copied()
            .find(|(start, end)| block_head(&board[*start..*end]) == head)
            .ok_or_else(|| anyhow!("the board has no ({head} …) block"))
    };

    // The board's copper layers from top to bottom: F.Cu, the inner layers by
    // number, B.Cu.
    let (start, end) = block("layers")?;
    let layers = konnect_sexp::parse_sexp(&board[start..end])
        .map_err(|error| anyhow!("the board's layer list does not parse: {error}"))?;
    let mut copper: Vec<(u32, String)> = (1..)
        .map_while(|index| layers.get(index))
        .filter_map(|entry| entry.get(1).and_then(SexpNode::as_str))
        .filter_map(|name| {
            let place = match name.strip_suffix(".Cu")? {
                "F" => 0,
                "B" => u32::MAX,
                inner => inner.strip_prefix("In")?.parse().ok()?,
            };
            Some((place, name.to_string()))
        })
        .collect();
    copper.sort();
    let board_copper: Vec<&str> = copper.iter().map(|(_, name)| name.as_str()).collect();
    if board_copper != spec.copper_names() {
        plan.conflict = true;
        plan.diagnostics.push(json!({
            "code": "copper_layers_differ",
            "message": "The stackup's copper layers must be the board's, from top to bottom",
            "board": board_copper,
            "stackup": spec.copper_names(),
        }));
        return Ok(plan);
    }

    let (setup_start, setup_end) = block("setup")?;
    let setup = &board[setup_start..setup_end];
    let old = find_direct_child_blocks(setup, "setup")
        .into_iter()
        .find(|(start, end)| block_head(&setup[*start..*end]) == "stackup");
    let kept: Vec<String> = old
        .map(|(start, end)| {
            let text = &setup[start..end];
            find_direct_child_blocks(text, "stackup")
                .into_iter()
                .map(|(start, end)| text[start..end].to_string())
                .filter(|child| {
                    matches!(
                        block_head(child),
                        "edge_connector" | "castellated_pads" | "edge_plating"
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    let new = spec.block(&kept);
    match old {
        Some((start, end)) if same_sexp(&setup[start..end], &new) => {}
        Some((start, end)) => {
            plan.edits.push(SexpEdit::replace(
                setup_start + start,
                setup_start + end,
                new.clone(),
            ));
            plan.changes
                .push(json!({ "stackup": "replaced", "previous": &setup[start..end], "new": new }));
        }
        None => {
            plan.edits.push(SexpEdit::insert(
                setup_start + "(setup".len(),
                format!("\n\t\t{new}"),
            ));
            plan.changes.push(json!({ "stackup": "added", "new": new }));
        }
    }

    let (general_start, general_end) = block("general")?;
    let general = &board[general_start..general_end];
    let wanted = format!("(thickness {})", sexp_number(spec.board_thickness()));
    match find_direct_child_blocks(general, "general")
        .into_iter()
        .find(|(start, end)| block_head(&general[*start..*end]) == "thickness")
    {
        Some((start, end)) if same_sexp(&general[start..end], &wanted) => {}
        Some((start, end)) => {
            plan.changes
                .push(json!({ "board_thickness": wanted, "previous": &general[start..end] }));
            plan.edits.push(SexpEdit::replace(
                general_start + start,
                general_start + end,
                wanted,
            ));
        }
        None => bail!("the board's (general …) block has no thickness"),
    }
    Ok(plan)
}

async fn handle_set_board_stackup(args: &Value, ctx: &ToolContext) -> Result<CallToolResult> {
    let common = match parse_common_args(args)? {
        Ok(common) => common,
        Err(result) => return Ok(result),
    };
    let spec = match StackupSpec::from_args(args) {
        Ok(spec) => spec,
        Err(result) => return Ok(result),
    };
    let planner: Planner = Arc::new(move |board: &str| plan_stackup(board, &spec));
    run_saved_board_edit(ctx, common, "set_board_stackup", planner).await
}

/// The solder-mask values of the board's `(setup …)` block: each given value
/// replaces its token, or is added after the stackup when the board has none
/// (KiCad leaves `solder_mask_min_width` out while it is 0).
fn plan_solder_mask(
    board: &str,
    clearance: Option<f64>,
    min_width: Option<f64>,
) -> Result<FilePlan> {
    let mut plan = FilePlan::default();
    let (setup_start, setup_end) = find_direct_child_blocks(board, "kicad_pcb")
        .into_iter()
        .find(|(start, end)| block_head(&board[*start..*end]) == "setup")
        .ok_or_else(|| anyhow!("the board has no (setup …) block"))?;
    let setup = &board[setup_start..setup_end];
    let children = find_direct_child_blocks(setup, "setup");
    let child = |head: &str| {
        children
            .iter()
            .copied()
            .find(|(start, end)| block_head(&setup[*start..*end]) == head)
    };
    // A new token goes after the last of these the board has, as KiCad orders them.
    let mut insert_at = ["stackup", "pad_to_mask_clearance"]
        .iter()
        .filter_map(|head| child(head))
        .map(|(_, end)| end)
        .max()
        .unwrap_or("(setup".len());
    for (name, value) in [
        ("pad_to_mask_clearance", clearance),
        ("solder_mask_min_width", min_width),
    ] {
        let Some(value) = value else { continue };
        let wanted = format!("({name} {})", sexp_number(value));
        match child(name) {
            Some((start, end)) if same_sexp(&setup[start..end], &wanted) => {}
            Some((start, end)) => {
                plan.changes
                    .push(json!({ name: value, "previous": &setup[start..end] }));
                plan.edits.push(SexpEdit::replace(
                    setup_start + start,
                    setup_start + end,
                    wanted,
                ));
                insert_at = insert_at.max(end);
            }
            // KiCad reads a missing minimum width as 0.
            None if name == "solder_mask_min_width" && value == 0.0 => {}
            None => {
                plan.changes
                    .push(json!({ name: value, "previous": Value::Null }));
                plan.edits.push(SexpEdit::insert(
                    setup_start + insert_at,
                    format!("\n\t\t{wanted}"),
                ));
            }
        }
    }
    Ok(plan)
}

async fn handle_set_board_solder_mask(args: &Value, ctx: &ToolContext) -> Result<CallToolResult> {
    let common = match parse_common_args(args)? {
        Ok(common) => common,
        Err(result) => return Ok(result),
    };
    let number = |field: &str, low: f64, high: f64| match &args[field] {
        Value::Null => Ok(None),
        value => match value.as_f64() {
            Some(number) if (low..=high).contains(&number) => Ok(Some(number)),
            _ => Err(invalid_argument(
                field,
                format!("must be a number from {low} to {high} mm"),
            )),
        },
    };
    let clearance = match number("pad_to_mask_clearance_mm", -1.0, 2.0) {
        Ok(value) => value,
        Err(result) => return Ok(result),
    };
    let min_width = match number("solder_mask_min_width_mm", 0.0, 1.0) {
        Ok(value) => value,
        Err(result) => return Ok(result),
    };
    if clearance.is_none() && min_width.is_none() {
        return Ok(invalid_argument(
            "pad_to_mask_clearance_mm",
            "give pad_to_mask_clearance_mm, solder_mask_min_width_mm or both",
        ));
    }
    let planner: Planner =
        Arc::new(move |board: &str| plan_solder_mask(board, clearance, min_width));
    run_saved_board_edit(ctx, common, "set_board_solder_mask", planner).await
}

async fn handle_set_board_title_block(args: &Value, ctx: &ToolContext) -> Result<CallToolResult> {
    let common = match parse_common_args(args)? {
        Ok(common) => common,
        Err(result) => return Ok(result),
    };
    let block = match crate::tools::title_block::TitleBlock::from_args(args) {
        Ok(block) => block,
        Err(result) => return Ok(result),
    };
    let planner: Planner = Arc::new(move |board: &str| {
        let mut plan = FilePlan::default();
        if let Some((edit, change)) = block.plan(board, "kicad_pcb")? {
            plan.edits.push(edit);
            plan.changes.push(json!({ "title_block": change }));
        }
        Ok(plan)
    });
    run_saved_board_edit(ctx, common, "set_board_title_block", planner).await
}

#[cfg(test)]
mod tests {
    use super::*;

    const STACK_BOARD: &str = "(kicad_pcb\n\t(general\n\t\t(thickness 1.6)\n\t)\n\t(layers\n\t\t(0 \"F.Cu\" signal)\n\t\t(4 \"In1.Cu\" power)\n\t\t(2 \"B.Cu\" signal)\n\t\t(1 \"F.Mask\" user)\n\t)\n\t(setup\n\t\t(pad_to_mask_clearance 0.05)\n\t)\n)\n";

    fn stack_args(inner: &str) -> Value {
        json!({ "finish": "ENIG", "impedance_controlled": true, "layers": [
            { "copper": "F.Cu", "thickness_mm": 0.035 },
            { "dielectric": "prepreg", "thickness_mm": 0.0994, "material": "3313", "epsilon_r": 4.1, "loss_tangent": 0.02 },
            { "copper": inner, "thickness_mm": 0.0152 },
            { "dielectric": "core", "thickness_mm": 1.265 },
            { "copper": "B.Cu", "thickness_mm": 0.035 },
        ]})
    }

    #[test]
    fn a_stackup_is_added_replaced_and_then_left_alone() {
        let spec = StackupSpec::from_args(&stack_args("In1.Cu")).unwrap();
        let plan = plan_stackup(STACK_BOARD, &spec).unwrap();
        assert_eq!(plan.changes.len(), 2);
        let edited = apply_edits(STACK_BOARD.to_string(), plan.edits);
        assert!(edited.contains("(thickness 1.4696)"), "{edited}");
        assert!(edited.contains("(dielectric_constraints yes)"));
        assert!(edited.contains("(pad_to_mask_clearance 0.05)"));
        assert!(plan_stackup(&edited, &spec).unwrap().changes.is_empty());

        // An edge setting of the old block survives a replacement.
        let edged = edited.replace(
            "(dielectric_constraints yes)",
            "(dielectric_constraints yes)\n\t\t\t(edge_connector bevelled)",
        );
        assert!(plan_stackup(&edged, &spec).unwrap().changes.is_empty());
        let mut other = spec.clone();
        other.finish = "HAL lead-free".to_string();
        let replaced = apply_edits(edged.clone(), plan_stackup(&edged, &other).unwrap().edits);
        assert!(replaced.contains("(copper_finish \"HAL lead-free\")"));
        assert!(replaced.contains("(edge_connector bevelled)"));
        assert_eq!(replaced.matches("(stackup").count(), 1);
    }

    #[test]
    fn the_solder_mask_values_are_replaced_added_and_then_left_alone() {
        let plan = plan_solder_mask(STACK_BOARD, Some(0.0), None).unwrap();
        assert_eq!(plan.changes.len(), 1);
        let edited = apply_edits(STACK_BOARD.to_string(), plan.edits);
        assert!(
            edited.contains("(setup\n\t\t(pad_to_mask_clearance 0)\n\t)"),
            "{edited}"
        );
        assert!(plan_solder_mask(&edited, Some(0.0), Some(0.0))
            .unwrap()
            .changes
            .is_empty());

        // A minimum width the board does not hold goes in after the clearance.
        let plan = plan_solder_mask(&edited, Some(0.05), Some(0.1)).unwrap();
        assert_eq!(plan.changes.len(), 2);
        let widened = apply_edits(edited, plan.edits);
        assert!(
            widened.contains("(pad_to_mask_clearance 0.05)\n\t\t(solder_mask_min_width 0.1)\n\t)"),
            "{widened}"
        );
        assert!(plan_solder_mask(&widened, Some(0.05), Some(0.1))
            .unwrap()
            .changes
            .is_empty());

        // A board with no clearance token gets one at the head of its setup.
        let bare = STACK_BOARD.replace("\n\t\t(pad_to_mask_clearance 0.05)", "");
        let added = apply_edits(
            bare.clone(),
            plan_solder_mask(&bare, Some(0.0), None).unwrap().edits,
        );
        assert!(
            added.contains("(setup\n\t\t(pad_to_mask_clearance 0)\n\t)"),
            "{added}"
        );
    }

    #[test]
    fn a_stackup_of_other_copper_layers_is_a_conflict() {
        let spec = StackupSpec::from_args(&stack_args("In2.Cu")).unwrap();
        let plan = plan_stackup(STACK_BOARD, &spec).unwrap();
        assert!(plan.conflict && plan.edits.is_empty());
    }

    #[test]
    fn a_malformed_stackup_is_refused() {
        let mut twice = stack_args("In1.Cu");
        twice["layers"].as_array_mut().unwrap().remove(1);
        let mut thin = stack_args("In1.Cu");
        thin["layers"][0]["thickness_mm"] = json!(0);
        let mut both = stack_args("In1.Cu");
        both["layers"][0]["dielectric"] = json!("core");
        for args in [twice, thin, both, json!({ "layers": [] })] {
            assert!(StackupSpec::from_args(&args).is_err(), "{args}");
        }
    }

    const LIBRARY_QFN: &str = r#"(footprint "QFN"
	(version 20241229)
	(layer "F.Cu")
	(clearance 0.2)
	(attr smd)
	(pad "1" smd roundrect
		(at -1 0)
		(size 0.5 0.2)
		(layers "F.Cu" "F.Mask" "F.Paste")
		(roundrect_rratio 0.25)
	)
	(pad "9" smd rect
		(at 0 0)
		(size 3.4 3.4)
		(property pad_prop_heatsink)
		(layers "F.Cu" "F.Mask")
		(zone_connect 2)
	)
	(pad "9" thru_hole circle
		(at 1 1)
		(size 0.5 0.5)
		(drill 0.2)
		(property pad_prop_heatsink)
		(layers "*.Cu")
		(zone_connect 2)
	)
	(pad "9" thru_hole circle
		(at -1 1)
		(size 0.5 0.5)
		(drill 0.2)
		(property pad_prop_heatsink)
		(layers "*.Cu")
		(zone_connect 2)
	)
)
"#;

    const LIBRARY_FIDUCIAL: &str = r#"(footprint "Fiducial"
	(layer "F.Cu")
	(attr smd exclude_from_bom)
	(pad "" smd circle
		(at 0 0)
		(size 1 1)
		(property pad_prop_fiducial_glob)
		(layers "F.Cu" "F.Mask")
		(solder_mask_margin 0.5)
		(clearance 0.6)
	)
)
"#;

    fn board(extra_u1: &str, fiducial_pad_extra: &str) -> String {
        format!(
            r#"(kicad_pcb
	(version 20260206)
	(generator "pcbnew")
	(footprint "Lib:QFN"
		(layer "F.Cu")
		(uuid "00000000-0000-0000-0000-000000000001")
		(at 10 10 90)
		(property "Reference" "U1"
			(at 0 0 90)
			(layer "F.SilkS")
			(uuid "00000000-0000-0000-0000-000000000002")
		)
		(property "KiLib_Generator" "C123"
			(at 0 0 90)
			(layer "F.Fab")
			(hide yes)
			(uuid "00000000-0000-0000-0000-000000000003")
		)
		(property "LCSC" "C123"
			(at 0 0 90)
			(layer "F.Fab")
			(hide yes)
			(uuid "00000000-0000-0000-0000-000000000004")
		)
{extra_u1}		(attr smd)
		(pad "1" smd roundrect
			(at -1 0 90)
			(size 0.5 0.2)
			(layers "F.Cu" "F.Mask" "F.Paste")
			(roundrect_rratio 0.25)
			(net "GND")
			(uuid "00000000-0000-0000-0000-000000000005")
		)
		(pad "9" smd rect
			(at 0 0 90)
			(size 3.4 3.4)
			(layers "F.Cu" "F.Mask")
			(net "GND")
			(uuid "00000000-0000-0000-0000-000000000006")
		)
		(pad "9" thru_hole circle
			(at 1 1 90)
			(size 0.5 0.5)
			(drill 0.2)
			(layers "*.Cu")
			(net "GND")
			(zone_connect 2)
			(uuid "00000000-0000-0000-0000-000000000007")
		)
		(pad "9" thru_hole circle
			(at -1 1.000001 90)
			(size 0.5 0.5)
			(drill 0.2)
			(layers "*.Cu")
			(net "GND")
			(uuid "00000000-0000-0000-0000-000000000008")
		)
	)
	(footprint "Lib:Fiducial"
		(layer "F.Cu")
		(uuid "00000000-0000-0000-0000-000000000011")
		(at 20 20)
		(property "Reference" "FID1"
			(at 0 0 0)
			(layer "F.SilkS")
			(uuid "00000000-0000-0000-0000-000000000012")
		)
		(attr smd)
		(pad "" smd circle
			(at 0 0)
			(size 1 1)
			(layers "F.Cu" "F.Mask")
{fiducial_pad_extra}			(uuid "00000000-0000-0000-0000-000000000013")
		)
	)
)
"#
        )
    }

    fn resolve(library_id: &str) -> Result<String> {
        match library_id {
            "Lib:QFN" => Ok(LIBRARY_QFN.to_string()),
            "Lib:Fiducial" => Ok(LIBRARY_FIDUCIAL.to_string()),
            other => bail!("no library footprint {other}"),
        }
    }

    fn applied(board: &str, plan: FilePlan) -> String {
        apply_edits(board.to_string(), plan.edits)
    }

    #[test]
    fn restore_adds_what_the_library_has_and_the_board_lacks() {
        let source = board("", "");
        let plan = plan_restore(&source, None, &resolve).unwrap();
        assert!(!plan.conflict);
        assert_eq!(plan.footprints_checked, 2);
        // U1's clearance, its exposed pad, two thermal vias, and the fiducial.
        assert_eq!(plan.changes.len(), 5, "{:#?}", plan.changes);
        let updated = applied(&source, plan);
        assert!(konnect_sexp::parse_sexp(&updated).is_ok());
        assert_eq!(updated.matches("(property pad_prop_heatsink)").count(), 3);
        assert_eq!(updated.matches("(zone_connect 2)").count(), 3);
        assert_eq!(
            updated.matches("(property pad_prop_fiducial_glob)").count(),
            1
        );
        assert!(updated.contains("\t\t(clearance 0.2)\n\t\t(attr smd)"));
        assert!(updated.contains(
            "\t\t\t(property pad_prop_fiducial_glob)\n\t\t\t(layers \"F.Cu\" \"F.Mask\")\n\
             \t\t\t(solder_mask_margin 0.5)\n\t\t\t(clearance 0.6)\n\t\t\t(uuid"
        ));
        // Pad 1 has nothing to restore and keeps its text.
        assert!(updated.contains("(roundrect_rratio 0.25)\n\t\t\t(net \"GND\")"));

        let again = plan_restore(&updated, None, &resolve).unwrap();
        assert!(again.changes.is_empty(), "{:#?}", again.changes);
        assert!(again.edits.is_empty());
    }

    #[test]
    fn restore_tells_apart_pads_that_share_a_number_and_a_place() {
        // The exposed pad on the back and a paste aperture over it, both "9" at
        // the origin: only the copper one carries the heatsink property.
        let library = LIBRARY_QFN.replace(
            "\t(pad \"9\" smd rect\n\t\t(at 0 0)\n\t\t(size 3.4 3.4)\n\t\t(property pad_prop_heatsink)\n\t\t(layers \"F.Cu\" \"F.Mask\")\n\t\t(zone_connect 2)\n\t)\n",
            "\t(pad \"9\" smd rect\n\t\t(at 0 0)\n\t\t(size 3.4 3.4)\n\t\t(property pad_prop_heatsink)\n\t\t(layers \"F.Cu\" \"F.Mask\")\n\t\t(zone_connect 2)\n\t)\n\t(pad \"9\" smd rect\n\t\t(at 0 0)\n\t\t(size 1 1)\n\t\t(layers \"F.Paste\")\n\t)\n",
        );
        assert_ne!(library, LIBRARY_QFN);
        let source = board("", "").replace(
            "\t\t(pad \"9\" thru_hole circle\n\t\t\t(at 1 1 90)",
            "\t\t(pad \"9\" smd rect\n\t\t\t(at 0 0 90)\n\t\t\t(size 1 1)\n\t\t\t(layers \"F.Paste\")\n\t\t\t(uuid \"00000000-0000-0000-0000-000000000009\")\n\t\t)\n\t\t(pad \"9\" thru_hole circle\n\t\t\t(at 1 1 90)",
        );
        let resolve = |library_id: &str| match library_id {
            "Lib:QFN" => Ok(library.clone()),
            other => resolve(other),
        };
        let plan = plan_restore(&source, None, &resolve).unwrap();
        assert!(plan.diagnostics.is_empty(), "{:#?}", plan.diagnostics);
        let updated = applied(&source, plan);
        assert_eq!(updated.matches("(property pad_prop_heatsink)").count(), 3);
        assert!(updated.contains(
            "(size 1 1)\n\t\t\t(layers \"F.Paste\")\n\t\t\t(uuid \"00000000-0000-0000-0000-000000000009\")"
        ));
    }

    #[test]
    fn restore_keeps_a_value_the_board_already_holds() {
        let source = board("\t\t(clearance 0.3)\n", "\t\t\t(solder_mask_margin 0.25)\n");
        let plan = plan_restore(&source, None, &resolve).unwrap();
        let kept: Vec<String> = plan.kept.iter().map(|k| k.to_string()).collect();
        assert_eq!(kept.len(), 2, "{kept:#?}");
        let updated = applied(&source, plan);
        assert!(updated.contains("(clearance 0.3)"));
        assert!(!updated.contains("(clearance 0.2)"));
        assert!(updated.contains("(solder_mask_margin 0.25)"));
        assert!(!updated.contains("(solder_mask_margin 0.5)"));
        // The rest of the fiducial's pad is still restored.
        assert!(updated.contains("(property pad_prop_fiducial_glob)"));
        assert!(updated.contains("(clearance 0.6)"));
    }

    #[test]
    fn restore_honours_the_reference_allowlist_and_names_a_missing_one() {
        let source = board("", "");
        let only: BTreeSet<String> = ["FID1".to_string()].into();
        let plan = plan_restore(&source, Some(&only), &resolve).unwrap();
        assert_eq!(plan.footprints_checked, 1);
        assert_eq!(plan.changes.len(), 1);
        assert_eq!(plan.changes[0]["reference"], "FID1");

        let absent: BTreeSet<String> = ["U9".to_string()].into();
        let plan = plan_restore(&source, Some(&absent), &resolve).unwrap();
        assert!(plan.conflict);
        assert!(plan.edits.is_empty());
        assert_eq!(plan.diagnostics[0]["code"], "reference_not_found");
    }

    #[test]
    fn restore_reads_a_flipped_footprint_through_its_mirror() {
        // Flipped to the back: the pads' X is mirrored, so the via the library
        // has at (1, 1) sits at (-1, 1) and still finds its source.
        let source = board("", "")
            .replace("(at 1 1 90)", "(at 5 5 90)")
            .replace("(at -1 1.000001 90)", "(at 1 1 90)")
            .replace("(at 5 5 90)", "(at -1 1 90)")
            .replace("(at -1 0 90)", "(at 1 0 90)");
        let plan = plan_restore(&source, None, &resolve).unwrap();
        assert!(plan.diagnostics.is_empty(), "{:#?}", plan.diagnostics);
        let updated = applied(&source, plan);
        assert_eq!(updated.matches("(property pad_prop_heatsink)").count(), 3);
    }

    #[test]
    fn restore_leaves_footprints_of_an_unreadable_library_alone() {
        let source = board("", "").replace("Lib:Fiducial", "Gone:Fiducial");
        let plan = plan_restore(&source, None, &resolve).unwrap();
        assert!(!plan.conflict);
        assert_eq!(plan.diagnostics.len(), 1);
        assert_eq!(plan.diagnostics[0]["code"], "library_footprint_unavailable");
        assert!(plan.changes.iter().all(|c| c["reference"] == "U1"));
    }

    #[test]
    fn same_token_reads_numbers_as_numbers() {
        assert!(same_token("(clearance 0.50)", "(clearance  0.5)"));
        assert!(same_token(
            "(property pad_prop_heatsink)",
            "(property pad_prop_heatsink)"
        ));
        assert!(!same_token("(clearance 0.5)", "(clearance 0.6)"));
        assert!(!same_token(
            "(property pad_prop_heatsink)",
            "(property pad_prop_bga)"
        ));
    }

    #[test]
    fn field_removal_takes_the_fields_line_and_nothing_else() {
        let source = board("", "");
        let plan = plan_field_removal(&source, "KiLib_Generator", None).unwrap();
        assert_eq!(plan.changes.len(), 1);
        assert_eq!(plan.changes[0]["reference"], "U1");
        assert_eq!(plan.changes[0]["value"], "C123");
        let updated = applied(&source, plan);
        assert!(konnect_sexp::parse_sexp(&updated).is_ok());
        assert!(!updated.contains("KiLib_Generator"));
        assert!(updated.contains("(property \"LCSC\" \"C123\""));
        assert!(updated.contains(
            "\t\t\t(uuid \"00000000-0000-0000-0000-000000000002\")\n\t\t)\n\t\t(property \"LCSC\""
        ));
        let again = plan_field_removal(&updated, "KiLib_Generator", None).unwrap();
        assert!(again.changes.is_empty());
    }

    #[test]
    fn field_removal_honours_the_reference_allowlist() {
        let source = board("", "");
        let other: BTreeSet<String> = ["FID1".to_string()].into();
        let plan = plan_field_removal(&source, "KiLib_Generator", Some(&other)).unwrap();
        assert!(plan.changes.is_empty());
        assert_eq!(plan.footprints_checked, 1);
    }

    #[test]
    fn a_long_plan_is_counted_in_full_and_listed_in_part() {
        let mut plan = FilePlan::default();
        for index in 0..LISTED_ENTRIES + 7 {
            plan.changes
                .push(json!({ "reference": format!("R{index}") }));
        }
        let body = plan_body(&plan, "rev", "ready", "file");
        assert_eq!(body["counts"]["changes"], LISTED_ENTRIES + 7);
        assert_eq!(body["changes"].as_array().unwrap().len(), LISTED_ENTRIES);
        assert_eq!(body["changes_omitted"], 7);
        assert_eq!(body["kept_board_values_omitted"], 0);
    }

    #[test]
    fn the_plan_revision_follows_the_changes() {
        let source = board("", "");
        let all = plan_restore(&source, None, &resolve).unwrap();
        let only: BTreeSet<String> = ["FID1".to_string()].into();
        let one = plan_restore(&source, Some(&only), &resolve).unwrap();
        assert_ne!(all.revision("t"), one.revision("t"));
        assert_eq!(
            all.revision("t"),
            plan_restore(&source, None, &resolve).unwrap().revision("t")
        );
        assert_ne!(all.revision("t"), all.revision("u"));
    }
    const LIBRARY_LED: &str = r#"(footprint "LED"
	(version 20241229)
	(generator "pcbnew")
	(layer "F.Cu")
	(descr "new description")
	(tags "led new")
	(property "Reference" "REF**"
		(at 0 -3 0)
		(layer "F.SilkS")
		(uuid "11111111-1111-1111-1111-111111111111")
	)
	(attr through_hole exclude_from_bom)
	(fp_circle
		(center 0 0)
		(end 0 2.5)
		(stroke
			(width 0.12)
			(type solid)
		)
		(layer "F.SilkS")
		(uuid "22222222-2222-2222-2222-222222222222")
	)
	(fp_text user "${REFERENCE}"
		(at 0 0 90)
		(layer "F.Fab")
		(uuid "33333333-3333-3333-3333-333333333333")
	)
	(pad "" np_thru_hole circle
		(at 0 -2.3)
		(size 1.5 1.5)
		(drill 1.5)
		(layers "*.Cu" "*.Mask")
		(uuid "44444444-4444-4444-4444-444444444444")
	)
	(pad "1" thru_hole rect
		(at -1.27 0 180)
		(size 1.05 1.7)
		(drill 0.75)
		(property pad_prop_heatsink)
		(layers "*.Cu" "*.Mask")
		(uuid "55555555-5555-5555-5555-555555555555")
	)
	(pad "2" thru_hole oval
		(at 1.27 0)
		(size 1.05 1.7)
		(drill 0.75)
		(layers "*.Cu" "*.Mask")
		(uuid "66666666-6666-6666-6666-666666666666")
	)
	(embedded_fonts no)
	(model "${KIPRJMOD}/new.step"
		(offset
			(xyz 0 0 0)
		)
	)
)
"#;

    /// D1 as an older library drew it, turned 90°: no peg hole, a narrower
    /// pad, a DNP mark and a board-level 3D model.
    const BOARD_LED: &str = r#"(kicad_pcb
	(version 20260206)
	(generator "pcbnew")
	(footprint "Lib:LED"
		(layer "F.Cu")
		(uuid "00000000-0000-0000-0000-0000000000a1")
		(at 50 60 90)
		(descr "old description")
		(property "Reference" "D1"
			(at 0 -4.075 90)
			(layer "F.SilkS")
			(uuid "00000000-0000-0000-0000-0000000000a2")
		)
		(property "LCSC" "C1"
			(at 0 0 90)
			(layer "F.Fab")
			(hide yes)
			(uuid "00000000-0000-0000-0000-0000000000a3")
		)
		(path "/aaaa/bbbb")
		(attr through_hole dnp)
		(fp_circle
			(center 0 0)
			(end 2 0)
			(stroke
				(width 0.12)
				(type default)
			)
			(layer "F.SilkS")
			(uuid "00000000-0000-0000-0000-0000000000a4")
		)
		(pad "1" thru_hole rect
			(at -1.27 0 270)
			(size 0.9 1.7)
			(drill 0.75)
			(layers "*.Cu" "*.Mask")
			(net "GND")
			(pinfunction "K")
			(pintype "passive")
			(uuid "00000000-0000-0000-0000-0000000000a5")
		)
		(pad "2" thru_hole oval
			(at 1.27 0 90)
			(size 0.9 1.7)
			(drill 0.75)
			(layers "*.Cu" "*.Mask")
			(net "+5V")
			(uuid "00000000-0000-0000-0000-0000000000a6")
		)
		(embedded_fonts no)
		(model "${KIPRJMOD}/board.step"
			(offset
				(xyz 0 0 1)
			)
		)
	)
	(footprint "Lib:Other"
		(layer "F.Cu")
		(uuid "00000000-0000-0000-0000-0000000000b1")
		(at 10 10)
		(property "Reference" "R1"
			(at 0 0 0)
			(layer "F.SilkS")
			(uuid "00000000-0000-0000-0000-0000000000b2")
		)
		(attr smd)
	)
)
"#;

    fn numbered_uuids() -> impl Fn() -> String {
        let counter = std::cell::Cell::new(0u32);
        move || {
            counter.set(counter.get() + 1);
            format!("99999999-0000-0000-0000-{:012}", counter.get())
        }
    }

    fn replace_led(board: &str, library: &str, reset_3d_models: bool) -> FilePlan {
        let references: BTreeSet<String> = ["D1".to_string()].into();
        let selection = ReplaceSelection {
            references: Some(&references),
            library_ids: None,
            reset_3d_models,
        };
        let library = library.to_string();
        let resolve = move |library_id: &str| match library_id {
            "Lib:LED" => Ok(library.clone()),
            other => bail!("no library footprint {other}"),
        };
        plan_replacement(board, &selection, &resolve, &numbered_uuids()).unwrap()
    }

    #[test]
    fn replacement_writes_the_library_copy_and_keeps_what_is_the_instances() {
        let plan = replace_led(BOARD_LED, LIBRARY_LED, false);
        assert!(!plan.conflict, "{:#?}", plan.diagnostics);
        assert!(plan.repeats);
        assert_eq!(plan.changes.len(), 1);
        assert_eq!(plan.changes[0]["pads_before"], 2);
        assert_eq!(plan.changes[0]["pads_after"], 3);
        let updated = applied(BOARD_LED, plan);
        let root = konnect_sexp::parse_sexp(&updated).expect("the edited board parses");
        let led = root.find_all("footprint")[0];

        // The library's content, turned with the footprint.
        assert_eq!(led.find_all("pad").len(), 3);
        assert!(updated.contains("(descr \"new description\")"));
        assert!(updated.contains("(tags \"led new\")"));
        assert!(!updated.contains("old description"));
        assert!(
            updated.contains("(at 0 -2.3 90)"),
            "the peg hole turns with the footprint"
        );
        assert!(
            updated.contains("(at -1.27 0 -90)"),
            "180 + 90 is written as -90"
        );
        assert!(updated.contains("(at 1.27 0 90)"));
        assert!(updated.contains("(size 1.05 1.7)") && !updated.contains("(size 0.9 1.7)"));
        assert!(updated.contains("(property pad_prop_heatsink)"));
        assert!(updated.contains("(end 0 2.5)") && !updated.contains("(end 2 0)"));
        assert!(updated.contains("(at 0 0 180)"), "the user text turns too");
        assert!(updated.contains("(type solid)"));

        // The instance's own.
        assert!(updated.contains("(at 50 60 90)"));
        assert!(updated.contains("(uuid \"00000000-0000-0000-0000-0000000000a1\")"));
        assert!(updated.contains("(property \"Reference\" \"D1\"\n\t\t\t(at 0 -4.075 90)"));
        assert!(updated.contains("(property \"LCSC\" \"C1\""));
        assert!(updated.contains("(path \"/aaaa/bbbb\")"));
        assert!(updated
            .contains("(net \"GND\")\n\t\t\t(pinfunction \"K\")\n\t\t\t(pintype \"passive\")"));
        assert!(updated.contains("(net \"+5V\")"));
        // Mounting from the library, the DNP mark from the board, the
        // library's BOM exclusion not taken.
        assert!(updated.contains("(attr through_hole dnp)"));
        assert!(updated.contains("board.step") && !updated.contains("new.step"));

        // No uuid of the library file or of a removed item is on the board,
        // and none repeats.
        for stale in [
            "22222222",
            "44444444",
            "55555555",
            "0000000000a4",
            "0000000000a5",
        ] {
            assert!(!updated.contains(stale), "{stale} survived");
        }
        let mut uuids: Vec<&str> = updated
            .match_indices("(uuid \"")
            .map(|(at, _)| &updated[at + 7..at + 43])
            .collect();
        let count = uuids.len();
        uuids.sort_unstable();
        uuids.dedup();
        assert_eq!(uuids.len(), count, "a uuid repeats");

        // The other footprint is untouched, and the order KiCad expects holds.
        assert!(updated.contains("(footprint \"Lib:Other\"\n\t\t(layer \"F.Cu\")"));
        let position = |needle: &str| updated.find(needle).unwrap_or_else(|| panic!("{needle}"));
        assert!(position("(attr through_hole dnp)") < position("(fp_circle"));
        assert!(position("(pad \"2\"") < position("(embedded_fonts no)"));
        assert!(position("(embedded_fonts no)") < position("(model "));
    }

    #[test]
    fn replacement_takes_the_librarys_models_only_on_request() {
        let updated = applied(BOARD_LED, replace_led(BOARD_LED, LIBRARY_LED, true));
        assert!(konnect_sexp::parse_sexp(&updated).is_ok());
        assert!(updated.contains("new.step") && !updated.contains("board.step"));
    }

    #[test]
    fn replacement_refuses_what_it_cannot_carry_and_changes_nothing() {
        // A net on a pad the library no longer has.
        let library = LIBRARY_LED.replace("(pad \"2\" thru_hole oval", "(pad \"3\" thru_hole oval");
        let plan = replace_led(BOARD_LED, &library, false);
        assert!(plan.conflict && plan.edits.is_empty() && plan.changes.is_empty());
        assert!(plan.diagnostics[0]["message"]
            .as_str()
            .unwrap()
            .contains("pad(s) 2 carry a net"));

        // The back side.
        let back = BOARD_LED.replacen("(layer \"F.Cu\")", "(layer \"B.Cu\")", 1);
        let plan = replace_led(&back, LIBRARY_LED, false);
        assert!(plan.conflict && plan.edits.is_empty());
        assert!(plan.diagnostics[0]["message"]
            .as_str()
            .unwrap()
            .contains("B.Cu"));

        // Content this rewrite does not know.
        let zoned = LIBRARY_LED.replace(
            "\t(embedded_fonts no)",
            "\t(zone (net 0))\n\t(embedded_fonts no)",
        );
        let plan = replace_led(BOARD_LED, &zoned, false);
        assert!(plan.conflict && plan.edits.is_empty());
        assert!(plan.diagnostics[0]["message"]
            .as_str()
            .unwrap()
            .contains("'zone'"));

        // A reference that is not on the board.
        let references: BTreeSet<String> = ["D9".to_string()].into();
        let selection = ReplaceSelection {
            references: Some(&references),
            library_ids: None,
            reset_3d_models: false,
        };
        let plan = plan_replacement(
            BOARD_LED,
            &selection,
            &|_| Ok(LIBRARY_LED.to_string()),
            &numbered_uuids(),
        )
        .unwrap();
        assert!(plan.conflict);
        assert_eq!(plan.diagnostics[0]["code"], "reference_not_found");
    }

    #[test]
    fn replacement_selects_by_library_id_and_its_revision_follows_both_sides() {
        let ids: BTreeSet<String> = ["Lib:LED".to_string()].into();
        let selection = ReplaceSelection {
            references: None,
            library_ids: Some(&ids),
            reset_3d_models: false,
        };
        let plan_with = |board: &str, library: &str| {
            let library = library.to_string();
            plan_replacement(
                board,
                &selection,
                &move |_| Ok(library.clone()),
                &numbered_uuids(),
            )
            .unwrap()
        };
        let plan = plan_with(BOARD_LED, LIBRARY_LED);
        assert_eq!(plan.changes.len(), 1);
        assert_eq!(plan.changes[0]["reference"], "D1");
        let revision = plan.revision("t");
        // New uuids do not change the revision; the library and the board do.
        assert_eq!(revision, plan_with(BOARD_LED, LIBRARY_LED).revision("t"));
        assert_ne!(
            revision,
            plan_with(BOARD_LED, &LIBRARY_LED.replace("1.05", "1.1")).revision("t")
        );
        assert_ne!(
            revision,
            plan_with(
                &BOARD_LED.replace("(at 50 60 90)", "(at 51 60 90)"),
                LIBRARY_LED
            )
            .revision("t")
        );
    }

    #[test]
    fn the_live_boards_footprint_header_does_not_change_the_plan() {
        // SaveDocumentToString writes (version …) (generator …) into every
        // footprint; the saved file has none. Both must plan alike, or an
        // apply planned on the live board is refused on the file.
        let live = BOARD_LED.replacen(
            "(footprint \"Lib:LED\"\n\t\t(layer \"F.Cu\")",
            "(footprint \"Lib:LED\"\n\t\t(version 20260206)\n\t\t(generator \"pcbnew\")\n\t\t(generator_version \"10.0\")\n\t\t(layer \"F.Cu\")",
            1,
        );
        assert_ne!(live, BOARD_LED);
        let on_live = replace_led(&live, LIBRARY_LED, false);
        let on_file = replace_led(BOARD_LED, LIBRARY_LED, false);
        assert!(!on_live.conflict, "{:#?}", on_live.diagnostics);
        assert_eq!(on_live.revision("t"), on_file.revision("t"));
    }

    #[test]
    fn angles_and_attributes_are_written_as_kicad_writes_them() {
        assert_eq!(turned_at("(at 1 2)", 0.0).unwrap(), "(at 1 2)");
        assert_eq!(turned_at("(at 1 2)", 90.0).unwrap(), "(at 1 2 90)");
        assert_eq!(turned_at("(at 1 2 180)", 90.0).unwrap(), "(at 1 2 -90)");
        assert_eq!(turned_at("(at 1 2 90)", -90.0).unwrap(), "(at 1 2)");
        assert_eq!(
            turned_at("(at 0 0 90 unlocked)", 90.0).unwrap(),
            "(at 0 0 180 unlocked)"
        );
        assert!(turned_at("(size 1 2)", 0.0).is_err());

        assert_eq!(
            merged_attr(
                Some("(attr smd exclude_from_bom)"),
                Some("(attr through_hole dnp board_only)")
            ),
            Some("(attr smd board_only dnp)".to_string())
        );
        assert_eq!(
            merged_attr(Some("(attr smd allow_missing_courtyard)"), None),
            Some("(attr smd allow_missing_courtyard)".to_string())
        );
        assert_eq!(
            merged_attr(None, Some("(attr exclude_from_pos_files)")),
            Some("(attr exclude_from_pos_files)".to_string())
        );
        assert_eq!(merged_attr(None, None), None);
    }
}

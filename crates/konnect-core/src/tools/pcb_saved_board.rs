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
        let remaining = live_planner(&reloaded)?;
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
    let updated = apply_edits(content.clone(), plan.edits);
    let root = konnect_sexp::parse_sexp(&updated).map_err(|error| {
        anyhow!("the edited board would not parse ({error}); nothing was changed")
    })?;
    if root.head() != Some("kicad_pcb") {
        bail!("the edited board would not be a (kicad_pcb …) form; nothing was changed");
    }
    let after = planner(&updated)?;
    if !after.changes.is_empty() {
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

#[cfg(test)]
mod tests {
    use super::*;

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
}

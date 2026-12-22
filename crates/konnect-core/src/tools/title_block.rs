//! The `(title_block …)` of a sheet or a board: KiCad's Page Settings text.
//! Shared by `set_schematic_title_block` and `set_board_title_block`.

use crate::mcp::protocol::CallToolResult;
use anyhow::{anyhow, bail, Result};
use konnect_sexp::writer::{find_direct_child_blocks, SexpEdit};
use konnect_sexp::SexpNode;
use serde_json::{json, Value};

/// The fields in the order KiCad writes them: argument name, file token.
const FIELDS: &[(&str, &str)] = &[
    ("title", "title"),
    ("date", "date"),
    ("revision", "rev"),
    ("company", "company"),
];

pub(crate) fn schema_properties() -> Value {
    json!({
        "title": { "type": "string", "description": "Empty clears it; leave out to keep it" },
        "date": { "type": "string", "description": "Issue date as text; empty clears it; leave out to keep it" },
        "revision": { "type": "string", "description": "Empty clears it; leave out to keep it" },
        "company": { "type": "string", "description": "Empty clears it; leave out to keep it" }
    })
}

/// The fields a call names. One that is left out is kept as it is.
#[derive(Debug, Clone)]
pub(crate) struct TitleBlock(Vec<(&'static str, String)>);

impl TitleBlock {
    pub(crate) fn from_args(args: &Value) -> std::result::Result<Self, CallToolResult> {
        let mut fields = Vec::new();
        for (name, token) in FIELDS {
            match &args[*name] {
                Value::Null => {}
                Value::String(text) if !text.contains(['\n', '\r']) => {
                    fields.push((*token, text.clone()))
                }
                _ => {
                    return Err(crate::tools::invalid_arg(
                        name,
                        "must be a single line of text",
                    ))
                }
            }
        }
        if fields.is_empty() {
            return Err(crate::tools::invalid_arg(
                "title",
                "name at least one of title, date, revision and company",
            ));
        }
        Ok(TitleBlock(fields))
    }

    /// The edit that gives `content` (a file whose root form is `root`) these
    /// fields and what changes, or `None` when it has them. Comments and the
    /// fields not named stay.
    pub(crate) fn plan(&self, content: &str, root: &str) -> Result<Option<(SexpEdit, Value)>> {
        let blocks = find_direct_child_blocks(content, root);
        let head = |start: usize| {
            content[start + 1..]
                .split(|c: char| c.is_whitespace() || c == ')' || c == '(')
                .next()
                .unwrap_or("")
        };
        let old = blocks
            .iter()
            .copied()
            .find(|(start, _)| head(*start) == "title_block");
        let node = old
            .map(|(start, end)| {
                konnect_sexp::parse_sexp(&content[start..end])
                    .map_err(|error| anyhow!("the title block does not parse: {error}"))
            })
            .transpose()?;
        let before = |token: &str| -> String {
            node.as_ref()
                .and_then(|node| node.find(token))
                .and_then(|field| field.get(1))
                .and_then(SexpNode::as_str)
                .unwrap_or("")
                .to_string()
        };
        let mut changed = serde_json::Map::new();
        let mut lines = Vec::new();
        for (name, token) in FIELDS {
            let was = before(token);
            let now = self
                .0
                .iter()
                .find(|(named, _)| named == token)
                .map_or_else(|| was.clone(), |(_, text)| text.clone());
            if was != now {
                changed.insert(name.to_string(), json!({ "before": was, "after": now }));
            }
            if !now.is_empty() {
                let text = now.replace('\\', "\\\\").replace('"', "\\\"");
                lines.push(format!("({token} \"{text}\")"));
            }
        }
        if changed.is_empty() {
            return Ok(None);
        }
        if let Some((start, end)) = old {
            let block = &content[start..end];
            lines.extend(
                find_direct_child_blocks(block, "title_block")
                    .into_iter()
                    .map(|(start, end)| block[start..end].to_string())
                    .filter(|child| child.starts_with("(comment")),
            );
        }
        let mut block = String::from("(title_block");
        for line in &lines {
            block.push_str(&format!("\n\t\t{line}"));
        }
        block.push_str("\n\t)");
        let edit = match old {
            Some((start, end)) => SexpEdit::replace(start, end, block),
            None => {
                // KiCad writes it right after the paper size.
                let Some((_, end)) = blocks
                    .iter()
                    .copied()
                    .find(|(start, _)| head(*start) == "paper")
                else {
                    bail!("the file names no paper size, which the title block follows");
                };
                SexpEdit::insert(end, format!("\n\t{block}"))
            }
        };
        Ok(Some((edit, Value::Object(changed))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use konnect_sexp::writer::apply_edits;

    const SHEET: &str = "(kicad_sch\n\t(version 20260306)\n\t(paper \"A3\")\n\t(lib_symbols)\n)\n";

    fn set(content: &str, args: Value) -> Option<String> {
        let block = TitleBlock::from_args(&args).unwrap();
        block
            .plan(content, "kicad_sch")
            .unwrap()
            .map(|(edit, _)| apply_edits(content.to_string(), vec![edit]))
    }

    #[test]
    fn a_title_block_is_added_after_the_paper_and_then_left_alone() {
        let args = json!({ "title": "A \"b\" \\ c", "revision": "1" });
        let out = set(SHEET, args.clone()).unwrap();
        assert!(out.contains(
            "(paper \"A3\")\n\t(title_block\n\t\t(title \"A \\\"b\\\" \\\\ c\")\n\t\t(rev \"1\")\n\t)\n\t(lib_symbols)"
        ), "{out}");
        assert!(set(&out, args).is_none());
    }

    #[test]
    fn fields_not_named_and_comments_stay_and_an_empty_text_clears() {
        let old = SHEET.replace(
            "\t(lib_symbols)",
            "\t(title_block\n\t\t(title \"Old\")\n\t\t(date \"2026\")\n\t\t(comment 1 \"kept\")\n\t)\n\t(lib_symbols)",
        );
        let out = set(&old, json!({ "title": "New", "date": "", "company": "C" })).unwrap();
        assert!(out.contains(
            "(title_block\n\t\t(title \"New\")\n\t\t(company \"C\")\n\t\t(comment 1 \"kept\")\n\t)"
        ), "{out}");
        assert_eq!(out.matches("(title_block").count(), 1);
    }

    #[test]
    fn a_call_without_a_field_or_with_two_lines_is_refused() {
        assert!(TitleBlock::from_args(&json!({})).is_err());
        assert!(TitleBlock::from_args(&json!({ "title": "a\nb" })).is_err());
        assert!(TitleBlock::from_args(&json!({ "title": 1 })).is_err());
    }
}

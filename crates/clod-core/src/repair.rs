//! JSON-encoded array argument repair at the tool response boundary.
//!
//! Some CLI records deliver a declared-array argument as a string containing
//! JSON array text. When the original wire tool name matches exactly one
//! requested tool and that tool's schema declares a property with a literal
//! array type, clod decodes that one string so the client receives the actual
//! array. Everything else crosses the boundary unchanged; the client still
//! owns tool execution and full input validation.
use crate::request::{Request, TOOL_PREFIX};
use alloc::{string::String, vec::Vec};
use serde_json::Value;

/// Property names declared as literal arrays for the tool the wire name
/// matches. `None` means no repair is possible: zero or multiple tools match
/// the wire name (its bare form or its generated `mcp__oc__` alias), the
/// schema root is skipped, or no candidate field is a plain array type.
pub fn eligible_fields(request: &Request, wire_name: &str) -> Option<Vec<String>> {
    let mut matches = request.tools.iter().filter(|tool| {
        tool.get("name")
            .and_then(Value::as_str)
            .is_some_and(|name| name == wire_name || prefixed(name) == wire_name)
    });
    let tool = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    let schema = tool.get("input_schema")?;
    if skipped(schema) {
        return None;
    }
    let properties = schema.get("properties")?.as_object()?;
    let mut fields = Vec::new();
    for (name, property) in properties {
        if !skipped(property) && property.get("type").and_then(Value::as_str) == Some("array") {
            fields.push(name.clone());
        }
    }
    (!fields.is_empty()).then_some(fields)
}

/// Decodes eligible fields whose value is a string whose entire content is one
/// JSON array. Already-typed arrays, other values, undecodable strings and
/// malformed outer input yield `None` (leave unchanged). Never coerces
/// numbers, booleans, objects or strings that do not decode to an array. A
/// candidate string whose numeric tokens would not survive a serde_json
/// round trip is left alone too: decoding would reserialize those tokens as
/// typed values, changing the delivered argument.
pub fn repair(input: &Value, fields: &[String]) -> Option<Value> {
    let object = input.as_object()?;
    let mut fixed = object.clone();
    let mut repaired = false;
    for name in fields {
        if let Some(Value::String(text)) = fixed.get(name.as_str()) {
            if !numbers_round_trip(text) {
                continue;
            }
            if let Ok(array) = serde_json::from_str::<Value>(text) {
                if array.is_array() {
                    fixed.insert(name.clone(), array);
                    repaired = true;
                }
            }
        }
    }
    repaired.then_some(Value::Object(fixed))
}

/// True when every JSON numeric token outside quoted strings survives a
/// serde_json parse/reserialize round trip byte-for-byte, so reserializing a
/// parsed copy of `text` cannot alter any numeric value. Digits inside
/// strings are quoted text, not numeric tokens, and never match here. Any
/// token the configured number representation cannot reproduce exactly
/// conservatively fails the whole text.
pub fn numbers_round_trip(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut i = 0;
    let mut in_string = false;
    let mut escaped = false;
    while i < bytes.len() {
        if in_string {
            if escaped {
                escaped = false;
            } else if bytes[i] == b'\\' {
                escaped = true;
            } else if bytes[i] == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        match bytes[i] {
            b'"' => in_string = true,
            b'-' | b'0'..=b'9' => {
                let start = i;
                i += 1;
                while i < bytes.len()
                    && matches!(bytes[i], b'-' | b'+' | b'.' | b'0'..=b'9' | b'e' | b'E')
                {
                    i += 1;
                }
                let token = &text[start..i];
                let round = serde_json::from_str::<serde_json::Number>(token)
                    .ok()
                    .map(|number| serde_json::to_string(&number).ok().as_deref() == Some(token))
                    .unwrap_or(false);
                if !round {
                    return false;
                }
                continue;
            }
            _ => (),
        }
        i += 1;
    }
    true
}

fn prefixed(name: &str) -> String {
    alloc::format!("{TOOL_PREFIX}{name}")
}

/// A declared dialect outside the standard draft-07 meta-schema URI, or a
/// reference, composition or conditional keyword makes evaluation ambiguous;
/// skip the schema or field rather than resolving references or evaluating
/// branches. A non-string `$schema` declaration is invalid and never counts
/// as draft-07.
fn skipped(schema: &Value) -> bool {
    let dialect = match schema.get("$schema") {
        Some(declared) => !declared_draft07(declared),
        None => false,
    };
    dialect
        || [
            "$ref", "allOf", "anyOf", "oneOf", "not", "if", "then", "else",
        ]
        .into_iter()
        .any(|keyword| schema.get(keyword).is_some())
}

/// Only the standard draft-07 meta-schema URI in its http and https forms,
/// with or without an empty fragment, names a dialect this boundary
/// interprets. Anything else — including strings that merely contain
/// "draft-07" — declares a dialect clod does not evaluate.
fn declared_draft07(declared: &Value) -> bool {
    let Some(uri) = declared.as_str() else {
        return false;
    };
    let bare = uri.strip_suffix('#').unwrap_or(uri);
    matches!(
        bare,
        "http://json-schema.org/draft-07/schema" | "https://json-schema.org/draft-07/schema"
    )
}

#[cfg(test)]
mod tests;

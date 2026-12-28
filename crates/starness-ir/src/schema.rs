use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value as JsonValue, json};

use crate::StateId;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TypeShape {
    Null,
    Bool,
    Int,
    Float,
    Str,
    Any,
    List(Box<TypeShape>),
    Dict(Box<TypeShape>),
    Union(Vec<TypeShape>),
    Enum(Vec<String>),
    Record(Vec<RecordFieldShape>),
    Named(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordFieldShape {
    pub name: String,
    pub shape: TypeShape,
    pub has_default: bool,
}

impl TypeShape {
    pub fn allows_null(&self, defs: &BTreeMap<String, TypeShape>) -> bool {
        let mut visited = HashSet::new();
        self.allows_null_inner(defs, &mut visited)
    }

    fn allows_null_inner<'a>(
        &'a self,
        defs: &'a BTreeMap<String, TypeShape>,
        visited: &mut HashSet<&'a str>,
    ) -> bool {
        match self {
            Self::Null | Self::Any => true,
            Self::Union(items) => items.iter().any(|i| i.allows_null_inner(defs, visited)),
            Self::Named(name) => {
                if !visited.insert(name.as_str()) {
                    return false;
                }
                let result = defs
                    .get(name)
                    .is_some_and(|d| d.allows_null_inner(defs, visited));
                visited.remove(name.as_str());
                result
            }
            _ => false,
        }
    }

    pub fn to_json_schema(&self, defs: &BTreeMap<String, TypeShape>) -> JsonValue {
        let mut visited = HashSet::new();
        self.to_json_schema_inner(defs, &mut visited)
    }

    fn to_json_schema_inner<'a>(
        &'a self,
        defs: &'a BTreeMap<String, TypeShape>,
        visited: &mut HashSet<&'a str>,
    ) -> JsonValue {
        match self {
            Self::Null => json!({ "type": "null" }),
            Self::Bool => json!({ "type": "boolean" }),
            Self::Int => json!({ "type": "integer" }),
            Self::Float => json!({ "type": "number" }),
            Self::Str => json!({ "type": "string" }),
            Self::Any => json!({}),
            Self::List(item) => json!({
                "type": "array",
                "items": item.to_json_schema_inner(defs, visited),
            }),
            Self::Dict(val) => json!({
                "type": "object",
                "additionalProperties": val.to_json_schema_inner(defs, visited),
            }),
            Self::Enum(variants) => json!({
                "type": "string",
                "enum": variants,
            }),
            Self::Union(items) => {
                let mut non_null = Vec::new();
                let mut has_null = false;
                for item in items {
                    if matches!(item, Self::Null) {
                        has_null = true;
                    } else {
                        non_null.push(item.to_json_schema_inner(defs, visited));
                    }
                }
                if has_null && non_null.len() == 1 {
                    let mut single = non_null.into_iter().next().unwrap();
                    if let Some(obj) = single.as_object_mut()
                        && let Some(JsonValue::String(t)) = obj.get("type").cloned()
                        && !obj.contains_key("enum")
                    {
                        obj.insert("type".to_owned(), json!([t, "null"]));
                        return single;
                    }
                    return json!({ "anyOf": [single, { "type": "null" }] });
                }
                let mut all = non_null;
                if has_null {
                    all.push(json!({ "type": "null" }));
                }
                json!({ "anyOf": all })
            }
            Self::Record(fields) => {
                let mut props = Map::new();
                let mut required = Vec::new();
                for f in fields {
                    props.insert(f.name.clone(), f.shape.to_json_schema_inner(defs, visited));
                    if !f.has_default && !f.shape.allows_null_inner(defs, visited) {
                        required.push(JsonValue::String(f.name.clone()));
                    }
                }
                json!({
                    "type": "object",
                    "properties": props,
                    "required": required,
                    "additionalProperties": false,
                })
            }
            Self::Named(name) => {
                if !visited.insert(name.as_str()) {
                    return json!({});
                }
                let schema = match defs.get(name) {
                    Some(resolved) => resolved.to_json_schema_inner(defs, visited),
                    None => json!({}),
                };
                visited.remove(name.as_str());
                schema
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NamedTypeSchema {
    pub name: String,
    pub shape: TypeShape,
    pub json_schema: JsonValue,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventDef {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload_schema: Option<NamedTypeSchema>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// Wire/CLI representation of an event accepted by the active state configuration,
/// carrying its optional JSON Schema payload contract and human description.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AcceptedEventInfo {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload_schema: Option<JsonValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// Validates an event `payload` against a JSON Schema object produced by [`TypeShape::to_json_schema`].
///
/// Enforces `required`, `enum`, and primitive/container `type` checks identically across
/// `starness serve`, `starness run`, and the interactive TUI.
pub fn validate_event_payload_schema(schema: &JsonValue, payload: &JsonValue) -> Result<(), String> {
    let Some(schema_obj) = schema.as_object() else {
        return Ok(());
    };
    let payload_obj = match payload {
        JsonValue::Object(map) => map,
        JsonValue::Null => {
            let req = schema_obj
                .get("required")
                .and_then(JsonValue::as_array)
                .map(|a| a.iter().filter_map(JsonValue::as_str).collect::<Vec<_>>())
                .unwrap_or_default();
            if req.is_empty() {
                return Ok(());
            }
            return Err(format!("missing required field(s): {}", req.join(", ")));
        }
        _ => return Err("payload must be a JSON object".to_owned()),
    };
    if let Some(req) = schema_obj.get("required").and_then(JsonValue::as_array) {
        let missing: Vec<&str> = req
            .iter()
            .filter_map(JsonValue::as_str)
            .filter(|k| !payload_obj.contains_key(*k) || payload_obj[*k].is_null())
            .collect();
        if !missing.is_empty() {
            return Err(format!("missing required field(s): {}", missing.join(", ")));
        }
    }
    if let Some(props) = schema_obj.get("properties").and_then(JsonValue::as_object) {
        for (field, val) in payload_obj {
            if let Some(prop_schema) = props.get(field).and_then(JsonValue::as_object) {
                if let Some(enum_vals) = prop_schema.get("enum").and_then(JsonValue::as_array)
                    && !enum_vals.contains(val)
                {
                    return Err(format!("field `{field}` must be one of {enum_vals:?}"));
                }
                if let Some(ty) = prop_schema.get("type") {
                    let allowed: Vec<&str> = match ty {
                        JsonValue::String(s) => vec![s.as_str()],
                        JsonValue::Array(arr) => arr.iter().filter_map(JsonValue::as_str).collect(),
                        _ => Vec::new(),
                    };
                    if !allowed.is_empty() {
                        let ok = allowed.iter().any(|t| match *t {
                            "null" => val.is_null(),
                            "boolean" => val.is_boolean(),
                            "integer" => val.is_i64() || val.is_u64(),
                            "number" => val.is_number(),
                            "string" => val.is_string(),
                            "array" => val.is_array(),
                            "object" => val.is_object(),
                            _ => true,
                        });
                        if !ok {
                            return Err(format!(
                                "field `{field}` has invalid type (expected {})",
                                allowed.join(" | ")
                            ));
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

/// Formats a JSON Schema property as a concise Starlark-aligned type hint
/// (`str`, `int`, `float`, `bool`, `dict`, `list[str]`, `str | None`, `enum`).
pub fn format_starlark_type(prop: &JsonValue) -> String {
    fn map_json_type(t: Option<&str>) -> &'static str {
        match t {
            Some("string") => "str",
            Some("integer") => "int",
            Some("number") => "float",
            Some("boolean") => "bool",
            Some("object") => "dict",
            Some("array") => "list",
            Some("null") => "None",
            _ => "any",
        }
    }

    let Some(obj) = prop.as_object() else {
        return "any".to_owned();
    };
    if obj
        .get("enum")
        .and_then(JsonValue::as_array)
        .is_some_and(|a| !a.is_empty())
    {
        return "enum".to_owned();
    }
    if let Some(any_of) = obj.get("anyOf").and_then(JsonValue::as_array) {
        let mut parts = Vec::new();
        let mut has_null = false;
        for variant in any_of {
            if variant.get("type").and_then(JsonValue::as_str) == Some("null") {
                has_null = true;
            } else {
                parts.push(format_starlark_type(variant));
            }
        }
        if has_null {
            parts.push("None".to_owned());
        }
        if !parts.is_empty() {
            return parts.join(" | ");
        }
    }
    match obj.get("type") {
        Some(JsonValue::Array(types)) => {
            let has_null = types.iter().any(|t| t.as_str() == Some("null"));
            let non_null = types
                .iter()
                .filter_map(JsonValue::as_str)
                .find(|t| *t != "null");
            let base = if non_null == Some("array") {
                let item = obj
                    .get("items")
                    .map(format_starlark_type)
                    .unwrap_or_else(|| "any".to_owned());
                format!("list[{item}]")
            } else {
                map_json_type(non_null).to_owned()
            };
            if has_null {
                format!("{base} | None")
            } else {
                base
            }
        }
        Some(JsonValue::String(s)) if s == "array" => {
            let item = obj
                .get("items")
                .map(format_starlark_type)
                .unwrap_or_else(|| "any".to_owned());
            format!("list[{item}]")
        }
        Some(JsonValue::String(s)) => map_json_type(Some(s.as_str())).to_owned(),
        _ => "any".to_owned(),
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MachineSchema {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub types: BTreeMap<String, TypeShape>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<NamedTypeSchema>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<NamedTypeSchema>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub events: BTreeMap<String, EventDef>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub final_outputs: BTreeMap<StateId, NamedTypeSchema>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn type_shape_json_schema_and_machine_schema_serde_roundtrip() {
        let mut types = BTreeMap::new();
        types.insert(
            "Severity".to_owned(),
            TypeShape::Enum(vec!["LOW".to_owned(), "HIGH".to_owned()]),
        );
        let ctx_shape = TypeShape::Record(vec![
            RecordFieldShape {
                name: "severity".to_owned(),
                shape: TypeShape::Named("Severity".to_owned()),
                has_default: false,
            },
            RecordFieldShape {
                name: "note".to_owned(),
                shape: TypeShape::Union(vec![TypeShape::Str, TypeShape::Null]),
                has_default: false,
            },
        ]);
        let ctx_json = ctx_shape.to_json_schema(&types);
        assert_eq!(ctx_json["required"], json!(["severity"]));
        assert_eq!(
            ctx_json["properties"]["severity"]["enum"],
            json!(["LOW", "HIGH"])
        );
        assert_eq!(
            ctx_json["properties"]["note"]["type"],
            json!(["string", "null"])
        );

        let mut events = BTreeMap::new();
        events.insert(
            "APPROVE".to_owned(),
            EventDef {
                name: "APPROVE".to_owned(),
                payload_schema: None,
                description: Some("Approve request".to_owned()),
            },
        );
        let schema = MachineSchema {
            types,
            input: None,
            context: Some(NamedTypeSchema {
                name: "Ctx".to_owned(),
                shape: ctx_shape,
                json_schema: ctx_json,
            }),
            events,
            final_outputs: BTreeMap::new(),
        };

        let encoded = serde_json::to_string(&schema).expect("serialize MachineSchema");
        let decoded: MachineSchema =
            serde_json::from_str(&encoded).expect("deserialize MachineSchema");
        assert_eq!(decoded, schema);
    }

    #[test]
    fn type_shape_guards_cycles_reuses_dag_nodes_and_leaves_unresolved_named_open() {
        let mut defs = BTreeMap::new();
        let self_node = TypeShape::Record(vec![RecordFieldShape {
            name: "next".to_owned(),
            shape: TypeShape::Union(vec![TypeShape::Named("Node".to_owned()), TypeShape::Null]),
            has_default: false,
        }]);
        defs.insert("Node".to_owned(), self_node);
        let node_ref = TypeShape::Named("Node".to_owned());
        assert!(!node_ref.allows_null(&defs));
        let node_schema = node_ref.to_json_schema(&defs);
        assert_eq!(
            node_schema["properties"]["next"],
            json!({ "anyOf": [{}, { "type": "null" }] })
        );

        defs.insert("A".to_owned(), TypeShape::Named("B".to_owned()));
        defs.insert("B".to_owned(), TypeShape::Named("A".to_owned()));
        assert!(!TypeShape::Named("A".to_owned()).allows_null(&defs));
        assert_eq!(TypeShape::Named("A".to_owned()).to_json_schema(&defs), json!({}));

        defs.insert(
            "Severity".to_owned(),
            TypeShape::Enum(vec!["LOW".to_owned(), "HIGH".to_owned()]),
        );
        let pair = TypeShape::Record(vec![
            RecordFieldShape {
                name: "a".to_owned(),
                shape: TypeShape::Named("Severity".to_owned()),
                has_default: false,
            },
            RecordFieldShape {
                name: "b".to_owned(),
                shape: TypeShape::Named("Severity".to_owned()),
                has_default: false,
            },
        ]);
        let pair_schema = pair.to_json_schema(&defs);
        assert_eq!(
            pair_schema["properties"]["a"],
            json!({ "type": "string", "enum": ["LOW", "HIGH"] })
        );
        assert_eq!(
            pair_schema["properties"]["b"],
            json!({ "type": "string", "enum": ["LOW", "HIGH"] })
        );

        assert_eq!(
            TypeShape::Named("Missing".to_owned()).to_json_schema(&defs),
            json!({})
        );
    }

    #[test]
    fn validate_event_payload_schema_enforces_required_enum_and_types() {
        let schema = json!({
            "type": "object",
            "properties": {
                "text": { "type": "string" },
                "severity": { "type": "string", "enum": ["LOW", "HIGH"] },
                "retries": { "type": "integer" },
                "note": { "type": ["string", "null"] }
            },
            "required": ["text", "severity"]
        });

        assert!(validate_event_payload_schema(&schema, &json!({
            "text": "hello",
            "severity": "HIGH",
            "retries": 3,
            "note": null
        })).is_ok());
        assert!(
            validate_event_payload_schema(&schema, &JsonValue::Null)
                .unwrap_err()
                .contains("missing required field(s): text, severity")
        );
        assert!(
            validate_event_payload_schema(&schema, &json!({ "text": "hi", "severity": "MED" }))
                .unwrap_err()
                .contains("must be one of")
        );
        assert!(
            validate_event_payload_schema(
                &schema,
                &json!({ "text": "hi", "severity": "LOW", "retries": "three" })
            )
            .unwrap_err()
            .contains("invalid type")
        );
    }

    #[test]
    fn format_starlark_type_matches_web_ui_hints() {
        assert_eq!(format_starlark_type(&json!({"type": "string"})), "str");
        assert_eq!(format_starlark_type(&json!({"type": "integer"})), "int");
        assert_eq!(format_starlark_type(&json!({"type": "number"})), "float");
        assert_eq!(format_starlark_type(&json!({"type": "boolean"})), "bool");
        assert_eq!(
            format_starlark_type(&json!({"type": ["string", "null"]})),
            "str | None"
        );
        assert_eq!(
            format_starlark_type(&json!({"type": "array", "items": {"type": "string"}})),
            "list[str]"
        );
        assert_eq!(
            format_starlark_type(&json!({"type": "string", "enum": ["A", "B"]})),
            "enum"
        );
    }
}

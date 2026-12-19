use std::collections::BTreeMap;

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
        match self {
            Self::Null | Self::Any => true,
            Self::Union(items) => items.iter().any(|i| i.allows_null(defs)),
            Self::Named(name) => defs.get(name).is_some_and(|d| d.allows_null(defs)),
            _ => false,
        }
    }

    pub fn to_json_schema(&self, defs: &BTreeMap<String, TypeShape>) -> JsonValue {
        match self {
            Self::Null => json!({ "type": "null" }),
            Self::Bool => json!({ "type": "boolean" }),
            Self::Int => json!({ "type": "integer" }),
            Self::Float => json!({ "type": "number" }),
            Self::Str => json!({ "type": "string" }),
            Self::Any => json!({}),
            Self::List(item) => json!({
                "type": "array",
                "items": item.to_json_schema(defs),
            }),
            Self::Dict(val) => json!({
                "type": "object",
                "additionalProperties": val.to_json_schema(defs),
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
                        non_null.push(item.to_json_schema(defs));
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
                    props.insert(f.name.clone(), f.shape.to_json_schema(defs));
                    if !f.has_default && !f.shape.allows_null(defs) {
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
            Self::Named(name) => match defs.get(name) {
                Some(resolved) => resolved.to_json_schema(defs),
                None => json!({ "type": "string" }),
            },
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

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MachineSchema {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub types: BTreeMap<String, TypeShape>,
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
}

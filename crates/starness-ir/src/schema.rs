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
}

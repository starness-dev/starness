use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Built-in runtime effect services provided by `@starness/*` modules and the prelude.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum BuiltinService {
    Http,
    Exec,
    Acp,
    Mcp,
    Decide,
    Llm,
    Batch,
    Statechart,
}

impl BuiltinService {
    pub const ALL: [Self; 8] = [
        Self::Http,
        Self::Exec,
        Self::Acp,
        Self::Mcp,
        Self::Decide,
        Self::Llm,
        Self::Batch,
        Self::Statechart,
    ];

    pub const fn service_name(self) -> &'static str {
        match self {
            Self::Http => "__starness_builtin_http__",
            Self::Exec => "__starness_builtin_exec__",
            Self::Acp => "__starness_builtin_acp__",
            Self::Mcp => "__starness_builtin_mcp__",
            Self::Decide => "__starness_builtin_decide__",
            Self::Llm => "__starness_builtin_llm__",
            Self::Batch => "__starness_builtin_batch__",
            Self::Statechart => "__starness_builtin_statechart__",
        }
    }

    pub const fn display_kind(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Exec => "exec",
            Self::Acp => "acp",
            Self::Mcp => "mcp",
            Self::Decide => "decide",
            Self::Llm => "llm",
            Self::Batch => "batch",
            Self::Statechart => "statechart",
        }
    }

    pub const fn module_name(self) -> &'static str {
        match self {
            Self::Http => "@starness/http",
            Self::Exec => "@starness/exec",
            Self::Acp => "@starness/acp",
            Self::Mcp => "@starness/mcp",
            Self::Decide => "@starness/decide",
            Self::Llm => "@starness/llm",
            Self::Batch => "@starness/batch",
            Self::Statechart => "@starness/statechart",
        }
    }

    pub fn from_service_name(name: &str) -> Option<Self> {
        match name {
            "__starness_builtin_http__" => Some(Self::Http),
            "__starness_builtin_exec__" => Some(Self::Exec),
            "__starness_builtin_acp__" => Some(Self::Acp),
            "__starness_builtin_mcp__" => Some(Self::Mcp),
            "__starness_builtin_decide__" => Some(Self::Decide),
            "__starness_builtin_llm__" => Some(Self::Llm),
            "__starness_builtin_batch__" => Some(Self::Batch),
            "__starness_builtin_statechart__" => Some(Self::Statechart),
            _ => None,
        }
    }
}

impl fmt::Display for BuiltinService {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.service_name())
    }
}

/// Typed identifier for an invoked service: either a built-in `@starness/*` driver or a custom host service.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ServiceRef {
    Builtin(BuiltinService),
    Custom(String),
}

impl ServiceRef {
    pub fn parse(raw: &str) -> Self {
        match BuiltinService::from_service_name(raw) {
            Some(builtin) => Self::Builtin(builtin),
            None => Self::Custom(raw.to_owned()),
        }
    }

    pub fn as_service_name(&self) -> &str {
        match self {
            Self::Builtin(builtin) => builtin.service_name(),
            Self::Custom(name) => name.as_str(),
        }
    }

    pub const fn builtin(&self) -> Option<BuiltinService> {
        match self {
            Self::Builtin(builtin) => Some(*builtin),
            Self::Custom(_) => None,
        }
    }

    pub fn display_label(&self) -> &str {
        match self {
            Self::Builtin(builtin) => builtin.display_kind(),
            Self::Custom(name) => name.as_str(),
        }
    }
}

impl From<&str> for ServiceRef {
    fn from(value: &str) -> Self {
        Self::parse(value)
    }
}

impl From<String> for ServiceRef {
    fn from(value: String) -> Self {
        match BuiltinService::from_service_name(&value) {
            Some(builtin) => Self::Builtin(builtin),
            None => Self::Custom(value),
        }
    }
}

impl fmt::Display for ServiceRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_service_name())
    }
}

impl Serialize for ServiceRef {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_service_name())
    }
}

impl<'de> Deserialize<'de> for ServiceRef {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Ok(Self::from(raw))
    }
}

/// Mutually exclusive payload specification for [`crate::ActionDef::Emit`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum EmitPayload {
    Static(serde_json::Value),
    DynamicSlot(usize),
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use serde_json::json;

    use super::*;
    use crate::{ActionDef, FinalOutput};

    #[test]
    fn builtin_service_all_round_trips_and_is_unique() {
        let mut names = HashSet::new();
        let mut kinds = HashSet::new();
        let mut modules = HashSet::new();
        for svc in BuiltinService::ALL {
            assert_eq!(BuiltinService::from_service_name(svc.service_name()), Some(svc));
            assert!(names.insert(svc.service_name()));
            assert!(kinds.insert(svc.display_kind()));
            assert!(modules.insert(svc.module_name()));
        }
        assert_eq!(BuiltinService::from_service_name("FETCH_USER"), None);
    }

    #[test]
    fn service_ref_serializes_transparently_as_string() {
        for svc in BuiltinService::ALL {
            let sr = ServiceRef::Builtin(svc);
            let encoded = serde_json::to_string(&sr).unwrap();
            assert_eq!(encoded, serde_json::to_string(svc.service_name()).unwrap());
            let decoded: ServiceRef = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded, sr);
            assert_eq!(decoded.builtin(), Some(svc));
            assert_eq!(decoded.display_label(), svc.display_kind());
            assert_eq!(decoded.to_string(), svc.service_name());
        }

        let custom = ServiceRef::from("FETCH_USER");
        assert_eq!(custom, ServiceRef::Custom("FETCH_USER".to_owned()));
        assert_eq!(custom.builtin(), None);
        assert_eq!(custom.display_label(), "FETCH_USER");
        let encoded = serde_json::to_string(&custom).unwrap();
        assert_eq!(encoded, "\"FETCH_USER\"");
        let decoded: ServiceRef = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, custom);
    }

    #[test]
    fn emit_payload_and_final_output_use_typed_usize_slots() {
        let static_emit = ActionDef::Emit {
            event: "PROGRESS".to_owned(),
            payload: EmitPayload::Static(json!({"pct": 50})),
        };
        let dynamic_emit = ActionDef::Emit {
            event: "PROGRESS".to_owned(),
            payload: EmitPayload::DynamicSlot(3),
        };
        assert_eq!(
            serde_json::from_value::<ActionDef>(serde_json::to_value(&static_emit).unwrap()).unwrap(),
            static_emit
        );
        assert_eq!(
            serde_json::from_value::<ActionDef>(serde_json::to_value(&dynamic_emit).unwrap()).unwrap(),
            dynamic_emit
        );
        assert_eq!(ActionDef::emit_slot_name(3), "__starlark_emit_3");

        let final_out = FinalOutput::DynamicSlot(2);
        assert_eq!(
            serde_json::from_value::<FinalOutput>(serde_json::to_value(&final_out).unwrap()).unwrap(),
            final_out
        );
        assert_eq!(FinalOutput::slot_name(2), "__starlark_output_2");
    }
}

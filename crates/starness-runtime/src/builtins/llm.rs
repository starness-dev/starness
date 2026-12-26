//! Built-in `@starness/llm` runtime driver powered by `genai`.
//!
//! Executes single-shot or multi-turn stateless chat requests, native tool calling,
//! constrained-decoding structured `Record` / JSON Schema extraction, binary attachments,
//! prompt caching, and lossless reasoning/thought-signature round-tripping across all `genai`
//! providers, with streaming [`TraceHub`](crate::TraceHub) token events and `@starness/secrets`
//! resolution and redaction.

use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{Context, bail};
use futures::StreamExt;
use genai::adapter::AdapterKind;
use genai::chat::{
    Binary, BinarySource, CacheControl, ChatMessage, ChatOptions, ChatRequest, ChatResponseFormat,
    ChatRole, ChatStreamEvent, ContentPart, CustomPart, JsonSpec, MessageContent, MessageOptions,
    ReasoningEffort, StopReason, Tool, ToolCall, ToolChoice, ToolResponse, Usage,
};
use genai::resolver::{AuthData, Endpoint};
use genai::{Client, ModelIden};
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Value, json};

use crate::builtins::render_state_context_block;
use crate::builtins::secrets::{
    SecretScrubber, resolve_optional_secret_value, resolve_secrets_in_value,
};
use crate::pricing::{
    DriverFamily, LlmModelCheck, PricingService, parse_billing_mode_value,
    parse_model_pricing_value,
};
use crate::exec_ctx::ExecCtx;
use crate::trace::ProgressKind;
use crate::usage::UsageSample;
use starness_ir::model::ProviderId;
use starness_ir::{
    BillingMode, CanonicalMessage, ContentPart as IrContentPart, MessageRole, ModelPricing,
    TokenUsage,
};

pub const AI_GATEWAY_URL_ENV: &str = "STARNESS_AI_GATEWAY_URL";
pub const AI_GATEWAY_TOKEN_ENV: &str = "STARNESS_AI_GATEWAY_TOKEN";

/// Static routing metadata for providers whose wire protocol or canonical model-ID prefix needs
/// explicit handling beyond `genai`'s built-in adapter defaults.
#[derive(Debug)]
struct ProviderEndpointSpec {
    provider: ProviderId,
    gateway_slug: &'static str,
    /// Optional `genai` adapter override when `genai` lacks a built-in adapter or injects
    /// incompatible defaults for this provider.
    adapter_override: Option<AdapterKind>,
    /// Direct upstream base URL used when neither an explicit `endpoint` nor AI gateway is set.
    direct_endpoint: Option<&'static str>,
    /// Environment variable holding the provider's direct API key when `adapter_override` applies.
    api_key_env: Option<&'static str>,
    /// Canonical model-ID prefix prepended to short model names that omit `/`.
    default_model_prefix: Option<&'static str>,
    /// Model-ID prefix that identifies this provider even without `provider/` or `provider::`.
    inferred_model_prefix: Option<&'static str>,
}

const PROVIDER_ENDPOINT_SPECS: &[ProviderEndpointSpec] = &[
    ProviderEndpointSpec {
        provider: ProviderId::FireworksAi,
        gateway_slug: "fireworks-ai",
        // `genai 0.7.5` lacks an OpenAI-compatible Fireworks adapter without incompatible defaults,
        // so route Fireworks through `AdapterKind::OpenAI` against its inference endpoint.
        adapter_override: Some(AdapterKind::OpenAI),
        direct_endpoint: Some("https://api.fireworks.ai/inference/v1/"),
        api_key_env: Some("FIREWORKS_API_KEY"),
        default_model_prefix: Some("accounts/fireworks/models/"),
        inferred_model_prefix: Some("accounts/fireworks/"),
    },
    ProviderEndpointSpec {
        provider: ProviderId::Mistral,
        gateway_slug: "mistral",
        adapter_override: Some(AdapterKind::Mistral),
        direct_endpoint: None,
        api_key_env: None,
        default_model_prefix: None,
        inferred_model_prefix: None,
    },
    ProviderEndpointSpec {
        provider: ProviderId::Crusoe,
        gateway_slug: "crusoe",
        // `genai 0.7.5` has no built-in Crusoe adapter and would otherwise fall back to
        // unauthenticated Ollama `/api/chat`. Map Crusoe explicitly onto `AdapterKind::OpenAI`
        // so streaming calls hit `/chat/completions` with `stream_options.include_usage: true`.
        adapter_override: Some(AdapterKind::OpenAI),
        direct_endpoint: Some("https://api.inference.crusoecloud.com/v1/"),
        api_key_env: Some("CRUSOE_API_KEY"),
        default_model_prefix: None,
        inferred_model_prefix: None,
    },
    ProviderEndpointSpec {
        provider: ProviderId::CloudflareWorkersAi,
        gateway_slug: "cloudflare-workers-ai",
        // `genai 0.7.5` has no built-in Cloudflare Workers AI adapter and would otherwise fall
        // back to unauthenticated Ollama `/api/chat` (dropping `Authorization: Bearer`). Map it
        // onto `AdapterKind::OpenAI` so both `cloudflare-workers-ai::@cf/...` and bare `@cf/...`
        // models send Bearer-authenticated OpenAI-compatible requests.
        adapter_override: Some(AdapterKind::OpenAI),
        direct_endpoint: None,
        api_key_env: Some("CLOUDFLARE_API_TOKEN"),
        default_model_prefix: None,
        inferred_model_prefix: Some("@cf/"),
    },
];

fn provider_endpoint_spec(provider: &ProviderId) -> Option<&'static ProviderEndpointSpec> {
    PROVIDER_ENDPOINT_SPECS
        .iter()
        .find(|spec| &spec.provider == provider)
}

fn provider_endpoint_spec_for_model(raw: &str) -> Option<&'static ProviderEndpointSpec> {
    let lower = raw.to_ascii_lowercase();
    PROVIDER_ENDPOINT_SPECS.iter().find(|spec| {
        spec.inferred_model_prefix
            .is_some_and(|prefix| lower.starts_with(prefix))
    })
}

fn format_model_for_spec(spec: &ProviderEndpointSpec, raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(prefix) = spec.default_model_prefix
        && !trimmed.contains('/')
    {
        return format!("{prefix}{trimmed}");
    }
    trimmed.to_owned()
}

fn adapter_kind_to_wire(kind: AdapterKind) -> String {
    match kind {
        AdapterKind::Custom(n) => format!("genai_{n}"),
        other => other.as_lower_str().to_owned(),
    }
}

fn adapter_kind_from_wire(raw: &str) -> Option<AdapterKind> {
    AdapterKind::from_lower_str(&raw.trim().to_ascii_lowercase())
}

/// Converts a `genai` [`ChatMessage`] into Starness's canonical [`CanonicalMessage`].
///
/// Preserves [`ContentPart::Custom`] blocks losslessly along with their `model_iden`
/// (`AdapterKind::as_lower_str` or `genai_<n>` plus `model_name`) so downstream adapters can gate
/// provider-specific blocks such as Anthropic `redacted_thinking` and OpenRouter `reasoning_details`.
/// Because `genai::chat::ToolResponse` carries no error flag, decoded tool results default to
/// `is_error: false`.
pub fn genai_to_canonical(msg: &ChatMessage) -> CanonicalMessage {
    let role = match msg.role {
        ChatRole::System => MessageRole::System,
        ChatRole::User => MessageRole::User,
        ChatRole::Assistant => MessageRole::Assistant,
        ChatRole::Tool => MessageRole::Tool,
    };
    let mut parts = Vec::with_capacity(msg.content.len());
    for part in msg.content.iter() {
        match part {
            ContentPart::Text(text) => parts.push(IrContentPart::Text { text: text.clone() }),
            ContentPart::ReasoningContent(text) => parts.push(IrContentPart::Thought {
                text: text.clone(),
                signature: None,
            }),
            ContentPart::ThoughtSignature(sig) => parts.push(IrContentPart::Thought {
                text: String::new(),
                signature: Some(sig.clone()),
            }),
            ContentPart::ToolCall(tc) => parts.push(IrContentPart::ToolCall {
                call_id: tc.call_id.clone(),
                name: tc.fn_name.clone(),
                arguments: tc.fn_arguments.clone(),
                thought_signatures: tc.thought_signatures.clone(),
            }),
            ContentPart::ToolResponse(tr) => parts.push(IrContentPart::ToolResult {
                call_id: tr.call_id.clone(),
                name: tr.fn_name.clone(),
                content: Value::String(tr.content.clone()),
                is_error: false,
            }),
            ContentPart::Binary(bin) => {
                let data_url_or_ref = match &bin.source {
                    BinarySource::Url(url) => url.clone(),
                    BinarySource::Base64(b64) => format!("data:{};base64,{b64}", bin.content_type),
                };
                parts.push(IrContentPart::Binary {
                    content_type: bin.content_type.clone(),
                    name: bin.name.clone(),
                    data_url_or_ref,
                });
            }
            ContentPart::Custom(custom) => {
                let (provider, model_name) = match &custom.model_iden {
                    Some(iden) => (
                        Some(adapter_kind_to_wire(iden.adapter_kind)),
                        Some(iden.model_name.to_string()),
                    ),
                    None => (None, None),
                };
                parts.push(IrContentPart::Custom {
                    provider,
                    model_name,
                    data: custom.data.clone(),
                });
            }
        }
    }
    CanonicalMessage { role, parts }
}

fn format_tool_result_for_genai(content: &Value, is_error: bool) -> String {
    if is_error {
        let already_marked = content
            .as_object()
            .is_some_and(|obj| obj.contains_key("error") || obj.contains_key("is_error"));
        if !already_marked {
            return serde_json::to_string(&json!({
                "is_error": true,
                "error": content,
            }))
            .unwrap_or_else(|_| content.to_string());
        }
    }
    match content {
        Value::String(s) => s.clone(),
        other => serde_json::to_string(other).unwrap_or_else(|_| other.to_string()),
    }
}

/// Converts a canonical [`CanonicalMessage`] back into a `genai` [`ChatMessage`].
///
/// Restores `CustomPart.model_iden` when both `provider` (recognized by `AdapterKind::from_lower_str`)
/// and `model_name` are present, and omits `Custom` parts whose `provider` cannot be reconstructed
/// so `genai` does not treat `model_iden: None` as a wildcard across providers. When
/// `ToolResult.is_error` is `true`, wraps payloads that lack an `error`/`is_error` key.
pub fn canonical_to_genai(msg: &CanonicalMessage) -> ChatMessage {
    let role = match msg.role {
        MessageRole::System => ChatRole::System,
        MessageRole::User => ChatRole::User,
        MessageRole::Assistant => ChatRole::Assistant,
        MessageRole::Tool => ChatRole::Tool,
    };
    let mut parts = Vec::with_capacity(msg.parts.len());
    for part in &msg.parts {
        match part {
            IrContentPart::Text { text } => parts.push(ContentPart::Text(text.clone())),
            IrContentPart::Thought { text, signature } => {
                if let Some(sig) = signature {
                    parts.push(ContentPart::ThoughtSignature(sig.clone()));
                }
                if !text.is_empty() {
                    parts.push(ContentPart::ReasoningContent(text.clone()));
                }
            }
            IrContentPart::ToolCall {
                call_id,
                name,
                arguments,
                thought_signatures,
            } => parts.push(ContentPart::ToolCall(ToolCall {
                call_id: call_id.clone(),
                fn_name: name.clone(),
                fn_arguments: arguments.clone(),
                thought_signatures: thought_signatures.clone(),
            })),
            IrContentPart::ToolResult {
                call_id,
                name,
                content,
                is_error,
            } => {
                let content_str = format_tool_result_for_genai(content, *is_error);
                let mut tr = ToolResponse::new(call_id.clone(), content_str);
                if let Some(n) = name.as_deref().filter(|s| !s.is_empty()) {
                    tr = tr.with_fn_name(n);
                }
                parts.push(ContentPart::ToolResponse(tr));
            }
            IrContentPart::Binary {
                content_type,
                name,
                data_url_or_ref,
            } => {
                let binary = if let Some(b64) = data_url_or_ref
                    .strip_prefix("data:")
                    .and_then(|rest| rest.split_once(";base64,").map(|(_, data)| data))
                {
                    Binary::from_base64(content_type.clone(), b64.to_owned(), name.clone())
                } else {
                    Binary::from_url(content_type.clone(), data_url_or_ref.clone(), name.clone())
                };
                parts.push(ContentPart::Binary(binary));
            }
            IrContentPart::Custom {
                provider,
                model_name,
                data,
            } => {
                let model_iden = provider
                    .as_deref()
                    .and_then(adapter_kind_from_wire)
                    .zip(model_name.as_deref())
                    .map(|(kind, model)| ModelIden::new(kind, model));
                if provider.is_some() && model_iden.is_none() {
                    continue;
                }
                parts.push(ContentPart::Custom(CustomPart {
                    model_iden,
                    data: data.clone(),
                }));
            }
        }
    }
    ChatMessage::new(role, MessageContent::from_parts(parts))
}

pub(crate) const PRE_RESPONSE_RETRY_DELAYS_MS: &[u64] = &[250, 750];

pub(crate) fn is_hosted_sprite_mode() -> bool {
    let has_env = |name: &str| {
        std::env::var(name)
            .ok()
            .is_some_and(|v| !v.trim().is_empty())
    };
    has_env("STARNESS_KEEP_AWAKE_CMD") || has_env(AI_GATEWAY_URL_ENV)
}

pub(crate) fn format_error_chain(err: &(dyn std::error::Error + 'static)) -> String {
    let mut parts = vec![err.to_string()];
    let mut cur = err.source();
    while let Some(src) = cur {
        let s = src.to_string();
        if parts.last().map(String::as_str) != Some(s.as_str()) {
            parts.push(s);
        }
        cur = src.source();
    }
    parts.join(" | caused by: ")
}

/// Returns `true` strictly for transient transport errors that occur before any HTTP response
/// status is received (for example, stale keepalive sockets or brief post-wake DNS/connect
/// failures after a Fly Sprite resumes from suspend). Never retries HTTP 4xx/5xx responses,
/// response-body read errors, or post-send timeouts so LLM calls are never double-billed.
pub(crate) fn is_retryable_pre_response_reqwest_error(err: &reqwest::Error) -> bool {
    err.status().is_none() && (err.is_connect() || err.is_request())
}

fn is_retryable_pre_response_genai_error(err: &genai::Error) -> bool {
    match err {
        genai::Error::WebAdapterCall {
            webc_error: genai::webc::Error::Reqwest(req_err),
            ..
        }
        | genai::Error::WebModelCall {
            webc_error: genai::webc::Error::Reqwest(req_err),
            ..
        } => is_retryable_pre_response_reqwest_error(req_err),
        genai::Error::WebStream { error, .. } => error
            .downcast_ref::<reqwest::Error>()
            .is_some_and(is_retryable_pre_response_reqwest_error),
        _ => false,
    }
}

fn shared_genai_client() -> anyhow::Result<&'static Client> {
    static CLIENT: OnceLock<Result<Client, String>> = OnceLock::new();
    match CLIENT.get_or_init(|| {
        let mut reqwest_builder = reqwest::Client::builder();
        if is_hosted_sprite_mode() {
            // Avoid keeping idle TCP/HTTP2 sockets across microVM suspend/resume cycles.
            reqwest_builder = reqwest_builder.pool_max_idle_per_host(0);
        }
        let reqwest_client = reqwest_builder.build().map_err(|e| e.to_string())?;
        Client::builder()
            .with_reqwest(reqwest_client)
            .build()
            .map_err(|e| e.to_string())
    }) {
        Ok(client) => Ok(client),
        Err(msg) => bail!("failed initializing genai HTTP client: {msg}"),
    }
}

#[derive(Debug)]
struct ParsedModelSpec {
    model: String,
    api_key: Option<SecretString>,
    endpoint: Option<String>,
    temperature: Option<f64>,
    max_tokens: Option<u32>,
    top_p: Option<f64>,
    reasoning_effort: Option<ReasoningEffort>,
    billing: BillingMode,
    pricing: Option<ModelPricing>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct GatewayEnvConfig {
    pub(crate) base_url: Option<String>,
    pub(crate) token: Option<SecretString>,
}

impl GatewayEnvConfig {
    pub(crate) fn from_process_env() -> Self {
        let base_url = std::env::var(AI_GATEWAY_URL_ENV)
            .ok()
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty());
        let token = std::env::var(AI_GATEWAY_TOKEN_ENV)
            .ok()
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
            .map(SecretString::from);
        Self { base_url, token }
    }

    pub(crate) fn endpoint_url(
        &self,
        explicit_endpoint: Option<&str>,
        route: &str,
        slug: &str,
    ) -> Option<String> {
        if explicit_endpoint.is_some() {
            return None;
        }
        let gw_base = self.base_url.as_deref()?.trim_end_matches('/');
        Some(format!("{gw_base}/{route}/{slug}/"))
    }

    pub(crate) fn fallback_token(&self, scrubber: &mut SecretScrubber) -> Option<SecretString> {
        let token = self.token.as_ref()?;
        scrubber.register(AI_GATEWAY_TOKEN_ENV, token);
        Some(token.clone())
    }
}

#[derive(Debug)]
struct NormalizedLlmTarget {
    genai_arg: String,
    endpoint_override: Option<(&'static ProviderEndpointSpec, String)>,
    explicit_gateway_slug: Option<String>,
    logical_provider: Option<String>,
}

fn normalized_target_for_spec(
    spec: &'static ProviderEndpointSpec,
    raw_model: &str,
) -> NormalizedLlmTarget {
    let canonical_model = format_model_for_spec(spec, raw_model);
    let genai_arg = match spec.adapter_override {
        Some(kind) => format!("{}::{canonical_model}", kind.as_lower_str()),
        None => canonical_model.clone(),
    };
    NormalizedLlmTarget {
        genai_arg,
        endpoint_override: Some((spec, canonical_model)),
        explicit_gateway_slug: Some(spec.gateway_slug.to_owned()),
        logical_provider: Some(spec.gateway_slug.to_owned()),
    }
}

fn gateway_slug_for_provider(prov: &ProviderId) -> String {
    if let Some(spec) = provider_endpoint_spec(prov) {
        return spec.gateway_slug.to_owned();
    }
    match prov {
        ProviderId::Anthropic => "anthropic".to_owned(),
        ProviderId::OpenAi => "openai".to_owned(),
        ProviderId::Google => "gemini".to_owned(),
        ProviderId::DeepSeek => "deepseek".to_owned(),
        ProviderId::XAi => "xai".to_owned(),
        ProviderId::FireworksAi => "fireworks-ai".to_owned(),
        ProviderId::Mistral => "mistral".to_owned(),
        ProviderId::Crusoe => "crusoe".to_owned(),
        ProviderId::OpenRouter => "openrouter".to_owned(),
        ProviderId::CloudflareWorkersAi => "cloudflare-workers-ai".to_owned(),
        ProviderId::TypeSafe => "typesafe".to_owned(),
        ProviderId::Other(s) => s.clone(),
    }
}

fn gateway_slug_for_adapter(kind: AdapterKind) -> String {
    match kind {
        AdapterKind::OpenAI | AdapterKind::OpenAIResp => "openai".to_owned(),
        AdapterKind::Gemini | AdapterKind::GeminiIx => "gemini".to_owned(),
        AdapterKind::Anthropic => "anthropic".to_owned(),
        AdapterKind::Fireworks => "fireworks-ai".to_owned(),
        AdapterKind::OpenRouter => "openrouter".to_owned(),
        other => other.as_lower_str().to_owned(),
    }
}

fn canonical_genai_arg_for_primary(parsed: &ProviderId, rest: &str, raw: &str) -> String {
    match parsed {
        ProviderId::Anthropic => format!("anthropic::{rest}"),
        ProviderId::OpenAi => format!("openai::{rest}"),
        ProviderId::Google => {
            if rest.to_ascii_lowercase().starts_with("gemini") {
                rest.to_owned()
            } else {
                format!("gemini::{rest}")
            }
        }
        ProviderId::DeepSeek => format!("deepseek::{rest}"),
        ProviderId::XAi => format!("xai::{rest}"),
        ProviderId::OpenRouter => format!("open_router::{rest}"),
        _ => raw.to_owned(),
    }
}

fn normalize_llm_model_target(raw: &str) -> NormalizedLlmTarget {
    let trimmed = raw.trim();
    if let Some((ns, rest)) = trimmed.split_once("::") {
        let ns_trimmed = ns.trim();
        let rest_trimmed = rest.trim();
        if !ns_trimmed.is_empty() && !rest_trimmed.is_empty() {
            let parsed = ProviderId::parse(ns_trimmed);
            if let Some(spec) = provider_endpoint_spec(&parsed) {
                return normalized_target_for_spec(spec, rest_trimmed);
            }
            let (genai_arg, slug) = if parsed.is_primary() {
                (
                    canonical_genai_arg_for_primary(&parsed, rest_trimmed, trimmed),
                    gateway_slug_for_provider(&parsed),
                )
            } else {
                (trimmed.to_owned(), ns_trimmed.to_ascii_lowercase())
            };
            return NormalizedLlmTarget {
                genai_arg,
                endpoint_override: None,
                explicit_gateway_slug: Some(slug),
                logical_provider: None,
            };
        }
    }

    if let Some(spec) = provider_endpoint_spec_for_model(trimmed) {
        return normalized_target_for_spec(spec, trimmed);
    }

    if let Some((prefix, rest)) = trimmed.split_once('/') {
        let prefix_trimmed = prefix.trim();
        let rest_trimmed = rest.trim();
        if !prefix_trimmed.is_empty() && !rest_trimmed.is_empty() {
            let parsed = ProviderId::parse(prefix_trimmed);
            if let Some(spec) = provider_endpoint_spec(&parsed) {
                return normalized_target_for_spec(spec, rest_trimmed);
            }
            if parsed.is_primary() {
                let genai_arg =
                    canonical_genai_arg_for_primary(&parsed, rest_trimmed, trimmed);
                return NormalizedLlmTarget {
                    genai_arg,
                    endpoint_override: None,
                    explicit_gateway_slug: Some(gateway_slug_for_provider(&parsed)),
                    logical_provider: None,
                };
            }
        }
    }

    NormalizedLlmTarget {
        genai_arg: trimmed.to_owned(),
        endpoint_override: None,
        explicit_gateway_slug: None,
        logical_provider: None,
    }
}

fn sanitize_header_value(raw: &str) -> String {
    raw.chars().filter(|c| !c.is_control()).collect()
}

pub(crate) fn build_gateway_attribution_headers(exec: &ExecCtx) -> Vec<(&'static str, String)> {
    let mut headers = Vec::with_capacity(3);
    if let Some(machine) = exec.machine_id() {
        let clean = sanitize_header_value(machine);
        if !clean.is_empty() {
            headers.push(("X-Starness-Machine", clean));
        }
    }
    let run_id = exec
        .instance_id()
        .or_else(|| exec.invoke_meta().map(|m| m.invoke_id.as_str()));
    if let Some(id) = run_id {
        let clean = sanitize_header_value(id);
        if !clean.is_empty() {
            headers.push(("X-Starness-Run-Id", clean));
        }
    }
    if let Some(state) = exec.invoke_meta().map(|m| m.state.as_str()) {
        let clean = sanitize_header_value(state);
        if !clean.is_empty() {
            headers.push(("X-Starness-State", clean));
        }
    }
    headers
}

/// Executes an `invoke_llm(...)` specification from `@starness/llm`.
pub async fn execute_llm(exec: &ExecCtx, ctx: Value, input: Value) -> anyhow::Result<Value> {
    execute_llm_with_gateway(exec, ctx, input, GatewayEnvConfig::from_process_env()).await
}

async fn execute_llm_with_gateway(
    exec: &ExecCtx,
    ctx: Value,
    input: Value,
    gateway: GatewayEnvConfig,
) -> anyhow::Result<Value> {
    let mut scrubber = SecretScrubber::with_exec(exec);
    let res = execute_llm_inner(exec, &ctx, &input, &gateway, &mut scrubber).await;
    scrubber.scrub_outcome(res)
}

async fn execute_llm_inner(
    exec: &ExecCtx,
    machine_ctx: &Value,
    input: &Value,
    gateway: &GatewayEnvConfig,
    scrubber: &mut SecretScrubber,
) -> anyhow::Result<Value> {
    let obj = input
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("`@starness/llm` input must be an object"))?;

    exec.check_budget_before_invoke()?;

    let raw_model = obj
        .get("model")
        .ok_or_else(|| anyhow::anyhow!("`invoke_llm` missing `model`"))?;
    let model_spec = parse_model_spec(raw_model, scrubber)?;

    if model_spec.endpoint.is_none()
        && let LlmModelCheck::KnownNonChat { detected_type } =
            PricingService::global().check_llm_model(&model_spec.model)
    {
        let hint = if detected_type == "decision" {
            "use `@starness/decide` (`invoke_decision`) for decision models, or pass a custom `endpoint` to override"
        } else {
            "pass a chat/LLM model (run `starness models list`), or pass a custom `endpoint` to override"
        };
        bail!(
            "model `{}` is a `{detected_type}` model and cannot be used with `@starness/llm` ({hint})",
            model_spec.model
        );
    }

    let system_opt = match obj.get("system") {
        None | Some(Value::Null) => None,
        Some(sys_val) => {
            let resolved_sys = resolve_secrets_in_value(sys_val, scrubber)?;
            let s = resolved_sys.as_str().ok_or_else(|| {
                anyhow::anyhow!("`invoke_llm` `system` must evaluate to a string or None")
            })?;
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
    };
    let system_cache = parse_optional_cache(obj.get("system_cache"))?;

    let prompt_opt = match obj.get("prompt") {
        None | Some(Value::Null) => None,
        Some(prompt_val) => {
            let resolved_prompt = resolve_secrets_in_value(prompt_val, scrubber)?;
            let s = resolved_prompt.as_str().ok_or_else(|| {
                anyhow::anyhow!("`invoke_llm` `prompt` must evaluate to a string or None")
            })?;
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
    };

    let explicit_ctx = match obj.get("context") {
        None | Some(Value::Null) => None,
        Some(c) => Some(resolve_secrets_in_value(c, scrubber)?),
    };
    let ctx_block_opt = render_state_context_block(machine_ctx, explicit_ctx.as_ref());

    let mut chat_req = ChatRequest::default();
    if let Some(sys) = system_opt {
        if let Some(cache) = system_cache {
            chat_req = chat_req
                .append_message(ChatMessage::system(sys).with_options(MessageOptions::from(cache)));
        } else {
            chat_req = chat_req.with_system(sys);
        }
    }

    let mut has_history_messages = false;
    if let Some(msgs_val) = obj.get("messages").filter(|v| !v.is_null()) {
        let resolved_msgs = resolve_secrets_in_value(msgs_val, scrubber)?;
        let arr = resolved_msgs.as_array().ok_or_else(|| {
            anyhow::anyhow!("`invoke_llm` `messages` must evaluate to a list of message dicts")
        })?;
        if !arr.is_empty() {
            has_history_messages = true;
            if prompt_opt.is_none()
                && let Some(ctx_block) = ctx_block_opt.as_ref()
            {
                chat_req = chat_req.append_message(ChatMessage::user(ctx_block.clone()));
            }
            for (idx, item) in arr.iter().enumerate() {
                let resolved_item = resolve_blob_attachments_in_message(exec, item)
                    .await
                    .with_context(|| format!("invalid `messages[{idx}]` in `invoke_llm`"))?;
                let msg = parse_chat_message(&resolved_item)
                    .with_context(|| format!("invalid `messages[{idx}]` in `invoke_llm`"))?;
                chat_req = chat_req.append_message(msg);
            }
        }
    }

    if let Some(prompt_str) = prompt_opt {
        let user_content = match ctx_block_opt {
            Some(ctx_block) => format!("{ctx_block}\n\n{prompt_str}"),
            None => prompt_str,
        };
        chat_req = chat_req.append_message(ChatMessage::user(user_content));
    } else if !has_history_messages {
        bail!("`invoke_llm` requires a non-empty `prompt` or non-empty `messages` list");
    }

    if let Some(tools_val) = obj.get("tools").filter(|v| !v.is_null()) {
        let tools_arr = tools_val
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("`invoke_llm` `tools` must be a list"))?;
        if !tools_arr.is_empty() {
            let mut parsed_tools = Vec::with_capacity(tools_arr.len());
            for (idx, item) in tools_arr.iter().enumerate() {
                parsed_tools.push(
                    parse_tool_def(item)
                        .with_context(|| format!("invalid `tools[{idx}]` in `invoke_llm`"))?,
                );
            }
            chat_req = chat_req.with_tools(parsed_tools);
        }
    }

    let tool_choice_opt = parse_optional_tool_choice(obj.get("tool_choice"))?;
    let schema_spec = parse_schema_spec(obj.get("schema"))?;
    let stream = obj.get("stream").and_then(Value::as_bool).unwrap_or(true);
    let timeout_ms = obj
        .get("timeout_ms")
        .and_then(Value::as_u64)
        .unwrap_or(60_000);
    if timeout_ms == 0 {
        bail!("`invoke_llm` `timeout_ms` must be > 0");
    }

    let normalized_target = normalize_llm_model_target(&model_spec.model);
    let client = shared_genai_client()?;
    let mut target = client
        .resolve_service_target(normalized_target.genai_arg.as_str())
        .await
        .with_context(|| format!("failed resolving LLM model `{}`", model_spec.model))?;

    if let Some((spec, canonical_model)) = &normalized_target.endpoint_override {
        if let Some(kind) = spec.adapter_override {
            target.model = ModelIden::new(kind, canonical_model.as_str());
        }
        if let Some(direct_ep) = spec.direct_endpoint {
            target.endpoint = Endpoint::from_static(direct_ep);
        }
        if let Some(env_var) = spec.api_key_env {
            target.auth = AuthData::from_env(env_var);
        }
    }

    let provider_slug = normalized_target
        .explicit_gateway_slug
        .clone()
        .unwrap_or_else(|| gateway_slug_for_adapter(target.model.adapter_kind));
    let gateway_endpoint =
        gateway.endpoint_url(model_spec.endpoint.as_deref(), "llm", &provider_slug);
    let using_gateway = gateway_endpoint.is_some();

    if let Some(ep) = &model_spec.endpoint {
        target.endpoint = Endpoint::from_owned(normalize_base_endpoint(ep));
    } else if let Some(gw_endpoint) = gateway_endpoint {
        target.endpoint = Endpoint::from_owned(gw_endpoint);
    }

    if let Some(api_key) = &model_spec.api_key {
        target.auth = AuthData::from_single(api_key.expose_secret());
    } else if using_gateway {
        if let Some(gw_token) = gateway.fallback_token(scrubber) {
            target.auth = AuthData::from_single(gw_token.expose_secret());
        } else if let AuthData::FromEnv(env_name) = &target.auth {
            if let Some(val) = std::env::var(env_name).ok().filter(|v| !v.is_empty()) {
                let secret = SecretString::from(val.clone());
                scrubber.register(env_name, &secret);
                target.auth = AuthData::from_single(val);
            } else {
                target.auth = AuthData::from_single("");
            }
        }
    } else if let AuthData::FromEnv(env_name) = &target.auth {
        let env_val = std::env::var(env_name).ok().filter(|v| !v.is_empty());
        let active_machine = exec.machine_id();
        if let Some(val) = env_val {
            let secret = SecretString::from(val.clone());
            scrubber.register(env_name, &secret);
            target.auth = AuthData::from_single(val);
        } else if model_spec.endpoint.is_some() {
            target.auth = AuthData::from_single("");
        } else if let Ok(Some(sec)) = crate::builtins::secrets::keychain_get_scoped(
            crate::builtins::secrets::DEFAULT_KEYCHAIN_SERVICE,
            env_name,
            active_machine,
        ) {
            scrubber.register(env_name, &sec);
            target.auth = AuthData::from_single(sec.expose_secret());
        }
    }

    let provider_str = normalized_target
        .logical_provider
        .unwrap_or_else(|| target.model.adapter_kind.as_lower_str().to_owned());
    let requested_model_name = target.model.model_name.to_string();

    let mut options = ChatOptions::default()
        .with_capture_usage(true)
        .with_capture_content(true)
        .with_capture_reasoning_content(true)
        .with_capture_tool_calls(true);
    if using_gateway {
        let attribution = build_gateway_attribution_headers(exec);
        if !attribution.is_empty() {
            options = options.with_extra_headers(attribution);
        }
    }
    if let Some(temp) = model_spec.temperature {
        options = options.with_temperature(temp);
    }
    if let Some(max_tok) = model_spec.max_tokens {
        options = options.with_max_tokens(max_tok);
    }
    if let Some(top_p) = model_spec.top_p {
        options = options.with_top_p(top_p);
    }
    if let Some(effort) = model_spec.reasoning_effort {
        options = options.with_reasoning_effort(effort);
    }
    if let Some(tc) = tool_choice_opt {
        options = options.with_tool_choice(tc);
    }
    if let Some((spec_name, spec_schema)) = &schema_spec {
        options = options.with_response_format(ChatResponseFormat::JsonSpec(JsonSpec::new(
            spec_name.clone(),
            spec_schema.clone(),
        )));
    }

    let deadline = Duration::from_millis(timeout_ms);
    let outcome = tokio::time::timeout(deadline, async {
        if stream {
            run_streaming_chat(exec, client, target, chat_req, &options).await
        } else {
            run_oneshot_chat(exec, client, target, chat_req, &options).await
        }
    })
    .await
    .map_err(|_| {
        anyhow::anyhow!(
            "LLM call to `{provider_str}` (`{requested_model_name}`) timed out after {timeout_ms}ms"
        )
    })?
    .with_context(|| {
        format!("LLM call to `{provider_str}` (`{requested_model_name}`) failed")
    })?;

    let is_tool_turn = !outcome.tool_calls.is_empty()
        || matches!(outcome.stop_reason, Some(StopReason::ToolCall(_)));
    let structured_val = match (&schema_spec, is_tool_turn) {
        (Some((spec_name, _)), false) => {
            let parsed = parse_structured_json(&outcome.text).with_context(|| {
                format!(
                    "LLM `{requested_model_name}` did not return valid JSON for schema `{spec_name}`"
                )
            })?;
            exec.report_progress(ProgressKind::Artifact, format!("{spec_name}: {parsed}"));
            parsed
        }
        _ => Value::Null,
    };

    let tool_calls_json: Vec<Value> = outcome
        .tool_calls
        .iter()
        .map(|tc| {
            json!({
                "id": tc.call_id,
                "name": tc.fn_name,
                "args": tc.fn_arguments,
            })
        })
        .collect();

    let canonical_message = genai_to_canonical(&outcome.assistant_message);
    let message_envelope = serde_json::to_value(&canonical_message)
        .context("failed serializing canonical assistant message for round-tripping")?;

    let prompt_tokens = u64::try_from(outcome.usage.prompt_tokens.unwrap_or(0).max(0)).unwrap_or(0);
    let completion_tokens =
        u64::try_from(outcome.usage.completion_tokens.unwrap_or(0).max(0)).unwrap_or(0);
    let cached_tokens = outcome
        .usage
        .prompt_tokens_details
        .as_ref()
        .and_then(|d| d.cached_tokens)
        .and_then(|n| u64::try_from(n.max(0)).ok());
    let cache_write_tokens = outcome
        .usage
        .prompt_tokens_details
        .as_ref()
        .and_then(|d| d.cache_creation_tokens)
        .and_then(|n| u64::try_from(n.max(0)).ok());
    let reasoning_tokens = outcome
        .usage
        .completion_tokens_details
        .as_ref()
        .and_then(|d| d.reasoning_tokens)
        .and_then(|n| u64::try_from(n.max(0)).ok());
    let raw_total = u64::try_from(outcome.usage.total_tokens.unwrap_or(0).max(0)).unwrap_or(0);
    let token_usage = TokenUsage {
        input_tokens: prompt_tokens,
        output_tokens: completion_tokens,
        cache_read_tokens: cached_tokens,
        cache_write_tokens,
        reasoning_tokens,
        total_tokens: raw_total,
    }
    .normalized();

    let effective_model = outcome
        .reported_model
        .unwrap_or_else(|| requested_model_name.clone());
    let resolved = PricingService::global().resolve_cost(
        DriverFamily::Llm,
        &provider_str,
        &effective_model,
        model_spec.endpoint.as_deref(),
        model_spec.api_key.is_some(),
        model_spec.billing,
        model_spec.pricing,
        None,
        &token_usage,
    );
    exec.report_usage(UsageSample {
        provider: provider_str.clone(),
        model: effective_model.clone(),
        billing: resolved.effective_billing,
        tokens: token_usage,
        metered_cost_usd: resolved.metered_cost_usd,
        equivalent_cost_usd: resolved.equivalent_cost_usd,
        cost_source: resolved.source,
    })?;

    Ok(json!({
        "model": effective_model,
        "provider": provider_str,
        "text": outcome.text,
        "structured": structured_val,
        "reasoning": outcome.reasoning,
        "stop_reason": outcome.stop_reason.map(|r| r.raw().to_owned()),
        "tool_calls": tool_calls_json,
        "message": message_envelope,
        "usage": {
            "prompt_tokens": token_usage.input_tokens,
            "completion_tokens": token_usage.output_tokens,
            "total_tokens": token_usage.total_tokens,
            "input_tokens": token_usage.input_tokens,
            "output_tokens": token_usage.output_tokens,
            "cached_tokens": token_usage.cache_read_tokens,
            "cache_write_tokens": token_usage.cache_write_tokens,
            "reasoning_tokens": token_usage.reasoning_tokens,
            "cost_usd": resolved.metered_cost_usd,
            "equivalent_cost_usd": resolved.equivalent_cost_usd,
            "cost_source": resolved.source,
            "billing": resolved.effective_billing,
        },
    }))
}

struct ChatOutcome {
    reported_model: Option<String>,
    text: String,
    reasoning: Option<String>,
    stop_reason: Option<StopReason>,
    tool_calls: Vec<ToolCall>,
    assistant_message: ChatMessage,
    usage: Usage,
}

async fn run_oneshot_chat(
    exec: &ExecCtx,
    client: &Client,
    target: genai::ServiceTarget,
    chat_req: ChatRequest,
    options: &ChatOptions,
) -> anyhow::Result<ChatOutcome> {
    let mut attempt = 0usize;
    let res = loop {
        match client
            .exec_chat(target.clone(), chat_req.clone(), Some(options))
            .await
        {
            Ok(res) => break res,
            Err(err)
                if is_retryable_pre_response_genai_error(&err)
                    && attempt < PRE_RESPONSE_RETRY_DELAYS_MS.len() =>
            {
                let delay_ms = PRE_RESPONSE_RETRY_DELAYS_MS[attempt];
                attempt += 1;
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            }
            Err(err) => {
                let chain = format_error_chain(&err);
                return Err(anyhow::anyhow!("{chain}"));
            }
        }
    };
    let reported_model = Some(res.provider_model_iden.model_name.to_string());
    let reasoning = res.reasoning_content.clone().filter(|s| !s.is_empty());
    let stop_reason = res.stop_reason.clone();
    let usage = res.usage.clone();
    let text = res.texts().join("");
    let tool_calls: Vec<ToolCall> = res.tool_calls().into_iter().cloned().collect();

    if let Some(thought) = &reasoning {
        exec.report_progress(ProgressKind::AgentThought, thought.clone());
    }
    if !text.is_empty() {
        exec.report_progress(ProgressKind::AgentText, text.clone());
    }
    for tc in &tool_calls {
        exec.report_progress(
            ProgressKind::ToolCall,
            format!("{}({})", tc.fn_name, tc.fn_arguments),
        );
    }

    let contains_reasoning = res.content.contains_reasoning_content();
    let mut assistant_message = ChatMessage::assistant(res.content);
    if !contains_reasoning {
        assistant_message = assistant_message.with_reasoning_content(reasoning.clone());
    }

    Ok(ChatOutcome {
        reported_model,
        text,
        reasoning,
        stop_reason,
        tool_calls,
        assistant_message,
        usage,
    })
}

async fn run_streaming_chat(
    exec: &ExecCtx,
    client: &Client,
    target: genai::ServiceTarget,
    chat_req: ChatRequest,
    options: &ChatOptions,
) -> anyhow::Result<ChatOutcome> {
    let mut attempt = 0usize;
    let mut stream_res = loop {
        match client
            .exec_chat_stream(target.clone(), chat_req.clone(), Some(options))
            .await
        {
            Ok(res) => break res,
            Err(err)
                if is_retryable_pre_response_genai_error(&err)
                    && attempt < PRE_RESPONSE_RETRY_DELAYS_MS.len() =>
            {
                let delay_ms = PRE_RESPONSE_RETRY_DELAYS_MS[attempt];
                attempt += 1;
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            }
            Err(err) => {
                let chain = format_error_chain(&err);
                return Err(anyhow::anyhow!("{chain}"));
            }
        }
    };
    let reported_model = Some(stream_res.model_iden.model_name.to_string());

    let mut streamed_text = String::new();
    let mut streamed_reasoning = String::new();
    let mut streamed_thought_sigs: Vec<String> = Vec::new();
    let mut streamed_tool_calls: Vec<ToolCall> = Vec::new();
    let mut end_usage: Option<Usage> = None;
    let mut end_stop_reason: Option<StopReason> = None;
    let mut end_content: Option<MessageContent> = None;
    let mut end_reasoning: Option<String> = None;

    while let Some(event_res) = stream_res.stream.next().await {
        let event = event_res?;
        match event {
            ChatStreamEvent::Start | ChatStreamEvent::Heartbeat => {}
            ChatStreamEvent::Chunk(chunk) => {
                if !chunk.content.is_empty() {
                    streamed_text.push_str(&chunk.content);
                    exec.report_progress(ProgressKind::AgentText, chunk.content);
                }
            }
            ChatStreamEvent::ReasoningChunk(chunk) => {
                if !chunk.content.is_empty() {
                    streamed_reasoning.push_str(&chunk.content);
                    exec.report_progress(ProgressKind::AgentThought, chunk.content);
                }
            }
            ChatStreamEvent::ThoughtSignatureChunk(chunk) => {
                if !chunk.content.is_empty() {
                    streamed_thought_sigs.push(chunk.content);
                }
            }
            ChatStreamEvent::ToolCallChunk(tc_chunk) => {
                let tc = tc_chunk.tool_call;
                exec.report_progress(
                    ProgressKind::ToolCall,
                    format!("{}({})", tc.fn_name, tc.fn_arguments),
                );
                streamed_tool_calls.push(tc);
            }
            ChatStreamEvent::End(end) => {
                end_usage = end.captured_usage.clone();
                end_stop_reason = end.captured_stop_reason.clone();
                end_content = end.captured_content;
                if let Some(r) = end.captured_reasoning_content.filter(|s| !s.is_empty()) {
                    end_reasoning = Some(r);
                }
            }
        }
    }

    let final_reasoning =
        end_reasoning.or((!streamed_reasoning.is_empty()).then_some(streamed_reasoning));

    let (final_text, final_tool_calls, assistant_message) = if let Some(content) = end_content {
        let joined = content.texts().join("");
        let text = if joined.is_empty() {
            streamed_text
        } else {
            joined
        };
        let calls: Vec<ToolCall> = content.tool_calls().into_iter().cloned().collect();
        let final_calls = if calls.is_empty() {
            streamed_tool_calls
        } else {
            calls
        };
        let contains_reasoning = content.contains_reasoning_content();
        let mut msg = ChatMessage::assistant(content);
        if !contains_reasoning {
            msg = msg.with_reasoning_content(final_reasoning.clone());
        }
        (text, final_calls, msg)
    } else {
        let mut parts: Vec<ContentPart> = Vec::new();
        for sig in streamed_thought_sigs {
            parts.push(ContentPart::ThoughtSignature(sig));
        }
        if let Some(r) = &final_reasoning {
            parts.push(ContentPart::ReasoningContent(r.clone()));
        }
        if !streamed_text.is_empty() {
            parts.push(ContentPart::from_text(streamed_text.clone()));
        }
        for tc in &streamed_tool_calls {
            parts.push(ContentPart::ToolCall(tc.clone()));
        }
        let msg = ChatMessage::assistant(MessageContent::from_parts(parts));
        (streamed_text, streamed_tool_calls, msg)
    };

    Ok(ChatOutcome {
        reported_model,
        text: final_text,
        reasoning: final_reasoning,
        stop_reason: end_stop_reason,
        tool_calls: final_tool_calls,
        assistant_message,
        usage: end_usage.unwrap_or_default(),
    })
}

fn parse_optional_cache(raw: Option<&Value>) -> anyhow::Result<Option<CacheControl>> {
    let Some(val) = raw else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let s = val
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("`cache` policy must be a string, got `{val}`"))?
        .trim()
        .to_ascii_lowercase();
    let parsed = match s.as_str() {
        "ephemeral" => CacheControl::Ephemeral,
        "memory" => CacheControl::Memory,
        "5m" => CacheControl::Ephemeral5m,
        "1h" => CacheControl::Ephemeral1h,
        "24h" => CacheControl::Ephemeral24h,
        other => bail!(
            "unsupported `cache` policy `{other}` (expected `ephemeral`, `memory`, `5m`, `1h`, or `24h`)"
        ),
    };
    Ok(Some(parsed))
}

fn parse_optional_tool_choice(raw: Option<&Value>) -> anyhow::Result<Option<ToolChoice>> {
    let Some(val) = raw else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let s = val
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("`tool_choice` must be a string, got `{val}`"))?
        .trim();
    if s.is_empty() {
        bail!("`tool_choice` must not be empty");
    }
    let tc = match s.to_ascii_lowercase().as_str() {
        "auto" => ToolChoice::Auto,
        "none" => ToolChoice::None,
        "required" => ToolChoice::Required,
        _ => ToolChoice::tool(s),
    };
    Ok(Some(tc))
}

fn parse_tool_def(raw: &Value) -> anyhow::Result<Tool> {
    let obj = raw
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("tool definition must be a dict created by `tool_def(...)`"))?;
    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("tool definition missing non-empty `name`"))?;
    let mut tool = Tool::new(name);
    if let Some(desc) = obj
        .get("description")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        tool = tool.with_description(desc);
    }
    if let Some(schema_val) = obj.get("schema").filter(|v| !v.is_null()) {
        let json_schema = schema_val
            .get("schema")
            .cloned()
            .unwrap_or_else(|| schema_val.clone());
        tool = tool.with_schema(json_schema);
    }
    if let Some(strict) = obj.get("strict").and_then(Value::as_bool) {
        tool = tool.with_strict(strict);
    }
    if let Some(cache) = parse_optional_cache(obj.get("cache"))? {
        tool = tool.with_cache_control(cache);
    }
    Ok(tool)
}

fn parse_chat_message(raw: &Value) -> anyhow::Result<ChatMessage> {
    let obj = raw
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("chat message must be a dict"))?;

    let cache_opt = parse_optional_cache(obj.get("cache"))?;

    let canonical_val = if obj.get("parts").is_some_and(Value::is_array) {
        Some(raw)
    } else {
        obj.get("raw")
            .filter(|v| v.get("parts").is_some_and(Value::is_array))
    };
    if let Some(native_val) = canonical_val {
        let canonical: CanonicalMessage = serde_json::from_value(native_val.clone())
            .context("failed deserializing canonical conversation message")?;
        let mut msg = canonical_to_genai(&canonical);
        if let Some(cache) = cache_opt {
            msg = msg.with_options(MessageOptions::from(cache));
        }
        return Ok(msg);
    }

    let role = obj
        .get("role")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("chat message missing `role`"))?
        .trim()
        .to_ascii_lowercase();

    let mut msg = match role.as_str() {
        "system" => {
            let text = obj
                .get("text")
                .or_else(|| obj.get("content"))
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow::anyhow!("system message missing `text`"))?;
            ChatMessage::system(text)
        }
        "assistant" => {
            let text = obj
                .get("text")
                .or_else(|| obj.get("content"))
                .and_then(Value::as_str)
                .unwrap_or("");
            ChatMessage::assistant(text)
        }
        "user" => {
            let mut parts: Vec<ContentPart> = Vec::new();
            if let Some(text) = obj
                .get("text")
                .or_else(|| obj.get("content"))
                .and_then(Value::as_str)
                && !text.is_empty()
            {
                parts.push(ContentPart::from_text(text));
            }
            if let Some(attachments_val) = obj.get("attachments").filter(|v| !v.is_null()) {
                let arr = attachments_val
                    .as_array()
                    .ok_or_else(|| anyhow::anyhow!("user message `attachments` must be a list"))?;
                for (i, att) in arr.iter().enumerate() {
                    parts.push(
                        parse_attachment(att)
                            .with_context(|| format!("invalid attachment[{i}]"))?,
                    );
                }
            }
            if parts.is_empty() {
                bail!("user message must contain non-empty `text` or at least one attachment");
            }
            ChatMessage::user(MessageContent::from_parts(parts))
        }
        "tool" => {
            if let Some(results_val) = obj.get("results").filter(|v| !v.is_null()) {
                let arr = results_val.as_array().ok_or_else(|| {
                    anyhow::anyhow!("tool message `results` must be a list of tool_result dicts")
                })?;
                if arr.is_empty() {
                    bail!("tool_results_msg `results` must not be empty");
                }
                let mut parts = Vec::with_capacity(arr.len());
                for (i, item) in arr.iter().enumerate() {
                    let tr = parse_single_tool_response(item)
                        .with_context(|| format!("invalid tool_result[{i}]"))?;
                    parts.push(ContentPart::ToolResponse(tr));
                }
                ChatMessage::tool(MessageContent::from_parts(parts))
            } else {
                let tr = parse_single_tool_response(raw)?;
                ChatMessage::tool(tr)
            }
        }
        other => bail!("unsupported chat message `role` `{other}`"),
    };

    if let Some(cache) = cache_opt {
        msg = msg.with_options(MessageOptions::from(cache));
    }
    Ok(msg)
}

fn parse_single_tool_response(raw: &Value) -> anyhow::Result<ToolResponse> {
    let obj = raw
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("tool_result must be a dict"))?;
    let call_id = obj
        .get("call_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("tool_result missing non-empty `call_id`"))?;
    let content_val = obj
        .get("content")
        .ok_or_else(|| anyhow::anyhow!("tool_result missing `content`"))?;
    let is_error = obj
        .get("is_error")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let content_str = format_tool_result_for_genai(content_val, is_error);
    let mut tr = ToolResponse::new(call_id, content_str);
    if let Some(fn_name) = obj
        .get("fn_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        tr = tr.with_fn_name(fn_name);
    }
    Ok(tr)
}

async fn resolve_blob_attachments_in_message(
    exec: &ExecCtx,
    raw: &Value,
) -> anyhow::Result<Value> {
    let Some(arr) = raw.get("attachments").and_then(Value::as_array) else {
        return Ok(raw.clone());
    };
    let needs_resolution = arr.iter().any(|att| {
        att.get("blob_id")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
    });
    if !needs_resolution {
        return Ok(raw.clone());
    }
    let scope = exec.blob_scope().ok_or_else(|| {
        anyhow::anyhow!(
            "`blob_id` attachment requires an attached ObjectBlobStore on ExecCtx (hosted `starness serve` instance)"
        )
    })?;
    let mut cloned = raw.clone();
    let out_arr = cloned
        .get_mut("attachments")
        .and_then(Value::as_array_mut)
        .expect("attachments array checked above");
    for att in out_arr.iter_mut() {
        let Some(blob_id) = att
            .get("blob_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
        else {
            continue;
        };
        let (meta, bytes) = scope
            .store
            .get(&scope.machine_id, &scope.instance_id, &blob_id)
            .await
            .with_context(|| format!("failed reading blob `{blob_id}`"))?
            .ok_or_else(|| anyhow::anyhow!("attachment blob `{blob_id}` not found"))?;
        use base64::Engine as _;
        let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
        if let Some(obj) = att.as_object_mut() {
            obj.remove("blob_id");
            obj.insert("base64".to_owned(), Value::String(b64));
            let has_mime = obj
                .get("mime")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
            if !has_mime {
                obj.insert("mime".to_owned(), Value::String(meta.mime));
            }
            let has_name = obj
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
            if !has_name {
                obj.insert("name".to_owned(), Value::String(meta.name));
            }
        }
    }
    Ok(cloned)
}

fn parse_attachment(raw: &Value) -> anyhow::Result<ContentPart> {
    let obj = raw
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("attachment must be a dict created by `attachment(...)`"))?;
    let path_opt = obj
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let b64_opt = obj
        .get("base64")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let url_opt = obj
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let mime_opt = obj
        .get("mime")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let name_opt = obj
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    match (path_opt, b64_opt, url_opt) {
        (Some(path), None, None) => {
            let mut bin = Binary::from_file(path)
                .with_context(|| format!("failed reading attachment file `{path}`"))?;
            if let Some(mime) = mime_opt {
                bin.content_type = mime.to_owned();
            }
            if let Some(name) = name_opt {
                bin.name = Some(name);
            }
            Ok(ContentPart::Binary(bin))
        }
        (None, Some(b64), None) => {
            let mime = mime_opt
                .ok_or_else(|| anyhow::anyhow!("base64 attachment requires non-empty `mime`"))?;
            Ok(ContentPart::from_binary_base64(mime, b64, name_opt))
        }
        (None, None, Some(url)) => {
            let mime = mime_opt
                .ok_or_else(|| anyhow::anyhow!("url attachment requires non-empty `mime`"))?;
            Ok(ContentPart::from_binary_url(mime, url, name_opt))
        }
        _ => bail!("attachment requires exactly one of `path`, `base64`, `url`, or `blob_id`"),
    }
}

fn parse_model_spec(
    raw: &Value,
    scrubber: &mut SecretScrubber,
) -> anyhow::Result<ParsedModelSpec> {
    if let Some(model_str) = raw.as_str() {
        let trimmed = model_str.trim();
        if trimmed.is_empty() {
            bail!("`invoke_llm` `model` string must not be empty");
        }
        return Ok(ParsedModelSpec {
            model: trimmed.to_owned(),
            api_key: None,
            endpoint: None,
            temperature: None,
            max_tokens: None,
            top_p: None,
            reasoning_effort: None,
            billing: BillingMode::Auto,
            pricing: None,
        });
    }

    let obj = raw.as_object().ok_or_else(|| {
        anyhow::anyhow!("`invoke_llm` `model` must be a `str` or `LlmModel` record")
    })?;
    let model = obj
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("`LlmModel` missing non-empty `model` field"))?
        .to_owned();

    let api_key = resolve_optional_secret_value(obj.get("api_key"), "api_key", scrubber)?;
    let endpoint = obj
        .get("endpoint")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let temperature = match obj.get("temperature") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_f64()
                .ok_or_else(|| anyhow::anyhow!("`LlmModel.temperature` must be a number"))?,
        ),
    };
    let max_tokens = match obj.get("max_tokens") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let n = v
                .as_u64()
                .filter(|&n| n > 0 && n <= u64::from(u32::MAX))
                .ok_or_else(|| {
                    anyhow::anyhow!("`LlmModel.max_tokens` must be a positive 32-bit integer")
                })?;
            Some(n as u32)
        }
    };
    let top_p = match obj.get("top_p") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_f64()
                .ok_or_else(|| anyhow::anyhow!("`LlmModel.top_p` must be a number"))?,
        ),
    };
    let reasoning_effort = match obj.get("reasoning_effort") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let kw = v
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("`LlmModel.reasoning_effort` must be a string"))?
                .trim()
                .to_ascii_lowercase();
            Some(ReasoningEffort::from_keyword(&kw).ok_or_else(|| {
                anyhow::anyhow!(
                    "unsupported `reasoning_effort` `{kw}` (expected `zero`, `minimal`, `low`, `medium`, `high`, `xhigh`, or `max`)"
                )
            })?)
        }
    };

    let billing = parse_billing_mode_value(obj.get("billing"));
    let pricing = parse_model_pricing_value(obj.get("pricing"));

    Ok(ParsedModelSpec {
        model,
        api_key,
        endpoint,
        temperature,
        max_tokens,
        top_p,
        reasoning_effort,
        billing,
        pricing,
    })
}

fn parse_schema_spec(raw: Option<&Value>) -> anyhow::Result<Option<(String, Value)>> {
    let Some(val) = raw else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let obj = val
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("`invoke_llm` `schema` descriptor must be an object"))?;
    if let (Some(name), Some(schema)) = (
        obj.get("name").and_then(Value::as_str),
        obj.get("schema"),
    ) {
        return Ok(Some((name.to_owned(), schema.clone())));
    }
    Ok(Some(("structured_output".to_owned(), val.clone())))
}

/// Ensures an explicit `endpoint` base URL ends its path with `/` so `reqwest::Url::join`
/// appends provider routes (`chat/completions`, `messages`, etc.) beneath the path prefix.
fn normalize_base_endpoint(raw: &str) -> String {
    let trimmed = raw.trim();
    match trimmed.split_once('?') {
        Some((path_part, query)) => {
            if path_part.ends_with('/') {
                trimmed.to_owned()
            } else {
                format!("{path_part}/?{query}")
            }
        }
        None => {
            if trimmed.ends_with('/') {
                trimmed.to_owned()
            } else {
                format!("{trimmed}/")
            }
        }
    }
}

/// Parses structured JSON text from the model, tolerating optional surrounding markdown code fences.
fn parse_structured_json(raw: &str) -> anyhow::Result<Value> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("model returned empty text instead of JSON");
    }
    if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
        return Ok(v);
    }
    if let Some(fenced) = strip_markdown_json_fence(trimmed)
        && let Ok(v) = serde_json::from_str::<Value>(fenced)
    {
        return Ok(v);
    }
    let err = serde_json::from_str::<Value>(trimmed).unwrap_err();
    Err(anyhow::anyhow!("invalid JSON response `{trimmed}`: {err}"))
}

fn strip_markdown_json_fence(s: &str) -> Option<&str> {
    let inner = s.strip_prefix("```")?.strip_suffix("```")?.trim();
    let without_lang = inner
        .strip_prefix("json")
        .or_else(|| inner.strip_prefix("JSON"))
        .unwrap_or(inner);
    Some(without_lang.trim())
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    #[test]
    fn normalizes_base_endpoint_trailing_slash_and_strips_json_fences() {
        assert_eq!(
            normalize_base_endpoint("http://127.0.0.1:11434/v1"),
            "http://127.0.0.1:11434/v1/"
        );
        assert_eq!(
            normalize_base_endpoint("http://127.0.0.1:11434/v1/"),
            "http://127.0.0.1:11434/v1/"
        );
        assert_eq!(
            normalize_base_endpoint("https://proxy.example.com/v1?api-version=2025-01"),
            "https://proxy.example.com/v1/?api-version=2025-01"
        );

        let fenced = "```json\n{\"headline\": \"v1.0\", \"breaking\": false}\n```";
        let parsed = parse_structured_json(fenced).expect("fenced JSON should parse");
        assert_eq!(parsed["headline"], "v1.0");
        assert_eq!(parsed["breaking"], false);
    }

    #[test]
    fn round_trips_canonical_message_with_genai_adapter() {
        let original = ChatMessage::assistant(MessageContent::from_parts(vec![
            ContentPart::ThoughtSignature("sig_turn_1".to_owned()),
            ContentPart::ReasoningContent("Checking two files in parallel".to_owned()),
            ContentPart::Text("Calling read_file twice.".to_owned()),
            ContentPart::ToolCall(ToolCall {
                call_id: "call_1".to_owned(),
                fn_name: "read_file".to_owned(),
                fn_arguments: json!({"path": "a.rs"}),
                thought_signatures: Some(vec!["sig_tc_1".to_owned()]),
            }),
            ContentPart::ToolCall(ToolCall {
                call_id: "call_2".to_owned(),
                fn_name: "read_file".to_owned(),
                fn_arguments: json!({"path": "b.rs"}),
                thought_signatures: None,
            }),
            ContentPart::from_binary_base64("image/png", "iVBORw0KGgo=", Some("shot.png".to_owned())),
            ContentPart::from_binary_url("image/jpeg", "https://example.com/a.jpg", None),
            ContentPart::Custom(CustomPart {
                model_iden: Some(ModelIden::new(AdapterKind::Anthropic, "claude-haiku-5-5")),
                data: json!({"type": "redacted_thinking", "data": "enc_blob_123"}),
            }),
            ContentPart::Custom(CustomPart {
                model_iden: Some(ModelIden::new(AdapterKind::OpenRouter, "gpt-6-luna")),
                data: json!({"type": "reasoning.encrypted", "data": "enc_or_456", "index": 0}),
            }),
            ContentPart::Custom(CustomPart {
                model_iden: None,
                data: json!({"type": "opaque_no_iden", "payload": 42}),
            }),
            ContentPart::Custom(CustomPart {
                model_iden: Some(ModelIden::new(AdapterKind::Custom(2), "local-model")),
                data: json!({"type": "custom_adapter", "ok": true}),
            }),
        ]));

        let canonical = genai_to_canonical(&original);
        assert_eq!(canonical.role, MessageRole::Assistant);
        assert_eq!(canonical.parts.len(), 11);
        assert_eq!(canonical.tool_calls().len(), 2);
        assert_eq!(canonical.text(), "Calling read_file twice.");

        let serialized = serde_json::to_value(&canonical).expect("serialize canonical");
        let deserialized: CanonicalMessage =
            serde_json::from_value(serialized).expect("deserialize canonical");
        assert_eq!(deserialized, canonical);

        let restored = canonical_to_genai(&deserialized);
        assert_eq!(restored.content.len(), 11);
        assert_eq!(restored.content.tool_calls().len(), 2);
        assert_eq!(restored.content.tool_calls()[0].call_id, "call_1");
        assert_eq!(
            restored.content.tool_calls()[0].thought_signatures.as_deref(),
            Some(&["sig_tc_1".to_owned()][..])
        );
        assert_eq!(restored.content.tool_calls()[1].call_id, "call_2");
        assert_eq!(restored.content.texts(), vec!["Calling read_file twice."]);

        let custom_parts: Vec<&CustomPart> = restored
            .content
            .iter()
            .filter_map(|part| match part {
                ContentPart::Custom(custom) => Some(custom),
                _ => None,
            })
            .collect();
        assert_eq!(custom_parts.len(), 4);
        assert_eq!(
            custom_parts[0].model_iden,
            Some(ModelIden::new(AdapterKind::Anthropic, "claude-haiku-5-5"))
        );
        assert_eq!(
            custom_parts[0].data,
            json!({"type": "redacted_thinking", "data": "enc_blob_123"})
        );
        assert_eq!(
            custom_parts[1].model_iden,
            Some(ModelIden::new(AdapterKind::OpenRouter, "gpt-6-luna"))
        );
        assert_eq!(
            custom_parts[1].data,
            json!({"type": "reasoning.encrypted", "data": "enc_or_456", "index": 0})
        );
        assert_eq!(custom_parts[2].model_iden, None);
        assert_eq!(
            custom_parts[2].data,
            json!({"type": "opaque_no_iden", "payload": 42})
        );
        assert_eq!(
            custom_parts[3].model_iden,
            Some(ModelIden::new(AdapterKind::Custom(2), "local-model"))
        );
        assert_eq!(
            custom_parts[3].data,
            json!({"type": "custom_adapter", "ok": true})
        );

        let edge_msg = CanonicalMessage {
            role: MessageRole::Assistant,
            parts: vec![
                IrContentPart::Custom {
                    provider: Some("unknown_future_provider".to_owned()),
                    model_name: Some("m1".to_owned()),
                    data: json!({"type": "opaque"}),
                },
                IrContentPart::ToolResult {
                    call_id: "c_err".to_owned(),
                    name: Some("bash".to_owned()),
                    content: json!("permission denied"),
                    is_error: true,
                },
            ],
        };
        let edge_genai = canonical_to_genai(&edge_msg);
        assert_eq!(edge_genai.content.len(), 1);
        let tr = edge_genai.content.tool_responses();
        assert_eq!(tr.len(), 1);
        let parsed: Value = serde_json::from_str(&tr[0].content).expect("json error wrapper");
        assert_eq!(parsed, json!({"is_error": true, "error": "permission denied"}));

        let tool_canonical = CanonicalMessage {
            role: MessageRole::Tool,
            parts: vec![IrContentPart::ToolResult {
                call_id: "call_1".to_owned(),
                name: Some("read_file".to_owned()),
                content: json!({"stderr": "missing"}),
                is_error: true,
            }],
        };
        let tool_genai = canonical_to_genai(&tool_canonical);
        assert_eq!(tool_genai.role, ChatRole::Tool);
        let back = genai_to_canonical(&tool_genai);
        assert_eq!(back.tool_results()[0].call_id, "call_1");
        assert_eq!(back.tool_results()[0].name.as_deref(), Some("read_file"));
    }

    #[test]
    fn round_trips_thought_signatures_attachments_and_cache_control() {
        let tc = ToolCall {
            call_id: "call_1".to_owned(),
            fn_name: "bash".to_owned(),
            fn_arguments: json!({"command": "ls"}),
            thought_signatures: Some(vec!["sig_abc_123".to_owned()]),
        };
        let native_msg = ChatMessage::assistant_tool_calls_with_thoughts(
            vec![tc],
            vec!["sig_abc_123".to_owned()],
        );
        let canonical = genai_to_canonical(&native_msg);
        let envelope = json!({
            "raw": serde_json::to_value(&canonical).unwrap(),
            "cache": "1h",
        });

        let restored = parse_chat_message(&envelope).expect("round-tripped message should parse");
        assert_eq!(
            restored.options.as_ref().and_then(|o| o.cache_control.clone()),
            Some(CacheControl::Ephemeral1h)
        );
        assert_eq!(restored.content.tool_calls().len(), 1);
        assert_eq!(
            restored.content.tool_calls()[0].thought_signatures.as_deref(),
            Some(&["sig_abc_123".to_owned()][..])
        );

        let user_with_img = json!({
            "role": "user",
            "text": "What is in this screenshot?",
            "attachments": [
                {"base64": "iVBORw0KGgo=", "mime": "image/png", "name": "shot.png"}
            ],
            "cache": "ephemeral",
        });
        let parsed_user = parse_chat_message(&user_with_img).expect("user attachment message");
        assert_eq!(
            parsed_user.options.as_ref().and_then(|o| o.cache_control.clone()),
            Some(CacheControl::Ephemeral)
        );
        assert_eq!(parsed_user.content.len(), 2);

        let batch_tools = json!({
            "role": "tool",
            "results": [
                {"role": "tool", "call_id": "call_1", "fn_name": "bash", "content": {"stdout": "ok"}},
                {"role": "tool", "call_id": "call_2", "fn_name": "read", "content": "hello"}
            ],
            "cache": "5m",
        });
        let parsed_tools = parse_chat_message(&batch_tools).expect("tool_results_msg");
        assert_eq!(parsed_tools.content.len(), 2);
        assert_eq!(
            parsed_tools.options.as_ref().and_then(|o| o.cache_control.clone()),
            Some(CacheControl::Ephemeral5m)
        );
    }

    #[tokio::test]
    async fn executes_streaming_structured_llm_call_against_mock_openai_and_scrubs_secrets() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            // Request 1: SSE streaming structured output
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 16384];
            let n = sock.read(&mut buf).await.unwrap();
            let req_text = String::from_utf8_lossy(&buf[..n]).into_owned();
            assert!(
                req_text.starts_with("POST /v1/chat/completions "),
                "expected /v1/chat/completions, got:\n{req_text}"
            );
            assert!(
                req_text.to_ascii_lowercase().contains("authorization: bearer sk-llm-unit-secret"),
                "expected bearer header in:\n{req_text}"
            );
            assert!(
                req_text.contains("\"json_schema\"") && req_text.contains("\"ReleaseSummary\""),
                "expected JsonSpec response_format in:\n{req_text}"
            );

            let sse_body = concat!(
                "data: {\"id\":\"chatcmpl-1\",\"model\":\"gpt-4o-mini-2024-07-18\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"reasoning_content\":\"Checking changelog...\"}}]}\n\n",
                "data: {\"id\":\"chatcmpl-1\",\"model\":\"gpt-4o-mini-2024-07-18\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"{\\\"headline\\\":\\\"Ship @starness/llm\\\"\"}}]}\n\n",
                "data: {\"id\":\"chatcmpl-1\",\"model\":\"gpt-4o-mini-2024-07-18\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\",\\\"breaking\\\":false}\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":42,\"completion_tokens\":12,\"total_tokens\":54}}\n\n",
                "data: [DONE]\n\n"
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse_body.len(),
                sse_body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
            let _ = sock.shutdown().await;

            // Request 2: 401 echoing secret back -> must be scrubbed!
            let (mut sock2, _) = listener.accept().await.unwrap();
            let _ = sock2.read(&mut buf).await.unwrap();
            let err_body = "{\"error\":{\"message\":\"Invalid key sk-llm-unit-secret\"}}";
            let err_resp = format!(
                "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                err_body.len(),
                err_body
            );
            sock2.write_all(err_resp.as_bytes()).await.unwrap();
            let _ = sock2.shutdown().await;
        });

        let secret_file = std::env::temp_dir().join(format!(
            "starness_llm_key_{}.txt",
            std::process::id()
        ));
        std::fs::write(&secret_file, "sk-llm-unit-secret\n").unwrap();

        let input = json!({
            "model": {
                "model": "openai::gpt-4o-mini",
                "api_key": {
                    "$starness_secret": {
                        "source": "file",
                        "name": secret_file.to_string_lossy(),
                        "prefix": "",
                        "optional": false
                    }
                },
                "endpoint": format!("http://{addr}/v1"),
                "temperature": 0.1
            },
            "system": "Extract structured JSON.",
            "prompt": "Summarize release",
            "context": {"tag": "v0.2.0"},
            "schema": {
                "name": "ReleaseSummary",
                "schema": {
                    "type": "object",
                    "properties": {
                        "headline": {"type": "string"},
                        "breaking": {"type": "boolean"}
                    },
                    "required": ["headline", "breaking"],
                    "additionalProperties": false
                }
            },
            "stream": true,
            "timeout_ms": 10000
        });

        let out = execute_llm(&ExecCtx::empty(), json!({}), input.clone())
            .await
            .expect("streaming structured LLM call should succeed");
        assert_eq!(out["provider"], "openai");
        assert_eq!(out["structured"]["headline"], "Ship @starness/llm");
        assert_eq!(out["structured"]["breaking"], false);
        assert_eq!(out["reasoning"], "Checking changelog...");
        assert_eq!(out["usage"]["prompt_tokens"], 42);
        assert_eq!(out["usage"]["completion_tokens"], 12);
        assert_eq!(out["usage"]["total_tokens"], 54);
        assert_eq!(out["message"]["role"], "assistant");
        assert!(out["message"]["parts"].is_array());

        let mut non_stream_input = input;
        non_stream_input["stream"] = json!(false);
        let err = execute_llm(&ExecCtx::empty(), json!({}), non_stream_input)
            .await
            .expect_err("401 should fail");
        let _ = std::fs::remove_file(&secret_file);
        let msg = format!("{err:#}");
        assert!(
            !msg.contains("sk-llm-unit-secret"),
            "secret leaked in error message: {msg}"
        );

        server.await.unwrap();
    }

    #[tokio::test]
    async fn executes_multiturn_tool_call_and_round_trips_assistant_message() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            // Turn 1: model responds with a tool call
            let (mut sock1, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 16384];
            let n1 = sock1.read(&mut buf).await.unwrap();
            let req1 = String::from_utf8_lossy(&buf[..n1]).into_owned();
            assert!(
                req1.contains("\"tools\"") && req1.contains("\"bash\""),
                "expected bash tool in turn 1:\n{req1}"
            );

            let body1 = json!({
                "id": "chatcmpl-tool-1",
                "model": "gpt-4o-mini",
                "choices": [{
                    "index": 0,
                    "message": {
                        "role": "assistant",
                        "content": null,
                        "tool_calls": [{
                            "id": "call_bash_42",
                            "type": "function",
                            "function": {
                                "name": "bash",
                                "arguments": "{\"command\":\"echo hi\"}"
                            }
                        }]
                    },
                    "finish_reason": "tool_calls"
                }],
                "usage": {"prompt_tokens": 30, "completion_tokens": 10, "total_tokens": 40}
            })
            .to_string();
            let resp1 = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body1}",
                body1.len()
            );
            sock1.write_all(resp1.as_bytes()).await.unwrap();
            let _ = sock1.shutdown().await;

            // Turn 2: verify assistant tool_call + tool response are present on wire!
            let (mut sock2, _) = listener.accept().await.unwrap();
            let n2 = sock2.read(&mut buf).await.unwrap();
            let req2 = String::from_utf8_lossy(&buf[..n2]).into_owned();
            assert!(
                req2.contains("call_bash_42") && req2.contains("hi from bash"),
                "expected round-tripped tool call + tool result in turn 2:\n{req2}"
            );

            let body2 = json!({
                "id": "chatcmpl-tool-2",
                "model": "gpt-4o-mini",
                "choices": [{
                    "index": 0,
                    "message": {
                        "role": "assistant",
                        "content": "The command printed: hi from bash"
                    },
                    "finish_reason": "stop"
                }],
                "usage": {"prompt_tokens": 55, "completion_tokens": 9, "total_tokens": 64}
            })
            .to_string();
            let resp2 = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body2}",
                body2.len()
            );
            sock2.write_all(resp2.as_bytes()).await.unwrap();
            let _ = sock2.shutdown().await;
        });

        let base_model = json!({
            "model": "openai::gpt-4o-mini",
            "endpoint": format!("http://{addr}/v1"),
        });
        let tools = json!([{
            "name": "bash",
            "description": "Run a shell command",
            "schema": {
                "name": "BashArgs",
                "schema": {
                    "type": "object",
                    "properties": {"command": {"type": "string"}},
                    "required": ["command"],
                    "additionalProperties": false
                }
            }
        }]);

        let turn1 = execute_llm(
            &ExecCtx::empty(),
            json!({}),
            json!({
                "model": base_model,
                "system": "You are a coding assistant.",
                "messages": [{"role": "user", "text": "Run echo hi"}],
                "tools": tools,
                "tool_choice": "auto",
                "stream": false,
                "timeout_ms": 10000
            }),
        )
        .await
        .expect("turn 1 tool call");
        assert_eq!(turn1["tool_calls"][0]["id"], "call_bash_42");
        assert_eq!(turn1["tool_calls"][0]["name"], "bash");
        assert_eq!(turn1["tool_calls"][0]["args"]["command"], "echo hi");

        let turn2 = execute_llm(
            &ExecCtx::empty(),
            json!({}),
            json!({
                "model": base_model,
                "system": "You are a coding assistant.",
                "messages": [
                    {"role": "user", "text": "Run echo hi"},
                    turn1["message"].clone(),
                    {
                        "role": "tool",
                        "call_id": "call_bash_42",
                        "fn_name": "bash",
                        "content": {"stdout": "hi from bash", "exit_code": 0}
                    }
                ],
                "tools": tools,
                "stream": false,
                "timeout_ms": 10000
            }),
        )
        .await
        .expect("turn 2 final reply");
        assert!(turn1["message"].get("$starness_llm_msg").is_none());
        assert!(turn1["message"].get("parts").and_then(Value::as_array).is_some());
        assert_eq!(turn2["text"], "The command printed: hi from bash");
        assert_eq!(turn2["tool_calls"], json!([]));

        server.await.unwrap();
    }

    #[test]
    fn parse_chat_message_handles_canonical_variants_cache_and_errors() {
        let canonical = json!({
            "role": "assistant",
            "parts": [
                {"thought": {"text": "Deep reasoning", "signature": "sig_both"}},
                {"text": {"text": "Answer"}},
                {"custom": {"provider": "unknown_provider", "model_name": "m1", "data": {"k": 1}}},
                {"custom": {"provider": "anthropic", "data": {"k": 2}}}
            ],
            "cache": "1h"
        });
        let msg = parse_chat_message(&canonical).expect("direct canonical message should parse");
        assert_eq!(msg.role, ChatRole::Assistant);
        assert!(msg.options.is_some());

        let parts: Vec<&ContentPart> = msg.content.iter().collect();
        assert_eq!(parts.len(), 3);
        assert!(matches!(parts[0], ContentPart::ThoughtSignature(s) if s == "sig_both"));
        assert!(matches!(parts[1], ContentPart::ReasoningContent(r) if r == "Deep reasoning"));
        assert!(matches!(parts[2], ContentPart::Text(t) if t == "Answer"));

        let wrapped = json!({
            "role": "assistant",
            "raw": {
                "role": "assistant",
                "parts": [{"text": {"text": "Wrapped"}}]
            },
            "cache": "5m"
        });
        let wrapped_msg = parse_chat_message(&wrapped).expect("wrapped canonical raw");
        assert!(wrapped_msg.options.is_some());
        assert_eq!(wrapped_msg.content.texts(), vec!["Wrapped"]);

        let malformed = json!({
            "role": "assistant",
            "parts": [{"not_a_real_part": {}}]
        });
        assert!(
            parse_chat_message(&malformed).is_err(),
            "malformed canonical parts must error instead of silently falling through"
        );
    }

    #[test]
    fn parse_chat_message_survives_arbitrary_json_without_panicking() {
        use proptest::prelude::*;

        let leaf = prop_oneof![
            Just(Value::Null),
            any::<bool>().prop_map(Value::Bool),
            (-100i64..=100i64).prop_map(|n| json!(n)),
            "[a-z_]{0,12}".prop_map(Value::String),
        ];
        let arb_val = leaf.prop_recursive(3, 20, 4, |inner| {
            prop_oneof![
                prop::collection::vec(inner.clone(), 0..4).prop_map(Value::Array),
                prop::collection::btree_map(
                    prop_oneof![
                        Just("role".to_owned()),
                        Just("parts".to_owned()),
                        Just("raw".to_owned()),
                        Just("text".to_owned()),
                        Just("cache".to_owned()),
                        Just("attachments".to_owned()),
                        Just("results".to_owned()),
                        "[a-z]{1,6}",
                    ],
                    inner,
                    0..4
                )
                .prop_map(|m| Value::Object(m.into_iter().collect())),
            ]
        });

        let mut runner = proptest::test_runner::TestRunner::new(
            proptest::test_runner::Config::with_cases(128),
        );
        runner
            .run(&arb_val, |val| {
                let _ = parse_chat_message(&val);
                Ok(())
            })
            .expect("parse_chat_message must never panic on arbitrary JSON");
    }

    async fn read_http_request_body(sock: &mut tokio::net::TcpStream) -> String {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let header_end = loop {
            let n = sock.read(&mut chunk).await.expect("read http request");
            assert!(n > 0, "unexpected EOF reading HTTP request headers");
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let headers = String::from_utf8_lossy(&buf[..header_end]);
        let content_len = headers
            .lines()
            .find_map(|line| {
                let (k, v) = line.split_once(':')?;
                k.eq_ignore_ascii_case("content-length")
                    .then(|| v.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        while buf.len() < header_end + content_len {
            let n = sock.read(&mut chunk).await.expect("read http body");
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        String::from_utf8_lossy(&buf[header_end..header_end + content_len]).into_owned()
    }

    async fn send_http_response(
        sock: &mut tokio::net::TcpStream,
        content_type: &str,
        body: &str,
    ) {
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        sock.write_all(resp.as_bytes()).await.unwrap();
        let _ = sock.shutdown().await;
    }

    fn read_file_tool_schema() -> Value {
        json!([{
            "name": "read_file",
            "description": "Read a file",
            "schema": {
                "name": "ReadFileArgs",
                "schema": {
                    "type": "object",
                    "properties": {"path": {"type": "string"}},
                    "required": ["path"],
                    "additionalProperties": false
                }
            }
        }])
    }

    #[tokio::test]
    async fn anthropic_interleaved_thinking_redacted_and_tool_use_round_trips_stream_and_non_stream() {
        let mut replayed_contents: Vec<Value> = Vec::new();
        for stream_mode in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();

            let server = tokio::spawn(async move {
                // Turn 1: interleaved thinking + redacted_thinking + thinking + tool_use
                let (mut sock1, _) = listener.accept().await.unwrap();
                let _ = read_http_request_body(&mut sock1).await;
                if stream_mode {
                    let sse = [
                        json!({
                            "type": "message_start",
                            "message": {
                                "id": "msg_1",
                                "type": "message",
                                "role": "assistant",
                                "model": "claude-haiku-5-5",
                                "content": [],
                                "usage": {"input_tokens": 12, "output_tokens": 1}
                            }
                        }),
                        json!({
                            "type": "content_block_start",
                            "index": 0,
                            "content_block": {"type": "thinking", "thinking": "", "signature": ""}
                        }),
                        json!({
                            "type": "content_block_delta",
                            "index": 0,
                            "delta": {"type": "thinking_delta", "thinking": "Step 1"}
                        }),
                        json!({
                            "type": "content_block_delta",
                            "index": 0,
                            "delta": {"type": "signature_delta", "signature": "sig-1"}
                        }),
                        json!({"type": "content_block_stop", "index": 0}),
                        json!({
                            "type": "content_block_start",
                            "index": 1,
                            "content_block": {"type": "redacted_thinking", "data": "enc-redacted-1"}
                        }),
                        json!({"type": "content_block_stop", "index": 1}),
                        json!({
                            "type": "content_block_start",
                            "index": 2,
                            "content_block": {"type": "thinking", "thinking": "", "signature": ""}
                        }),
                        json!({
                            "type": "content_block_delta",
                            "index": 2,
                            "delta": {"type": "thinking_delta", "thinking": "Step 2"}
                        }),
                        json!({
                            "type": "content_block_delta",
                            "index": 2,
                            "delta": {"type": "signature_delta", "signature": "sig-2"}
                        }),
                        json!({"type": "content_block_stop", "index": 2}),
                        json!({
                            "type": "content_block_start",
                            "index": 3,
                            "content_block": {"type": "tool_use", "id": "toolu_1", "name": "read_file", "input": {}}
                        }),
                        json!({
                            "type": "content_block_delta",
                            "index": 3,
                            "delta": {"type": "input_json_delta", "partial_json": "{\"path\":\"a.rs\"}"}
                        }),
                        json!({"type": "content_block_stop", "index": 3}),
                        json!({
                            "type": "message_delta",
                            "delta": {"stop_reason": "tool_use"},
                            "usage": {"output_tokens": 20}
                        }),
                        json!({"type": "message_stop"}),
                    ]
                    .iter()
                    .map(|ev| format!("event: {}\ndata: {ev}\n\n", ev["type"].as_str().unwrap()))
                    .collect::<String>();
                    send_http_response(&mut sock1, "text/event-stream", &sse).await;
                } else {
                    let body1 = json!({
                        "id": "msg_1",
                        "type": "message",
                        "role": "assistant",
                        "model": "claude-haiku-5-5",
                        "content": [
                            {"type": "thinking", "thinking": "Step 1", "signature": "sig-1"},
                            {"type": "redacted_thinking", "data": "enc-redacted-1"},
                            {"type": "thinking", "thinking": "Step 2", "signature": "sig-2"},
                            {"type": "tool_use", "id": "toolu_1", "name": "read_file", "input": {"path": "a.rs"}}
                        ],
                        "stop_reason": "tool_use",
                        "usage": {"input_tokens": 12, "output_tokens": 20}
                    })
                    .to_string();
                    send_http_response(&mut sock1, "application/json", &body1).await;
                }

                // Turn 2: capture outbound Anthropic JSON request body
                let (mut sock2, _) = listener.accept().await.unwrap();
                let req2_body = read_http_request_body(&mut sock2).await;
                let req2_json: Value = serde_json::from_str(&req2_body).expect("parse turn 2 body");
                let body2 = json!({
                    "id": "msg_2",
                    "type": "message",
                    "role": "assistant",
                    "model": "claude-haiku-5-5",
                    "content": [{"type": "text", "text": "Done reading."}],
                    "stop_reason": "end_turn",
                    "usage": {"input_tokens": 30, "output_tokens": 5}
                })
                .to_string();
                send_http_response(&mut sock2, "application/json", &body2).await;
                req2_json
            });

            let secret_file = std::env::temp_dir().join(format!(
                "starness_llm_anth_key_{}_{}",
                std::process::id(),
                stream_mode
            ));
            std::fs::write(&secret_file, "sk-ant-test-key").unwrap();
            let model_cfg = json!({
                "model": "anthropic::claude-haiku-5-5",
                "endpoint": format!("http://{addr}/v1"),
                "api_key": {
                    "$starness_secret": {
                        "source": "file",
                        "name": secret_file.to_string_lossy(),
                        "prefix": "",
                        "optional": false
                    }
                }
            });

            let turn1 = execute_llm(
                &ExecCtx::empty(),
                json!({}),
                json!({
                    "model": model_cfg,
                    "messages": [{"role": "user", "text": "Read a.rs"}],
                    "tools": read_file_tool_schema(),
                    "stream": stream_mode,
                    "timeout_ms": 10000
                }),
            )
            .await
            .expect("anthropic turn 1");

            assert!(turn1["message"].get("$starness_llm_msg").is_none());
            assert!(
                !turn1["text"].as_str().unwrap_or("").contains("enc-redacted-1"),
                "opaque redacted_thinking leaked into text (stream={stream_mode}): {turn1}"
            );
            let parts = turn1["message"]["parts"].as_array().expect("canonical parts");
            assert!(
                parts.iter().any(|p| p
                    .get("custom")
                    .and_then(|c| c.get("data"))
                    .and_then(|d| d.get("type"))
                    .and_then(Value::as_str)
                    == Some("redacted_thinking")),
                "missing redacted_thinking custom part (stream={stream_mode}): {turn1}"
            );

            // Round-trip canonical message through JSON text persistence.
            let persisted_str = serde_json::to_string(&turn1["message"]).unwrap();
            let rehydrated_msg: Value = serde_json::from_str(&persisted_str).unwrap();

            let turn2 = execute_llm(
                &ExecCtx::empty(),
                json!({}),
                json!({
                    "model": model_cfg,
                    "messages": [
                        {"role": "user", "text": "Read a.rs"},
                        rehydrated_msg,
                        {
                            "role": "tool",
                            "call_id": "toolu_1",
                            "fn_name": "read_file",
                            "content": {"contents": "fn main() {}"}
                        }
                    ],
                    "tools": read_file_tool_schema(),
                    "stream": false,
                    "timeout_ms": 10000
                }),
            )
            .await
            .expect("anthropic turn 2");
            let _ = std::fs::remove_file(&secret_file);
            assert_eq!(turn2["text"], "Done reading.");

            let req2_json = server.await.unwrap();
            let assistant_content = req2_json["messages"]
                .as_array()
                .unwrap()
                .iter()
                .find(|m| m["role"] == "assistant")
                .expect("assistant message in turn 2")["content"]
                .clone();
            assert_eq!(
                assistant_content,
                json!([
                    {"type": "thinking", "thinking": "Step 1", "signature": "sig-1"},
                    {"type": "redacted_thinking", "data": "enc-redacted-1"},
                    {"type": "thinking", "thinking": "Step 2", "signature": "sig-2"},
                    {"type": "tool_use", "id": "toolu_1", "name": "read_file", "input": {"path": "a.rs"}}
                ]),
                "stream={stream_mode}: {req2_json}"
            );
            replayed_contents.push(assistant_content);
        }
        assert_eq!(replayed_contents[0], replayed_contents[1]);
    }

    #[tokio::test]
    async fn openrouter_reasoning_details_echoes_on_openrouter_and_is_isolated_from_other_adapters() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let expected_details = json!([
            {"type": "reasoning.text", "text": "Read first.", "signature": "sig-or-1", "format": "anthropic-claude-v1", "index": 0},
            {"type": "reasoning.encrypted", "data": "opaque-or-bytes", "format": "openai-responses-v1", "index": 1}
        ]);
        let expected_details_srv = expected_details.clone();

        let server = tokio::spawn(async move {
            // Turn 1: OpenRouter returns reasoning_details + tool_calls
            let (mut sock1, _) = listener.accept().await.unwrap();
            let _ = read_http_request_body(&mut sock1).await;
            let body1 = json!({
                "id": "gen-or-1",
                "model": "anthropic/claude-haiku-5-5",
                "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15},
                "choices": [{
                    "finish_reason": "tool_calls",
                    "message": {
                        "role": "assistant",
                        "content": "",
                        "reasoning": "Read first.",
                        "reasoning_details": expected_details_srv,
                        "tool_calls": [{
                            "id": "call_or_1",
                            "type": "function",
                            "function": {"name": "read_file", "arguments": "{\"path\":\"/runbook\"}"}
                        }]
                    }
                }]
            })
            .to_string();
            send_http_response(&mut sock1, "application/json", &body1).await;

            // Turn 2a: OpenRouter continuation
            let (mut sock2a, _) = listener.accept().await.unwrap();
            let req2a: Value = serde_json::from_str(&read_http_request_body(&mut sock2a).await).unwrap();
            let body2 = json!({
                "id": "gen-or-2",
                "model": "anthropic/claude-haiku-5-5",
                "usage": {"prompt_tokens": 20, "completion_tokens": 4, "total_tokens": 24},
                "choices": [{
                    "finish_reason": "stop",
                    "message": {"role": "assistant", "content": "ok"}
                }]
            })
            .to_string();
            send_http_response(&mut sock2a, "application/json", &body2).await;

            // Turn 2b: plain OpenAI continuation (must NOT echo OpenRouter reasoning_details)
            let (mut sock2b, _) = listener.accept().await.unwrap();
            let req2b: Value = serde_json::from_str(&read_http_request_body(&mut sock2b).await).unwrap();
            send_http_response(&mut sock2b, "application/json", &body2).await;

            (req2a, req2b)
        });

        let secret_file = std::env::temp_dir().join(format!(
            "starness_llm_or_key_{}",
            std::process::id()
        ));
        std::fs::write(&secret_file, "sk-or-test-key").unwrap();
        let secret_spec = json!({
            "$starness_secret": {
                "source": "file",
                "name": secret_file.to_string_lossy(),
                "prefix": "",
                "optional": false
            }
        });
        let or_model = json!({
            "model": "open_router::anthropic/claude-haiku-5-5",
            "endpoint": format!("http://{addr}/v1"),
            "api_key": secret_spec,
        });
        let oai_model = json!({
            "model": "openai::gpt-4o-mini",
            "endpoint": format!("http://{addr}/v1"),
            "api_key": secret_spec,
        });

        let turn1 = execute_llm(
            &ExecCtx::empty(),
            json!({}),
            json!({
                "model": or_model,
                "messages": [{"role": "user", "text": "Inspect runbook"}],
                "tools": read_file_tool_schema(),
                "stream": false,
                "timeout_ms": 10000
            }),
        )
        .await
        .expect("openrouter turn 1");

        let custom_providers: Vec<&str> = turn1["message"]["parts"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|p| p.get("custom")?.get("provider")?.as_str())
            .collect();
        assert_eq!(custom_providers, vec!["open_router", "open_router"]);

        let history = json!([
            {"role": "user", "text": "Inspect runbook"},
            turn1["message"].clone(),
            {
                "role": "tool",
                "call_id": "call_or_1",
                "fn_name": "read_file",
                "content": {"contents": "runbook"}
            }
        ]);

        let _ = execute_llm(
            &ExecCtx::empty(),
            json!({}),
            json!({
                "model": or_model,
                "messages": history,
                "tools": read_file_tool_schema(),
                "stream": false,
                "timeout_ms": 10000
            }),
        )
        .await
        .expect("openrouter turn 2a");

        let _ = execute_llm(
            &ExecCtx::empty(),
            json!({}),
            json!({
                "model": oai_model,
                "messages": history,
                "tools": read_file_tool_schema(),
                "stream": false,
                "timeout_ms": 10000
            }),
        )
        .await
        .expect("openai turn 2b");
        let _ = std::fs::remove_file(&secret_file);

        let (req2a, req2b) = server.await.unwrap();
        let or_asst = req2a["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["role"] == "assistant")
            .expect("openrouter assistant turn");
        assert_eq!(
            or_asst["reasoning_details"], expected_details,
            "OpenRouter must echo reasoning_details verbatim: {req2a}"
        );

        let oai_asst = req2b["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["role"] == "assistant")
            .expect("openai assistant turn");
        assert!(
            oai_asst.get("reasoning_details").is_none(),
            "OpenRouter reasoning_details must not leak to plain OpenAI adapter: {req2b}"
        );
    }

    #[tokio::test]
    async fn gemini_streamed_thoughts_and_thought_signatures_round_trip_with_tool_calls() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            // Turn 1: Gemini SSE with two thought chunks + signed functionCall
            let (mut sock1, _) = listener.accept().await.unwrap();
            let _ = read_http_request_body(&mut sock1).await;
            let frame1 = json!({
                "candidates": [{
                    "content": {
                        "role": "model",
                        "parts": [
                            {"text": "First thought. ", "thought": true},
                            {"text": "Second thought.", "thought": true}
                        ]
                    },
                    "index": 0
                }],
                "usageMetadata": {"promptTokenCount": 3, "candidatesTokenCount": 2, "totalTokenCount": 5}
            });
            let frame2 = json!({
                "candidates": [{
                    "content": {
                        "role": "model",
                        "parts": [
                            {
                                "functionCall": {"name": "read_file", "args": {"path": "/a"}, "id": "call_a"},
                                "thoughtSignature": "sig-gem-a"
                            }
                        ]
                    },
                    "finishReason": "STOP",
                    "index": 0
                }],
                "usageMetadata": {"promptTokenCount": 3, "candidatesTokenCount": 5, "totalTokenCount": 8}
            });
            let sse = format!("data: {frame1}\n\ndata: {frame2}\n\n");
            send_http_response(&mut sock1, "text/event-stream", &sse).await;

            // Turn 2: capture outbound Gemini JSON request body
            let (mut sock2, _) = listener.accept().await.unwrap();
            let req2: Value = serde_json::from_str(&read_http_request_body(&mut sock2).await).unwrap();
            let body2 = json!({
                "candidates": [{
                    "content": {"role": "model", "parts": [{"text": "Read complete."}]},
                    "finishReason": "STOP",
                    "index": 0
                }],
                "usageMetadata": {"promptTokenCount": 10, "candidatesTokenCount": 3, "totalTokenCount": 13}
            })
            .to_string();
            send_http_response(&mut sock2, "application/json", &body2).await;
            req2
        });

        let secret_file = std::env::temp_dir().join(format!(
            "starness_llm_gem_key_{}",
            std::process::id()
        ));
        std::fs::write(&secret_file, "test-gemini-key").unwrap();
        let model_cfg = json!({
            "model": "gemini::gemini-2.5-flash",
            "endpoint": format!("http://{addr}/v1beta/"),
            "api_key": {
                "$starness_secret": {
                    "source": "file",
                    "name": secret_file.to_string_lossy(),
                    "prefix": "",
                    "optional": false
                }
            }
        });

        let hub = std::sync::Arc::new(crate::trace::TraceHub::new(
            "gemini_wire_test",
            std::collections::HashMap::new(),
        ));
        let meta = crate::exec_ctx::InvokeMeta {
            invoke_id: "gem-1".to_owned(),
            state: "ask".to_owned(),
            src: "llm".to_owned(),
            branch_name: None,
            ordinal: 0,
        };
        let exec = ExecCtx::new(Some(std::sync::Arc::clone(&hub)), Some(meta));
        let turn1 = execute_llm(
            &exec,
            json!({}),
            json!({
                "model": model_cfg,
                "messages": [{"role": "user", "text": "Read /a"}],
                "tools": read_file_tool_schema(),
                "stream": true,
                "timeout_ms": 10000
            }),
        )
        .await
        .expect("gemini turn 1");

        let has_thought_progress = hub.history().iter().any(|rec| {
            matches!(
                rec.event,
                crate::trace::TraceEvent::ServiceProgress {
                    stream: ProgressKind::AgentThought,
                    ..
                }
            )
        });
        assert!(has_thought_progress, "expected AgentThought progress events");

        let parts = turn1["message"]["parts"].as_array().expect("canonical parts");
        assert!(
            parts.iter().any(|p| p
                .get("tool_call")
                .and_then(|tc| tc.get("thought_signatures"))
                .and_then(Value::as_array)
                .is_some_and(|sigs| sigs.iter().any(|s| s == "sig-gem-a"))),
            "missing Gemini thought_signature on tool_call: {turn1}"
        );

        let turn2 = execute_llm(
            &ExecCtx::empty(),
            json!({}),
            json!({
                "model": model_cfg,
                "messages": [
                    {"role": "user", "text": "Read /a"},
                    turn1["message"].clone(),
                    {
                        "role": "tool",
                        "call_id": "call_a",
                        "fn_name": "read_file",
                        "content": {"ok": true}
                    }
                ],
                "tools": read_file_tool_schema(),
                "stream": false,
                "timeout_ms": 10000
            }),
        )
        .await
        .expect("gemini turn 2");
        let _ = std::fs::remove_file(&secret_file);
        assert_eq!(turn2["text"], "Read complete.");

        let req2 = server.await.unwrap();
        let contents = req2["contents"].as_array().expect("Gemini contents");
        let model_parts = contents
            .iter()
            .find(|c| c["role"] == "model")
            .expect("model turn")["parts"]
            .as_array()
            .expect("model parts");
        let fc_part = model_parts
            .iter()
            .find(|p| p.get("functionCall").is_some())
            .expect("functionCall part");
        assert_eq!(
            fc_part["thoughtSignature"], "sig-gem-a",
            "expected preserved Gemini thoughtSignature: {req2}"
        );
        let fr_part = contents
            .iter()
            .filter(|c| c["role"] == "user")
            .flat_map(|c| c["parts"].as_array().into_iter().flatten())
            .find(|p| p.get("functionResponse").is_some())
            .expect("functionResponse part");
        assert_eq!(fr_part["functionResponse"]["name"], "read_file");
    }

    #[tokio::test]
    async fn resolve_blob_attachments_reads_from_exec_ctx_blob_scope() {
        let store = std::sync::Arc::new(crate::store::SqliteStore::open(":memory:").unwrap());
        store
            .insert_new_instance(&crate::store::InstanceSnapshot {
                machine: "m1".to_owned(),
                id: "i1".to_owned(),
                status: crate::store::InstanceStatus::Waiting,
                done: false,
                active_states: vec!["idle".to_owned()],
                history: std::collections::HashMap::new(),
                deep_history: std::collections::HashMap::new(),
                pending_timers: Vec::new(),
                pending_raises: Vec::new(),
                next_wake_at_epoch_ms: None,
                context: Value::Null,
                output: Value::Null,
                error: None,
                created_at_ms: 100,
                updated_at_ms: 100,
            })
            .unwrap();
        let blobs = std::sync::Arc::new(crate::blob_store::ObjectBlobStore::in_memory(store));
        let png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";
        let blob_ref = blobs
            .put("m1", "i1", "shot.png", Some("image/png"), png)
            .await
            .unwrap();
        let exec = ExecCtx::new(None, None).with_blob_scope(Some(crate::exec_ctx::BlobRuntimeScope {
            store: blobs,
            machine_id: "m1".to_owned(),
            instance_id: "i1".to_owned(),
        }));
        let raw = json!({
            "role": "user",
            "text": "look",
            "attachments": [{ "blob_id": blob_ref.blob_id }],
        });
        let resolved = resolve_blob_attachments_in_message(&exec, &raw).await.unwrap();
        let msg = parse_chat_message(&resolved).unwrap();
        assert_eq!(msg.content.len(), 2);
        assert!(resolved["attachments"][0].get("blob_id").is_none());
        assert_eq!(resolved["attachments"][0]["mime"], "image/png");
        assert_eq!(resolved["attachments"][0]["name"], "shot.png");
    }

    #[tokio::test]
    async fn gateway_routes_providers_maps_fireworks_to_openai_sets_headers_and_scrubs_token() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let mut captured = Vec::new();
            for idx in 0..3 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 32768];
                let n = sock.read(&mut buf).await.unwrap();
                let raw_req = String::from_utf8_lossy(&buf[..n]).into_owned();
                captured.push(raw_req);

                if idx < 2 {
                    let sse_body = concat!(
                        "data: {\"id\":\"cmpl-fw\",\"model\":\"accounts/fireworks/models/qwen3p8-max\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"hello st_sp_secret_gateway_tok\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":4,\"total_tokens\":14}}\n\n",
                        "data: [DONE]\n\n"
                    );
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse_body}",
                        sse_body.len()
                    );
                    sock.write_all(resp.as_bytes()).await.unwrap();
                } else {
                    let err_body = "{\"error\":{\"message\":\"rejected token st_sp_secret_gateway_tok\"}}";
                    let resp = format!(
                        "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{err_body}",
                        err_body.len()
                    );
                    sock.write_all(resp.as_bytes()).await.unwrap();
                }
                let _ = sock.shutdown().await;
            }
            captured
        });

        let hub = crate::trace::TraceHub::with_instance_context(
            "triage_machine",
            Some("inst-run-99".to_owned()),
            0,
            std::collections::HashMap::new(),
            64,
        );
        let meta = crate::exec_ctx::InvokeMeta {
            invoke_id: "inv-1".to_owned(),
            state: "classify".to_owned(),
            src: "llm".to_owned(),
            ordinal: 0,
            branch_name: None,
        };
        let exec = ExecCtx::new(Some(std::sync::Arc::clone(&hub)), Some(meta));
        let gw = GatewayEnvConfig {
            base_url: Some(format!("http://{addr}/gw/")),
            token: Some(SecretString::from("st_sp_secret_gateway_tok".to_owned())),
        };

        let out1 = execute_llm_with_gateway(
            &exec,
            json!({}),
            json!({
                "model": "fireworks-ai/qwen3p8-max",
                "prompt": "Ping",
                "stream": true,
                "timeout_ms": 10000
            }),
            gw.clone(),
        )
        .await
        .expect("fireworks gateway call 1");
        assert_eq!(out1["provider"], "fireworks-ai");
        assert_eq!(out1["model"], "accounts/fireworks/models/qwen3p8-max");
        assert!(
            !out1["text"].as_str().unwrap_or("").contains("st_sp_secret_gateway_tok"),
            "token must be scrubbed from Ok output: {out1}"
        );
        assert!(
            out1["text"]
                .as_str()
                .unwrap_or("")
                .contains("<secret:STARNESS_AI_GATEWAY_TOKEN>")
        );
        assert!(out1["usage"]["cost_usd"].as_f64().unwrap_or(0.0) > 0.0);

        let _ = execute_llm_with_gateway(
            &exec,
            json!({}),
            json!({
                "model": "anthropic/claude-haiku-4-5",
                "prompt": "Ping",
                "stream": true,
                "timeout_ms": 10000
            }),
            gw.clone(),
        )
        .await;

        let err_res = execute_llm_with_gateway(
            &exec,
            json!({}),
            json!({
                "model": "fireworks::accounts/fireworks/models/qwen3p8-max",
                "prompt": "Ping",
                "stream": false,
                "timeout_ms": 10000
            }),
            gw,
        )
        .await
        .expect_err("401 must error");
        let err_text = format!("{err_res:#}");
        assert!(
            !err_text.contains("st_sp_secret_gateway_tok"),
            "gateway token leaked in Err: {err_text}"
        );
        assert!(
            exec.scrub_text("leaked st_sp_secret_gateway_tok")
                .contains("<secret:STARNESS_AI_GATEWAY_TOKEN>")
        );
        for rec in hub.history() {
            let line = rec.to_json_line();
            assert!(
                !line.contains("st_sp_secret_gateway_tok"),
                "gateway token leaked in TraceHub record: {line}"
            );
        }

        let captured = server.await.unwrap();
        let req_fw = &captured[0];
        let req_fw_lower = req_fw.to_ascii_lowercase();
        assert!(
            req_fw.starts_with("POST /gw/llm/fireworks-ai/chat/completions "),
            "unexpected fireworks path:\n{req_fw}"
        );
        assert!(req_fw_lower.contains("authorization: bearer st_sp_secret_gateway_tok"));
        assert!(req_fw_lower.contains("x-starness-machine: triage_machine"));
        assert!(req_fw_lower.contains("x-starness-run-id: inst-run-99"));
        assert!(req_fw_lower.contains("x-starness-state: classify"));
        let (_, fw_body_str) = req_fw.split_once("\r\n\r\n").unwrap();
        let fw_body: Value = serde_json::from_str(fw_body_str).unwrap();
        assert_eq!(fw_body["model"], "accounts/fireworks/models/qwen3p8-max");
        assert_eq!(fw_body["stream_options"]["include_usage"], true);
        assert!(
            fw_body.get("max_tokens").is_none(),
            "OpenAI adapter mapping must not inject Fireworks 512k max_tokens: {fw_body}"
        );

        let req_anth = &captured[1];
        let req_anth_lower = req_anth.to_ascii_lowercase();
        assert!(
            req_anth.starts_with("POST /gw/llm/anthropic/messages "),
            "unexpected anthropic path:\n{req_anth}"
        );
        assert!(req_anth_lower.contains("x-api-key: st_sp_secret_gateway_tok"));
        assert!(req_anth_lower.contains("x-starness-machine: triage_machine"));
        assert!(req_anth_lower.contains("x-starness-run-id: inst-run-99"));
        assert!(req_anth_lower.contains("x-starness-state: classify"));
    }

    #[tokio::test]
    async fn crusoe_and_mistral_route_through_gateway_with_expected_adapters() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let mut captured = Vec::new();
            for _ in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 32768];
                let n = sock.read(&mut buf).await.unwrap();
                let req_str = String::from_utf8_lossy(&buf[..n]).into_owned();
                captured.push(req_str);

                let sse = concat!(
                    "data: {\"id\":\"cmpl-1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"ok\"},\"finish_reason\":null}]}\n\n",
                    "data: {\"id\":\"cmpl-1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":2,\"total_tokens\":12}}\n\n",
                    "data: [DONE]\n\n"
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                    sse.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
                let _ = sock.shutdown().await;
            }
            captured
        });

        let hub = crate::trace::TraceHub::with_instance_context(
            "open_weight_flow",
            Some("run-ow-7".to_owned()),
            0,
            std::collections::HashMap::new(),
            64,
        );
        let meta = crate::exec_ctx::InvokeMeta {
            invoke_id: "inv-ow-1".to_owned(),
            state: "generate".to_owned(),
            src: "llm".to_owned(),
            ordinal: 0,
            branch_name: None,
        };
        let exec = ExecCtx::new(Some(hub), Some(meta));
        let gw = GatewayEnvConfig {
            base_url: Some(format!("http://{addr}/gw")),
            token: Some(SecretString::from("st_sp_ow_token".to_owned())),
        };

        let out_crusoe = execute_llm_with_gateway(
            &exec,
            json!({}),
            json!({
                "model": "crusoe::meta-llama/Llama-3.3-70B-Instruct",
                "prompt": "Ping",
                "stream": true,
                "timeout_ms": 10000
            }),
            gw.clone(),
        )
        .await
        .expect("crusoe gateway call");
        assert_eq!(out_crusoe["provider"], "crusoe");
        assert_eq!(out_crusoe["model"], "meta-llama/Llama-3.3-70B-Instruct");

        let out_mistral = execute_llm_with_gateway(
            &exec,
            json!({}),
            json!({
                "model": "mistral::codestral-latest",
                "prompt": "Ping",
                "stream": true,
                "timeout_ms": 10000
            }),
            gw,
        )
        .await
        .expect("mistral gateway call");
        assert_eq!(out_mistral["provider"], "mistral");
        assert_eq!(out_mistral["model"], "codestral-latest");

        let captured = server.await.unwrap();
        let req_crusoe = &captured[0];
        let req_crusoe_lower = req_crusoe.to_ascii_lowercase();
        assert!(
            req_crusoe.starts_with("POST /gw/llm/crusoe/chat/completions "),
            "unexpected crusoe path:\n{req_crusoe}"
        );
        assert!(req_crusoe_lower.contains("authorization: bearer st_sp_ow_token"));
        assert!(req_crusoe_lower.contains("x-starness-machine: open_weight_flow"));
        assert!(req_crusoe_lower.contains("x-starness-run-id: run-ow-7"));
        assert!(req_crusoe_lower.contains("x-starness-state: generate"));
        let (_, crusoe_body_str) = req_crusoe.split_once("\r\n\r\n").unwrap();
        let crusoe_body: Value = serde_json::from_str(crusoe_body_str).unwrap();
        assert_eq!(crusoe_body["model"], "meta-llama/Llama-3.3-70B-Instruct");
        assert_eq!(crusoe_body["stream_options"]["include_usage"], true);

        let req_mistral = &captured[1];
        let req_mistral_lower = req_mistral.to_ascii_lowercase();
        assert!(
            req_mistral.starts_with("POST /gw/llm/mistral/chat/completions "),
            "unexpected mistral path:\n{req_mistral}"
        );
        assert!(req_mistral_lower.contains("authorization: bearer st_sp_ow_token"));
        assert!(req_mistral_lower.contains("x-starness-machine: open_weight_flow"));
    }

    #[tokio::test]
    async fn explicit_endpoint_bypasses_ai_gateway_url() {
        let gw_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gw_addr = gw_listener.local_addr().unwrap();
        let custom_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let custom_addr = custom_listener.local_addr().unwrap();

        let custom_srv = tokio::spawn(async move {
            let (mut sock, _) = custom_listener.accept().await.unwrap();
            let mut buf = vec![0u8; 16384];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).into_owned();
            let body = json!({
                "id": "cmpl-custom",
                "model": "gpt-4o-mini",
                "choices": [{"index": 0, "message": {"role": "assistant", "content": "direct"}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 5, "completion_tokens": 1, "total_tokens": 6}
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
            let _ = sock.shutdown().await;
            req
        });

        let gw = GatewayEnvConfig {
            base_url: Some(format!("http://{gw_addr}")),
            token: Some(SecretString::from("st_sp_should_not_be_used".to_owned())),
        };
        let out = execute_llm_with_gateway(
            &ExecCtx::empty(),
            json!({}),
            json!({
                "model": {
                    "model": "openai::gpt-4o-mini",
                    "endpoint": format!("http://{custom_addr}/custom/v1")
                },
                "prompt": "Hi",
                "stream": false,
                "timeout_ms": 5000
            }),
            gw,
        )
        .await
        .expect("custom endpoint call");
        assert_eq!(out["text"], "direct");
        let req = custom_srv.await.unwrap();
        assert!(req.starts_with("POST /custom/v1/chat/completions "));
        assert!(!req.contains("st_sp_should_not_be_used"));
    }

    #[tokio::test]
    async fn gateway_provider_parity_never_falls_back_to_ollama() {
        let client = shared_genai_client().unwrap();
        let cases = [
            (
                "fireworks-ai::accounts/fireworks/models/deepseek-v3p1",
                AdapterKind::OpenAI,
                "fireworks-ai",
            ),
            ("crusoe::meta-llama/Llama-3.3-70B-Instruct", AdapterKind::OpenAI, "crusoe"),
            (
                "cloudflare-workers-ai::@cf/meta/llama-3.3-70b-instruct-fp8-fast",
                AdapterKind::OpenAI,
                "cloudflare-workers-ai",
            ),
            (
                "workers-ai::@cf/meta/llama-3.3-70b-instruct-fp8-fast",
                AdapterKind::OpenAI,
                "cloudflare-workers-ai",
            ),
            (
                "@cf/meta/llama-3.3-70b-instruct-fp8-fast",
                AdapterKind::OpenAI,
                "cloudflare-workers-ai",
            ),
            ("anthropic::claude-sonnet-4-5", AdapterKind::Anthropic, "anthropic"),
            ("openai::gpt-4o-mini", AdapterKind::OpenAI, "openai"),
            ("google-ai-studio::gemini-2.5-flash", AdapterKind::Gemini, "gemini"),
            ("mistral::mistral-small-latest", AdapterKind::Mistral, "mistral"),
            ("xai::grok-3-mini", AdapterKind::Xai, "xai"),
        ];

        for (model, expected_adapter, expected_slug) in cases {
            let normalized = normalize_llm_model_target(model);
            let mut target = client
                .resolve_service_target(normalized.genai_arg.as_str())
                .await
                .unwrap_or_else(|e| panic!("failed resolving `{model}`: {e}"));
            if let Some((spec, canonical_model)) = &normalized.endpoint_override
                && let Some(kind) = spec.adapter_override
            {
                target.model = ModelIden::new(kind, canonical_model.as_str());
            }
            let slug = normalized
                .explicit_gateway_slug
                .clone()
                .unwrap_or_else(|| gateway_slug_for_adapter(target.model.adapter_kind));
            assert_ne!(
                target.model.adapter_kind,
                AdapterKind::Ollama,
                "model `{model}` must not fall back to unauthenticated Ollama"
            );
            assert_eq!(
                target.model.adapter_kind, expected_adapter,
                "unexpected adapter for `{model}`"
            );
            assert_eq!(slug, expected_slug, "unexpected gateway slug for `{model}`");
        }
    }

    #[tokio::test]
    async fn cloudflare_workers_ai_sends_bearer_token_over_gateway() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let body = r#"{"id":"cmpl-cf","object":"chat.completion","created":1,"model":"@cf/meta/llama-3.3-70b-instruct-fp8-fast","choices":[{"index":0,"message":{"role":"assistant","content":"cf-ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
            let _ = sock.shutdown().await;
            req
        });

        let gw = GatewayEnvConfig {
            base_url: Some(format!("http://{addr}")),
            token: Some(SecretString::from("st_sp_cf_test_token".to_owned())),
        };
        let out = execute_llm_with_gateway(
            &ExecCtx::empty(),
            json!({}),
            json!({
                "model": "cloudflare-workers-ai::@cf/meta/llama-3.3-70b-instruct-fp8-fast",
                "prompt": "Hi",
                "stream": false,
                "timeout_ms": 5000
            }),
            gw,
        )
        .await
        .expect("cloudflare workers ai gateway call");
        assert_eq!(out["text"], "cf-ok");
        let req = server.await.unwrap();
        assert!(
            req.starts_with("POST /llm/cloudflare-workers-ai/chat/completions "),
            "unexpected request line: {req}"
        );
        assert!(
            req.to_ascii_lowercase()
                .contains("authorization: bearer st_sp_cf_test_token"),
            "missing Bearer token in request: {req}"
        );
    }

    #[tokio::test]
    async fn pre_response_drop_retries_and_succeeds_but_http_500_does_not_retry() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        // 1. Drop first connection before response headers, succeed on second attempt.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_bg = Arc::clone(&attempts);
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let n_attempt = attempts_bg.fetch_add(1, Ordering::SeqCst);
                let mut buf = vec![0u8; 4096];
                let _ = sock.read(&mut buf).await;
                if n_attempt == 0 {
                    // Simulate stale keepalive / abrupt pre-response disconnect.
                    drop(sock);
                    continue;
                }
                let body = r#"{"id":"cmpl-retry","object":"chat.completion","created":1,"model":"gpt-4o-mini","choices":[{"index":0,"message":{"role":"assistant","content":"recovered"},"finish_reason":"stop"}],"usage":{"prompt_tokens":2,"completion_tokens":1,"total_tokens":3}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
                let _ = sock.shutdown().await;
            }
        });

        let gw = GatewayEnvConfig {
            base_url: Some(format!("http://{addr}")),
            token: Some(SecretString::from("st_sp_retry_tok".to_owned())),
        };
        let out = execute_llm_with_gateway(
            &ExecCtx::empty(),
            json!({}),
            json!({
                "model": "openai::gpt-4o-mini",
                "prompt": "Hi",
                "stream": false,
                "timeout_ms": 5000
            }),
            gw,
        )
        .await
        .expect("should recover after pre-response drop");
        assert_eq!(out["text"], "recovered");
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        server.await.unwrap();

        // 2. HTTP 500 must NOT retry (prevents double-billing).
        let listener_500 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_500 = listener_500.local_addr().unwrap();
        let attempts_500 = Arc::new(AtomicUsize::new(0));
        let attempts_500_bg = Arc::clone(&attempts_500);
        let server_500 = tokio::spawn(async move {
            let (mut sock, _) = listener_500.accept().await.unwrap();
            attempts_500_bg.fetch_add(1, Ordering::SeqCst);
            let mut buf = vec![0u8; 4096];
            let _ = sock.read(&mut buf).await;
            let body = r#"{"error":{"message":"upstream failure"}}"#;
            let resp = format!(
                "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
            let _ = sock.shutdown().await;
        });

        let gw_500 = GatewayEnvConfig {
            base_url: Some(format!("http://{addr_500}")),
            token: Some(SecretString::from("st_sp_retry_tok".to_owned())),
        };
        let err = execute_llm_with_gateway(
            &ExecCtx::empty(),
            json!({}),
            json!({
                "model": "openai::gpt-4o-mini",
                "prompt": "Hi",
                "stream": false,
                "timeout_ms": 5000
            }),
            gw_500,
        )
        .await
        .expect_err("HTTP 500 must fail without retrying");
        assert!(err.to_string().contains("500"));
        assert_eq!(attempts_500.load(Ordering::SeqCst), 1);
        server_500.await.unwrap();
    }
}

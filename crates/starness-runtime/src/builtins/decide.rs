//! Built-in `@starness/decide` runtime driver powered by `decision-rs`.
//!
//! Executes structured `noul`, `choice`, and `score` decision schemas across TypeSafe System One
//! (`jev`), Google Gemini Decisions, OpenAI Decisions, OpenRouter Jev, Cloudflare Clef, and
//! custom/self-hosted HTTP endpoints, with `@starness/secrets` resolution and trace redaction.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{Context, bail};
use base64::Engine as _;
use decision_rs::{
    Answer, Auth, Client, CloudflareAccountId, Distribution, Endpoint, HttpClient, Image,
    ImageDetail, Input, Model, ModelId, Provider, Questions, Settings,
};
use indexmap::IndexMap;
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Map, Value, json};

use crate::builtins::llm::{
    GatewayEnvConfig, PRE_RESPONSE_RETRY_DELAYS_MS, build_gateway_attribution_headers,
    format_error_chain, is_hosted_sprite_mode, is_retryable_pre_response_reqwest_error,
};
use crate::builtins::secrets::{
    SecretScrubber, resolve_optional_secret_value, resolve_secrets_in_value,
};
use crate::pricing::{
    DecisionModelCheck, DriverFamily, PricingService, parse_billing_mode_value,
    parse_model_pricing_value,
};
use crate::exec_ctx::ExecCtx;
use crate::trace::ProgressKind;
use crate::usage::UsageSample;
use starness_ir::TokenUsage;

fn shared_decision_http() -> anyhow::Result<&'static HttpClient> {
    static POOL: OnceLock<Result<HttpClient, String>> = OnceLock::new();
    match POOL.get_or_init(|| {
        let res = if is_hosted_sprite_mode() {
            HttpClient::with_pool(std::time::Duration::from_secs(1), 1)
        } else {
            HttpClient::new()
        };
        res.map_err(|e| e.to_string())
    }) {
        Ok(pool) => Ok(pool),
        Err(msg) => bail!("failed initializing decision-rs HTTP pool: {msg}"),
    }
}

pub(crate) struct QuestionMeta {
    pub(crate) kind: String,
    pub(crate) threshold: f64,
    pub(crate) optional: bool,
    pub(crate) levels: Vec<String>,
}

/// Executes an `invoke_decision(...)` specification from `@starness/decide`.
pub async fn execute_decision(
    exec: &ExecCtx,
    _ctx: Value,
    input: Value,
) -> anyhow::Result<Value> {
    execute_decision_with_gateway(exec, _ctx, input, GatewayEnvConfig::from_process_env()).await
}

async fn execute_decision_with_gateway(
    exec: &ExecCtx,
    _ctx: Value,
    input: Value,
    gateway: GatewayEnvConfig,
) -> anyhow::Result<Value> {
    let mut scrubber = SecretScrubber::with_exec(exec);
    let res = execute_decision_inner(exec, &input, &gateway, &mut scrubber).await;
    scrubber.scrub_outcome(res)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DecisionProviderKind {
    TypeSafe,
    Gemini,
    OpenAi,
    OpenRouter,
    Cloudflare,
}

impl DecisionProviderKind {
    fn parse(raw: &str) -> anyhow::Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "typesafe" | "jev" => Ok(Self::TypeSafe),
            "gemini" | "google" => Ok(Self::Gemini),
            "openai" => Ok(Self::OpenAi),
            "openrouter" => Ok(Self::OpenRouter),
            "cloudflare" => Ok(Self::Cloudflare),
            other => bail!("unsupported decision provider `{other}`"),
        }
    }

    fn gateway_slug(self) -> &'static str {
        match self {
            Self::TypeSafe => "typesafe",
            Self::Gemini => "gemini",
            Self::OpenAi => "openai",
            Self::OpenRouter => "openrouter",
            Self::Cloudflare => "cloudflare",
        }
    }

    fn api_key_env(self) -> &'static str {
        match self {
            Self::TypeSafe => "TYPESAFE_API_KEY",
            Self::Gemini => "GEMINI_API_KEY",
            Self::OpenAi => "OPENAI_API_KEY",
            Self::OpenRouter => "OPENROUTER_API_KEY",
            Self::Cloudflare => "CLOUDFLARE_API_TOKEN",
        }
    }

    fn api_hint(self) -> &'static str {
        match self {
            Self::TypeSafe => "TypeSafe System One Decisions API",
            Self::Gemini => "Google Gemini Decisions API",
            Self::OpenAi => "OpenAI Decisions API (/v1/decisions)",
            Self::OpenRouter => "OpenRouter Decisions API",
            Self::Cloudflare => "Cloudflare Decisions API",
        }
    }

    fn decision_rs_provider(self) -> Provider {
        match self {
            Self::TypeSafe => Provider::TypeSafe,
            Self::Gemini => Provider::Gemini,
            Self::OpenAi => Provider::OpenAi,
            Self::OpenRouter => Provider::OpenRouter,
            Self::Cloudflare => Provider::Cloudflare,
        }
    }

    fn custom_endpoint(self, endpoint_url: &str) -> anyhow::Result<Endpoint> {
        let ep = match self {
            Self::TypeSafe => Endpoint::system_one(endpoint_url),
            Self::Gemini => Endpoint::gemini_decisions(endpoint_url),
            Self::OpenAi => Endpoint::openai_decisions(endpoint_url),
            Self::OpenRouter => Endpoint::jev_decisions(endpoint_url),
            Self::Cloudflare => Endpoint::clef_system_one(endpoint_url),
        };
        ep.with_context(|| format!("invalid custom decision endpoint `{endpoint_url}`"))
    }
}

/// Drop guard aborting the ephemeral loopback header-injection proxy and all of its active
/// connection tasks once a single `decision-rs` call completes.
struct GatewayHeaderProxyGuard {
    handle: tokio::task::JoinHandle<()>,
    conns: Arc<Mutex<tokio::task::JoinSet<()>>>,
}

impl Drop for GatewayHeaderProxyGuard {
    fn drop(&mut self) {
        self.handle.abort();
        self.conns
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .abort_all();
    }
}

/// Spins up a single-call loopback HTTP/1.1 forwarder that relays `decision-rs` POST requests to
/// `upstream_url` while attaching `X-Starness-*` attribution headers.
///
/// `decision-rs` 0.7.0 does not expose a custom-header hook on `Client` or `HttpClient`, yet
/// validates loopback HTTP endpoints cleanly. Using a tiny loopback forwarder preserves 100% of
/// `decision-rs` wire encoding, decoding, and retry logic across `typesafe`, `gemini`,
/// `openrouter`, and `cloudflare` without duplicating protocol codecs.
async fn spawn_gateway_header_proxy(
    http: reqwest::Client,
    upstream_url: String,
    extra_headers: Vec<(&'static str, String)>,
    timeout_ms: u64,
) -> anyhow::Result<(String, GatewayHeaderProxyGuard)> {
    use http_body_util::{BodyExt, Full};
    use hyper::body::{Bytes, Incoming};
    use hyper::server::conn::http1;
    use hyper_util::rt::TokioIo;
    use hyper_util::service::TowerToHyperService;
    use std::convert::Infallible;
    use std::time::Duration;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .context("failed binding local decision gateway header proxy")?;
    let local_addr = listener.local_addr()?;
    let proxy_url = format!("http://{local_addr}/decide");

    let upstream = Arc::new(upstream_url);
    let headers = Arc::new(extra_headers);
    let conns = Arc::new(Mutex::new(tokio::task::JoinSet::new()));
    let conns_bg = Arc::clone(&conns);
    let handle = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let _ = stream.set_nodelay(true);
            let http = http.clone();
            let upstream = Arc::clone(&upstream);
            let headers = Arc::clone(&headers);
            let mut set = conns_bg
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            while set.try_join_next().is_some() {}
            set.spawn(async move {
                let io = TokioIo::new(stream);
                let svc = tower::service_fn(move |req: http::Request<Incoming>| {
                    let http = http.clone();
                    let upstream = Arc::clone(&upstream);
                    let headers = Arc::clone(&headers);
                    async move {
                        let (parts, body) = req.into_parts();
                        let Ok(collected) = body.collect().await else {
                            let resp = http::Response::builder()
                                .status(http::StatusCode::BAD_REQUEST)
                                .body(Full::new(Bytes::new()))
                                .unwrap();
                            return Ok::<_, Infallible>(resp);
                        };
                        let req_bytes = collected.to_bytes();
                        let mut attempt = 0usize;
                        let send_res = loop {
                            let mut out_req = http
                                .request(parts.method.clone(), upstream.as_str())
                                .timeout(Duration::from_millis(timeout_ms))
                                .body(req_bytes.clone());
                            for (name, val) in &parts.headers {
                                if name == http::header::HOST
                                    || name == http::header::CONTENT_LENGTH
                                {
                                    continue;
                                }
                                out_req = out_req.header(name, val);
                            }
                            for (k, v) in headers.iter() {
                                out_req = out_req.header(*k, v.as_str());
                            }
                            match out_req.send().await {
                                Ok(resp) => break Ok(resp),
                                Err(err)
                                    if is_retryable_pre_response_reqwest_error(&err)
                                        && attempt < PRE_RESPONSE_RETRY_DELAYS_MS.len() =>
                                {
                                    let delay_ms = PRE_RESPONSE_RETRY_DELAYS_MS[attempt];
                                    attempt += 1;
                                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                                }
                                Err(err) => break Err(err),
                            }
                        };
                        match send_res {
                            Ok(up_resp) => {
                                let status = up_resp.status();
                                let up_headers = up_resp.headers().clone();
                                let up_bytes = up_resp.bytes().await.unwrap_or_default();
                                let mut builder = http::Response::builder().status(status);
                                for (name, val) in &up_headers {
                                    if name == http::header::TRANSFER_ENCODING
                                        || name == http::header::CONNECTION
                                    {
                                        continue;
                                    }
                                    builder = builder.header(name, val);
                                }
                                let resp = builder
                                    .body(Full::new(up_bytes))
                                    .unwrap_or_else(|_| http::Response::new(Full::new(Bytes::new())));
                                Ok(resp)
                            }
                            Err(err) => {
                                let body = format!(
                                    "decision gateway forwarder error: {}",
                                    format_error_chain(&err)
                                );
                                let resp = http::Response::builder()
                                    .status(http::StatusCode::BAD_GATEWAY)
                                    .body(Full::new(Bytes::from(body)))
                                    .unwrap();
                                Ok(resp)
                            }
                        }
                    }
                });
                let _ = http1::Builder::new()
                    .keep_alive(false)
                    .serve_connection(io, TowerToHyperService::new(svc))
                    .await;
            });
        }
    });

    Ok((proxy_url, GatewayHeaderProxyGuard { handle, conns }))
}

async fn execute_decision_inner(
    exec: &ExecCtx,
    input: &Value,
    gateway: &GatewayEnvConfig,
    scrubber: &mut SecretScrubber,
) -> anyhow::Result<Value> {
    let obj = input
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("`@starness/decide` input must be an object"))?;

    exec.check_budget_before_invoke()?;

    let provider_obj = obj
        .get("provider")
        .and_then(Value::as_object)
        .ok_or_else(|| anyhow::anyhow!("`invoke_decision` missing `provider` record"))?;

    let provider_str = provider_obj
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("typesafe");
    let provider_kind = DecisionProviderKind::parse(provider_str)?;
    let model_str = provider_obj
        .get("model")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| anyhow::anyhow!("DecisionProvider missing `model`"))?;

    let endpoint_opt = provider_obj
        .get("endpoint")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if endpoint_opt.is_none()
        && let DecisionModelCheck::KnownNonDecision {
            detected_type,
            supported_examples,
        } = PricingService::global().check_decision_model(provider_str, model_str)
    {
        let api_hint = provider_kind.api_hint();
        if supported_examples.is_empty() {
            bail!(
                "model `{model_str}` ({detected_type}) does not support {api_hint} (pass a custom `endpoint` to override)"
            );
        }
        let supported_list = supported_examples
            .iter()
            .map(|m| format!("'{m}'"))
            .collect::<Vec<_>>()
            .join(", ");
        bail!(
            "model `{model_str}` ({detected_type}) does not support {api_hint}; supported: [{supported_list}] (pass a custom `endpoint` to override)"
        );
    }

    let explicit_api_key =
        resolve_optional_secret_value(provider_obj.get("api_key"), "api_key", scrubber)?;
    let explicit_account_id =
        resolve_optional_secret_value(provider_obj.get("account_id"), "account_id", scrubber)?;

    let gateway_endpoint_owned =
        gateway.endpoint_url(endpoint_opt, "decide", provider_kind.gateway_slug());
    let using_gateway = gateway_endpoint_owned.is_some();

    let default_env_var = provider_kind.api_key_env();
    let effective_api_key = if let Some(key) = explicit_api_key {
        Some(key)
    } else if endpoint_opt.is_some() {
        None
    } else if let Some(env_key) = resolve_env_secret(default_env_var, scrubber) {
        Some(env_key)
    } else if using_gateway {
        gateway.fallback_token(scrubber)
    } else {
        None
    };

    if endpoint_opt.is_none() && effective_api_key.is_none() {
        if using_gateway {
            bail!(
                "missing API key for decision provider `{provider_str}`: set `{default_env_var}` or `{}`",
                crate::builtins::llm::AI_GATEWAY_TOKEN_ENV,
            );
        }
        bail!(
            "missing API key for decision provider `{provider_str}`: set `{default_env_var}` or pass `api_key = secret(\"{default_env_var}\")`"
        );
    }

    let resolved_account_id = if let Some(acct) = explicit_account_id {
        Some(acct)
    } else if endpoint_opt.is_none() && provider_kind == DecisionProviderKind::Cloudflare {
        resolve_env_secret("CLOUDFLARE_ACCOUNT_ID", scrubber)
    } else {
        None
    };

    let has_api_key = effective_api_key.is_some();

    let timeout_ms = obj
        .get("timeout_ms")
        .and_then(Value::as_u64)
        .unwrap_or(15_000);
    if !(1..=120_000).contains(&timeout_ms) {
        bail!("`invoke_decision` `timeout_ms` must be in 1..=120000, got {timeout_ms}");
    }

    let mut settings = Settings::default();
    settings.timeout_ms = timeout_ms;
    let pool = shared_decision_http()?.clone();

    let attribution_headers = if using_gateway {
        build_gateway_attribution_headers(exec)
    } else {
        Vec::new()
    };

    let effective_endpoint = endpoint_opt.or(gateway_endpoint_owned.as_deref());

    let mut _header_proxy_guard: Option<GatewayHeaderProxyGuard> = None;
    let client_endpoint_owned: Option<String> = if provider_kind != DecisionProviderKind::OpenAi
        && using_gateway
        && !attribution_headers.is_empty()
    {
        if let Some(upstream_url) = effective_endpoint {
            let (proxy_url, guard) = spawn_gateway_header_proxy(
                pool.as_reqwest().clone(),
                upstream_url.to_owned(),
                attribution_headers.clone(),
                timeout_ms,
            )
            .await?;
            _header_proxy_guard = Some(guard);
            Some(proxy_url)
        } else {
            None
        }
    } else {
        None
    };
    let client_endpoint = client_endpoint_owned.as_deref().or(effective_endpoint);

    let openai_key_clone = effective_api_key.clone();
    let client = build_decision_client(
        provider_kind,
        provider_str,
        model_str,
        client_endpoint,
        effective_api_key,
        resolved_account_id,
        pool,
        settings,
    )?;

    let raw_evidence = obj
        .get("evidence")
        .ok_or_else(|| anyhow::anyhow!("`invoke_decision` missing `evidence`"))?;
    let mut decision_input = build_evidence_input(raw_evidence, scrubber)?;

    if let Some(images_val) = obj.get("images").filter(|v| !v.is_null()) {
        let images_arr = images_val
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("`invoke_decision` `images` must be a list"))?;
        let parsed_images = parse_decision_images(images_arr)?;
        if !parsed_images.is_empty() {
            decision_input = decision_input
                .with_images(parsed_images)
                .context("failed attaching images to decision evidence")?;
        }
    }

    let questions_obj = obj
        .get("questions")
        .and_then(Value::as_object)
        .ok_or_else(|| anyhow::anyhow!("`invoke_decision` missing `questions` dict"))?;
    if questions_obj.is_empty() {
        bail!("`invoke_decision` `questions` must contain at least one question");
    }

    let (questions_schema, metas) = build_questions_schema(questions_obj)?;

    exec.report_progress(
        ProgressKind::Log,
        format!(
            "decision `{provider_str}` (`{model_str}`) asking {} question(s)",
            questions_schema.len()
        ),
    );

    if provider_kind == DecisionProviderKind::OpenAi {
        // Note: `starlark` enables `serde_json/arbitrary_precision`, which triggers serde#505 on
        // `#[serde(flatten)]` inside `decision-rs`'s OpenAI `NamedAnswer` decoder. We validate
        // configuration, inputs, images, and schema with `decision-rs` above, then execute and
        // decode the OpenAI Decisions envelope without `#[serde(flatten)]`.
        return execute_openai_without_flatten(
            exec,
            &client,
            model_str,
            effective_endpoint,
            openai_key_clone.as_ref(),
            &attribution_headers,
            timeout_ms,
            &decision_input,
            questions_obj,
            &metas,
        )
        .await
        .with_context(|| format!("decision call to `{provider_str}` (`{model_str}`) failed"));
    }

    let response = client
        .ask(decision_input, &questions_schema)
        .await
        .with_context(|| format!("decision call to `{provider_str}` (`{model_str}`) failed"))?;

    let mut answers_json = Map::with_capacity(metas.len());
    let mut summary_parts = Vec::with_capacity(metas.len());

    for (q_name, meta) in &metas {
        let ans = response.answers.get(q_name).ok_or_else(|| {
            anyhow::anyhow!("decision response missing expected question `{q_name}`")
        })?;
        match ans {
            Answer::Refusal(_) => {
                if !meta.optional {
                    bail!(
                        "decision question `{q_name}` was refused by `{}` (set `optional = True` on the question to handle refusals in state transitions)",
                        response.meta.wire_model
                    );
                }
                summary_parts.push(format!("{q_name}=refused"));
                answers_json.insert(
                    q_name.clone(),
                    json!({
                        "kind": meta.kind,
                        "refused": true,
                        "threshold": meta.threshold,
                        "value": Value::Null,
                        "selected": Value::Null,
                        "level": Value::Null,
                        "score": Value::Null,
                        "normalized_score": Value::Null,
                        "probability": Value::Null,
                        "probabilities": Value::Null,
                        "confidence": Value::Null,
                    }),
                );
            }
            Answer::Predicate(pred) => {
                let p = pred.probability().get();
                let is_yes = p >= meta.threshold;
                summary_parts.push(format!("{q_name}={is_yes}({p:.2})"));
                answers_json.insert(
                    q_name.clone(),
                    json!({
                        "kind": "noul",
                        "refused": false,
                        "value": is_yes,
                        "threshold": meta.threshold,
                        "probability": p,
                        "probabilities": {
                            "yes": p,
                            "no": (1.0 - p).clamp(0.0, 1.0),
                        },
                        "selected": Value::Null,
                        "level": Value::Null,
                        "score": Value::Null,
                        "normalized_score": Value::Null,
                        "confidence": Value::Null,
                    }),
                );
            }
            Answer::Choice(ch) => {
                let sel = ch.choice().to_owned();
                let sel_prob = ch.probabilities().get(&sel).map(|p| p.get());
                let conf = ch.confidence().map(|c| c.get());
                let probs_val = distribution_to_json(ch.probabilities(), None);
                match sel_prob {
                    Some(p) => summary_parts.push(format!("{q_name}={sel}({p:.2})")),
                    None => summary_parts.push(format!("{q_name}={sel}")),
                }
                answers_json.insert(
                    q_name.clone(),
                    json!({
                        "kind": "choice",
                        "refused": false,
                        "value": sel,
                        "selected": sel,
                        "probability": sel_prob,
                        "probabilities": probs_val,
                        "confidence": conf,
                        "level": Value::Null,
                        "score": Value::Null,
                        "normalized_score": Value::Null,
                    }),
                );
            }
            Answer::Score(sc) => {
                let raw = sc.score();
                let max_idx = meta.levels.len().saturating_sub(1);
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let nearest_idx = (raw.round() as usize).min(max_idx);
                let nearest_level = meta.levels.get(nearest_idx).cloned();
                #[allow(clippy::cast_precision_loss)]
                let denom = max_idx.max(1) as f64;
                let normalized = (raw / denom).clamp(0.0, 1.0);
                let level_prob = sc
                    .probabilities()
                    .get(&nearest_idx.to_string())
                    .map(|p| p.get());
                let conf = sc.confidence().map(|c| c.get());
                let probs_val = distribution_to_json(sc.probabilities(), Some(&meta.levels));
                summary_parts.push(format!(
                    "{q_name}={}:{raw:.2}",
                    nearest_level.as_deref().unwrap_or("?")
                ));
                answers_json.insert(
                    q_name.clone(),
                    json!({
                        "kind": "score",
                        "refused": false,
                        "value": nearest_level,
                        "level": nearest_level,
                        "score": raw,
                        "normalized_score": normalized,
                        "probability": level_prob,
                        "probabilities": probs_val,
                        "confidence": conf,
                        "selected": Value::Null,
                    }),
                );
            }
            _ => bail!("unsupported decision-rs Answer variant for `{q_name}`"),
        }
    }

    exec.report_progress(
        ProgressKind::Log,
        format!(
            "decision `{provider_str}` -> [{}] ({}ms)",
            summary_parts.join(", "),
            response.meta.latency.as_millis()
        ),
    );

    let u = &response.meta.usage;
    let billing = parse_billing_mode_value(provider_obj.get("billing"));
    let pricing_override = parse_model_pricing_value(provider_obj.get("pricing"));
    let token_usage = TokenUsage {
        input_tokens: u.input_tokens,
        output_tokens: u.output_tokens,
        cache_read_tokens: u.cached_tokens,
        cache_write_tokens: u.cache_write_tokens,
        reasoning_tokens: u.reasoning_tokens,
        total_tokens: u.total_tokens,
    }
    .normalized();
    let effective_model = response
        .meta
        .returned_model
        .as_deref()
        .unwrap_or(model_str);
    let resolved = PricingService::global().resolve_cost(
        DriverFamily::Decide,
        provider_str,
        effective_model,
        endpoint_opt,
        has_api_key,
        billing,
        pricing_override,
        u.reported_cost_usd,
        &token_usage,
    );
    exec.report_usage(UsageSample {
        provider: provider_str.to_owned(),
        model: effective_model.to_owned(),
        billing: resolved.effective_billing,
        tokens: token_usage,
        metered_cost_usd: resolved.metered_cost_usd,
        equivalent_cost_usd: resolved.equivalent_cost_usd,
        cost_source: resolved.source,
    })?;

    Ok(json!({
        "provider": provider_str,
        "model": model_str,
        "wire_model": response.meta.wire_model,
        "returned_model": response.meta.returned_model,
        "request_id": response.meta.request_id,
        "response_id": response.meta.response_id,
        "attempts": response.meta.attempts,
        "latency_ms": u64::try_from(response.meta.latency.as_millis()).unwrap_or(u64::MAX),
        "answers": Value::Object(answers_json),
        "usage": {
            "input_tokens": token_usage.input_tokens,
            "output_tokens": token_usage.output_tokens,
            "total_tokens": token_usage.total_tokens,
            "cached_tokens": token_usage.cache_read_tokens,
            "cache_write_tokens": token_usage.cache_write_tokens,
            "reasoning_tokens": token_usage.reasoning_tokens,
            "reported_cost_usd": u.reported_cost_usd,
            "cost_usd": resolved.metered_cost_usd,
            "equivalent_cost_usd": resolved.equivalent_cost_usd,
            "cost_source": resolved.source,
            "billing": resolved.effective_billing,
        },
    }))
}

#[allow(clippy::too_many_arguments)]
fn build_decision_client(
    provider_kind: DecisionProviderKind,
    provider_str: &str,
    model_str: &str,
    endpoint_opt: Option<&str>,
    api_key_opt: Option<SecretString>,
    account_id_opt: Option<SecretString>,
    pool: HttpClient,
    settings: Settings,
) -> anyhow::Result<Client> {
    if let Some(endpoint_url) = endpoint_opt {
        let endpoint = provider_kind.custom_endpoint(endpoint_url)?;

        let auth = match api_key_opt {
            Some(secret) => Auth::ApiKey(secret),
            None => Auth::None,
        };

        // `Client::for_endpoint_with` requires a `Model::Custom(...)` whose identifier is not one
        // of the hosted built-in model aliases. Preserve explicit custom IDs verbatim and prefix
        // built-in defaults (`jev-1.14.0`, `gpt-6-luna`, ...) automatically as `custom/<model>`.
        let parsed = model_str
            .parse::<Model>()
            .with_context(|| format!("invalid decision model `{model_str}`"))?;
        let endpoint_model = match parsed {
            Model::Custom(_) => parsed,
            _ => {
                let adapted = format!("custom/{model_str}");
                let mid = ModelId::try_from(adapted.as_str())
                    .with_context(|| format!("invalid custom endpoint model `{adapted}`"))?;
                Model::Custom(mid)
            }
        };

        return Client::for_endpoint_with(endpoint, auth, endpoint_model, pool, settings)
            .context("failed constructing custom-endpoint decision client");
    }

    let provider = provider_kind.decision_rs_provider();

    let api_key = api_key_opt.ok_or_else(|| {
        anyhow::anyhow!(
            "missing API key for hosted decision provider `{provider_str}`: set `{}`",
            provider_kind.api_key_env()
        )
    })?;
    let parsed_model = model_str
        .parse::<Model>()
        .with_context(|| format!("invalid decision model `{model_str}` for `{provider_str}`"))?;

    let mut builder = Client::builder(provider)
        .api_key(api_key)
        .model(parsed_model)
        .http(pool)
        .settings(settings);

    if provider == Provider::Cloudflare {
        let acct_secret = account_id_opt.ok_or_else(|| {
            anyhow::anyhow!("Cloudflare decisions require `account_id` (`CLOUDFLARE_ACCOUNT_ID`)")
        })?;
        let acct_id: CloudflareAccountId = acct_secret
            .expose_secret()
            .parse()
            .context("invalid Cloudflare account ID")?;
        builder = builder.cloudflare_account(acct_id);
    }

    builder
        .build()
        .with_context(|| format!("failed building `{provider_str}` decision client"))
}

fn resolve_env_secret(env_var: &str, scrubber: &mut SecretScrubber) -> Option<SecretString> {
    let val = std::env::var(env_var).ok()?;
    if val.trim().is_empty() {
        return None;
    }
    let secret = SecretString::from(val);
    scrubber.register(env_var, &secret);
    Some(secret)
}

fn build_evidence_input(raw: &Value, scrubber: &mut SecretScrubber) -> anyhow::Result<Input> {
    if raw.is_null() {
        bail!("`invoke_decision` `evidence` must not be None");
    }
    let resolved = resolve_secrets_in_value(raw, scrubber)?;
    match &resolved {
        Value::String(s) => Input::try_from(s.as_str()).context("invalid string `evidence`"),
        Value::Object(_) | Value::Array(_) => {
            Input::json(&resolved).context("invalid structured JSON `evidence`")
        }
        scalar => Input::try_from(scalar.to_string()).context("invalid scalar `evidence`"),
    }
}

fn parse_decision_images(items: &[Value]) -> anyhow::Result<Vec<Image>> {
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        if let Some(path_str) = item.as_str() {
            let bytes = std::fs::read(path_str)
                .with_context(|| format!("failed reading decision image `{path_str}`"))?;
            let img = Image::try_from(bytes.as_slice())
                .with_context(|| format!("unsupported image format in `{path_str}`"))?;
            out.push(img);
            continue;
        }
        let obj = item.as_object().ok_or_else(|| {
            anyhow::anyhow!("decision image entry must be a file path string or `decision_image(...)` record")
        })?;
        let detail = match obj.get("detail").and_then(Value::as_str).unwrap_or("auto") {
            "auto" => ImageDetail::Auto,
            "low" => ImageDetail::Low,
            "high" => ImageDetail::High,
            other => bail!("unsupported image detail `{other}` (expected `auto`, `low`, or `high`)"),
        };
        let bytes = if let Some(path_str) = obj
            .get("path")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            std::fs::read(path_str)
                .with_context(|| format!("failed reading decision image `{path_str}`"))?
        } else if let Some(b64_raw) = obj
            .get("base64")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            let payload = match b64_raw.split_once(";base64,") {
                Some((_, rest)) => rest.trim(),
                None => b64_raw.trim(),
            };
            base64::engine::general_purpose::STANDARD
                .decode(payload)
                .context("invalid base64 payload in `decision_image`")?
        } else {
            bail!("`decision_image` requires either `path` or `base64`");
        };
        let img = Image::try_from(bytes.as_slice())
            .context("unsupported image format in `decision_image` (expected PNG, JPEG, or WebP)")?
            .with_detail(detail);
        out.push(img);
    }
    Ok(out)
}

pub(crate) fn build_questions_schema(
    questions_obj: &Map<String, Value>,
) -> anyhow::Result<(Questions, IndexMap<String, QuestionMeta>)> {
    let mut builder = Questions::builder();
    let mut metas = IndexMap::with_capacity(questions_obj.len());

    for (q_name, q_val) in questions_obj {
        let q = q_val.as_object().ok_or_else(|| {
            anyhow::anyhow!(
                "question `{q_name}` must be constructed with `noul(...)`, `choice(...)`, or `score(...)`"
            )
        })?;
        let kind = q
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let instructions = q
            .get("instructions")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("question `{q_name}` missing `instructions`"))?;
        let optional = q.get("optional").and_then(Value::as_bool).unwrap_or(false);
        let threshold = q.get("threshold").and_then(Value::as_f64).unwrap_or(0.5);

        match kind.as_str() {
            "noul" => {
                let yes_opt = q.get("yes").and_then(Value::as_str);
                let no_opt = q.get("no").and_then(Value::as_str);
                builder = match (yes_opt, no_opt) {
                    (Some(y), Some(n)) => builder.predicate_with(q_name, instructions, y, n),
                    (None, None) => builder.predicate(q_name, instructions),
                    _ => bail!("noul question `{q_name}` requires both `yes` and `no` when either is set"),
                };
                metas.insert(
                    q_name.clone(),
                    QuestionMeta {
                        kind,
                        threshold,
                        optional,
                        levels: Vec::new(),
                    },
                );
            }
            "choice" => {
                let pairs = unpack_pair_list(q.get("options"), q_name, "options")?;
                builder = builder.choice(q_name, instructions, pairs);
                metas.insert(
                    q_name.clone(),
                    QuestionMeta {
                        kind,
                        threshold,
                        optional,
                        levels: Vec::new(),
                    },
                );
            }
            "score" => {
                let pairs = unpack_pair_list(q.get("levels"), q_name, "levels")?;
                let level_names: Vec<String> = pairs.iter().map(|(k, _)| k.clone()).collect();
                builder = builder.score(q_name, instructions, pairs);
                metas.insert(
                    q_name.clone(),
                    QuestionMeta {
                        kind,
                        threshold,
                        optional,
                        levels: level_names,
                    },
                );
            }
            other => {
                bail!(
                    "unknown decision question kind `{other}` for `{q_name}` (expected `noul`, `choice`, or `score`)"
                );
            }
        }
    }

    let built = builder.build().context("invalid decision question schema")?;
    Ok((built, metas))
}

fn unpack_pair_list(
    raw: Option<&Value>,
    q_name: &str,
    field: &str,
) -> anyhow::Result<Vec<(String, String)>> {
    let arr = raw
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow::anyhow!("question `{q_name}` missing `{field}` pair list"))?;
    let mut out = Vec::with_capacity(arr.len());
    for entry in arr {
        let pair = entry
            .as_array()
            .filter(|p| p.len() == 2)
            .ok_or_else(|| anyhow::anyhow!("question `{q_name}` `{field}` entry must be `[key, desc]`"))?;
        let k = pair[0]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("question `{q_name}` `{field}` key must be string"))?;
        let d = pair[1]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("question `{q_name}` `{field}` description must be string"))?;
        out.push((k.to_owned(), d.to_owned()));
    }
    Ok(out)
}

fn distribution_to_json(dist: &Distribution, level_names: Option<&[String]>) -> Value {
    let Distribution::Reported(items) = dist else {
        return Value::Null;
    };
    let mut map = Map::with_capacity(items.len());
    for (k, prob) in items {
        let mapped_key = if let Some(levels) = level_names
            && let Ok(idx) = k.parse::<usize>()
            && let Some(level_name) = levels.get(idx)
        {
            level_name.clone()
        } else {
            k.clone()
        };
        map.insert(mapped_key, json!(prob.get()));
    }
    Value::Object(map)
}

#[allow(clippy::too_many_arguments)]
async fn execute_openai_without_flatten(
    exec: &ExecCtx,
    client: &Client,
    model_str: &str,
    endpoint_opt: Option<&str>,
    api_key_opt: Option<&SecretString>,
    extra_headers: &[(&'static str, String)],
    timeout_ms: u64,
    input: &Input,
    questions_obj: &Map<String, Value>,
    metas: &IndexMap<String, QuestionMeta>,
) -> anyhow::Result<Value> {
    use std::time::{Duration, Instant};

    let url = endpoint_opt.unwrap_or("https://api.openai.com/v1/decisions");
    let wire_input = if input.images().is_empty() {
        Value::String(input.as_str().to_owned())
    } else {
        let mut content = vec![json!({
            "type": "input_text",
            "text": input.as_str(),
        })];
        for img in input.images() {
            let b64 = base64::engine::general_purpose::STANDARD.encode(img.as_bytes());
            let mut part = json!({
                "type": "input_image",
                "image_url": format!("data:{};base64,{b64}", img.media_type().as_str()),
            });
            match img.detail() {
                ImageDetail::Low => {
                    part["detail"] = json!("low");
                }
                ImageDetail::High => {
                    part["detail"] = json!("high");
                }
                _ => {}
            }
            content.push(part);
        }
        json!([{ "role": "user", "content": content }])
    };

    let mut wire_questions = Vec::with_capacity(questions_obj.len());
    for (name, q_val) in questions_obj {
        let q = q_val.as_object().unwrap();
        let kind = q.get("kind").and_then(Value::as_str).unwrap_or("");
        let instructions = q.get("instructions").and_then(Value::as_str).unwrap_or("");
        match kind {
            "noul" => {
                let yes_opt = q.get("yes").and_then(Value::as_str);
                let no_opt = q.get("no").and_then(Value::as_str);
                if let (Some(y), Some(n)) = (yes_opt, no_opt) {
                    wire_questions.push(json!({
                        "name": name,
                        "type": "choice",
                        "instructions": instructions,
                        "choices": [
                            { "value": true, "description": y },
                            { "value": false, "description": n },
                        ],
                    }));
                } else {
                    wire_questions.push(json!({
                        "name": name,
                        "type": "predicate",
                        "instructions": instructions,
                    }));
                }
            }
            "choice" => {
                let pairs = unpack_pair_list(q.get("options"), name, "options")?;
                let choices: Vec<Value> = pairs
                    .into_iter()
                    .map(|(k, d)| json!({ "value": k, "description": d }))
                    .collect();
                wire_questions.push(json!({
                    "name": name,
                    "type": "choice",
                    "instructions": instructions,
                    "choices": choices,
                }));
            }
            "score" => {
                let pairs = unpack_pair_list(q.get("levels"), name, "levels")?;
                let levels: Vec<Value> = pairs
                    .into_iter()
                    .map(|(k, d)| json!({ "label": k, "description": d }))
                    .collect();
                wire_questions.push(json!({
                    "name": name,
                    "type": "score",
                    "instructions": instructions,
                    "levels": levels,
                }));
            }
            _ => {}
        }
    }

    let req_body = serde_json::to_vec(&json!({
        "model": model_str,
        "input": wire_input,
        "questions": wire_questions,
    }))?;

    let started = Instant::now();
    let mut attempt = 0usize;
    let resp = loop {
        let mut req = client
            .http()
            .as_reqwest()
            .post(url)
            .timeout(Duration::from_millis(timeout_ms))
            .header("Content-Type", "application/json")
            .body(req_body.clone());

        if let Some(secret) = api_key_opt {
            req = req.header("Authorization", format!("Bearer {}", secret.expose_secret()));
        }
        for (k, v) in extra_headers {
            req = req.header(*k, v.as_str());
        }

        match req.send().await {
            Ok(resp) => break resp,
            Err(err)
                if is_retryable_pre_response_reqwest_error(&err)
                    && attempt < PRE_RESPONSE_RETRY_DELAYS_MS.len() =>
            {
                let delay_ms = PRE_RESPONSE_RETRY_DELAYS_MS[attempt];
                attempt += 1;
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            }
            Err(err) => {
                bail!("HTTP transport error: {}", format_error_chain(&err));
            }
        }
    };
    let status = resp.status();
    let req_id = resp
        .headers()
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let body_bytes = resp.bytes().await.context("failed reading response body")?;
    let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

    if !status.is_success() {
        let detail = extract_http_error_detail(&body_bytes);
        if detail.is_empty() {
            bail!("OpenAI Decisions returned HTTP {status}");
        }
        bail!("OpenAI Decisions returned HTTP {status}: {detail}");
    }

    let root: Value = serde_json::from_slice(&body_bytes)
        .context("invalid JSON in OpenAI Decisions response")?;
    let root_obj = root
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("OpenAI Decisions response must be a JSON object"))?;

    let returned_model = root_obj
        .get("model")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let response_id = root_obj
        .get("id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let raw_answers = root_obj
        .get("answers")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow::anyhow!("OpenAI Decisions response missing `answers` array"))?;

    if raw_answers.len() != metas.len() {
        bail!("OpenAI Decisions answer count differs from schema");
    }

    let mut by_name: HashMap<String, &Map<String, Value>> =
        HashMap::with_capacity(raw_answers.len());
    for item in raw_answers {
        let m = item
            .as_object()
            .ok_or_else(|| anyhow::anyhow!("OpenAI answer entry must be an object"))?;
        let name = m
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("OpenAI answer entry missing `name`"))?;
        if !metas.contains_key(name) || by_name.insert(name.to_owned(), m).is_some() {
            bail!("unknown or duplicate answer `{name}` in OpenAI response");
        }
    }

    let mut answers_json = Map::with_capacity(metas.len());
    let mut summary_parts = Vec::with_capacity(metas.len());

    for (q_name, meta) in metas {
        let entry = by_name
            .get(q_name)
            .copied()
            .ok_or_else(|| anyhow::anyhow!("missing answer `{q_name}`"))?;
        let ans_type = entry.get("type").and_then(Value::as_str).unwrap_or("");

        if ans_type == "refusal" {
            if !meta.optional {
                bail!(
                    "decision question `{q_name}` was refused by `{model_str}` (set `optional = True` on the question to handle refusals in state transitions)"
                );
            }
            summary_parts.push(format!("{q_name}=refused"));
            answers_json.insert(
                q_name.clone(),
                json!({
                    "kind": meta.kind,
                    "refused": true,
                    "threshold": meta.threshold,
                    "value": Value::Null,
                    "selected": Value::Null,
                    "level": Value::Null,
                    "score": Value::Null,
                    "normalized_score": Value::Null,
                    "probability": Value::Null,
                    "probabilities": Value::Null,
                    "confidence": Value::Null,
                }),
            );
            continue;
        }

        match (meta.kind.as_str(), ans_type) {
            ("noul", "predicate") => {
                let p = valid_unit_prob(entry.get("probability"), q_name)?;
                let is_yes = p >= meta.threshold;
                summary_parts.push(format!("{q_name}={is_yes}({p:.2})"));
                answers_json.insert(
                    q_name.clone(),
                    json!({
                        "kind": "noul",
                        "refused": false,
                        "value": is_yes,
                        "threshold": meta.threshold,
                        "probability": p,
                        "probabilities": { "yes": p, "no": (1.0 - p).clamp(0.0, 1.0) },
                        "selected": Value::Null,
                        "level": Value::Null,
                        "score": Value::Null,
                        "normalized_score": Value::Null,
                        "confidence": Value::Null,
                    }),
                );
            }
            ("noul", "choice") => {
                let probs_arr = entry
                    .get("probabilities")
                    .and_then(Value::as_array)
                    .ok_or_else(|| anyhow::anyhow!("missing boolean `probabilities` for `{q_name}`"))?;
                let mut p_true = None;
                let mut sum = 0.0;
                for item in probs_arr {
                    let prob = valid_unit_prob(item.get("probability"), q_name)?;
                    sum += prob;
                    if item.get("value").and_then(Value::as_bool) == Some(true) {
                        p_true = Some(prob);
                    }
                }
                if (sum - 1.0).abs() > 0.002 {
                    bail!("unnormalized boolean distribution for `{q_name}`");
                }
                let p = p_true.ok_or_else(|| anyhow::anyhow!("missing `true` probability for `{q_name}`"))?;
                let is_yes = p >= meta.threshold;
                let conf = entry.get("confidence").map(|v| valid_unit_prob(Some(v), q_name)).transpose()?;
                summary_parts.push(format!("{q_name}={is_yes}({p:.2})"));
                answers_json.insert(
                    q_name.clone(),
                    json!({
                        "kind": "noul",
                        "refused": false,
                        "value": is_yes,
                        "threshold": meta.threshold,
                        "probability": p,
                        "probabilities": { "yes": p, "no": (1.0 - p).clamp(0.0, 1.0) },
                        "selected": Value::Null,
                        "level": Value::Null,
                        "score": Value::Null,
                        "normalized_score": Value::Null,
                        "confidence": conf,
                    }),
                );
            }
            ("choice", "choice") => {
                let sel = entry
                    .get("choice")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow::anyhow!("missing string `choice` for `{q_name}`"))?
                    .to_owned();
                let conf = valid_unit_prob(entry.get("confidence"), q_name)?;
                let probs_arr = entry
                    .get("probabilities")
                    .and_then(Value::as_array)
                    .ok_or_else(|| anyhow::anyhow!("missing `probabilities` for `{q_name}`"))?;
                let mut probs_map = Map::with_capacity(probs_arr.len());
                let mut sum = 0.0;
                for item in probs_arr {
                    let k = item
                        .get("value")
                        .and_then(Value::as_str)
                        .ok_or_else(|| anyhow::anyhow!("choice probability `value` must be string"))?;
                    let p = valid_unit_prob(item.get("probability"), q_name)?;
                    sum += p;
                    probs_map.insert(k.to_owned(), json!(p));
                }
                if (sum - 1.0).abs() > 0.002 {
                    bail!("unnormalized choice distribution for `{q_name}`");
                }
                let sel_prob = probs_map.get(&sel).and_then(Value::as_f64);
                summary_parts.push(format!("{q_name}={sel}({:.2})", sel_prob.unwrap_or(0.0)));
                answers_json.insert(
                    q_name.clone(),
                    json!({
                        "kind": "choice",
                        "refused": false,
                        "value": sel,
                        "selected": sel,
                        "probability": sel_prob,
                        "probabilities": Value::Object(probs_map),
                        "confidence": conf,
                        "level": Value::Null,
                        "score": Value::Null,
                        "normalized_score": Value::Null,
                    }),
                );
            }
            ("score", "score") => {
                let raw = entry
                    .get("score")
                    .and_then(Value::as_f64)
                    .ok_or_else(|| anyhow::anyhow!("missing numeric `score` for `{q_name}`"))?;
                let max_idx = meta.levels.len().saturating_sub(1);
                #[allow(clippy::cast_precision_loss)]
                let max_f = max_idx as f64;
                if !raw.is_finite() || !(0.0..=max_f).contains(&raw) {
                    bail!("score `{raw}` out of bounds for `{q_name}`");
                }
                let conf = valid_unit_prob(entry.get("confidence"), q_name)?;
                let probs_arr = entry
                    .get("probabilities")
                    .and_then(Value::as_array)
                    .ok_or_else(|| anyhow::anyhow!("missing score `probabilities` for `{q_name}`"))?;
                let mut probs_map = Map::with_capacity(probs_arr.len());
                let mut sum = 0.0;
                let mut mean = 0.0;
                for item in probs_arr {
                    let idx_u64 = item
                        .get("value")
                        .and_then(Value::as_u64)
                        .ok_or_else(|| anyhow::anyhow!("score probability `value` must be integer index"))?;
                    let idx = usize::try_from(idx_u64).unwrap_or(usize::MAX);
                    let label = item
                        .get("label")
                        .and_then(Value::as_str)
                        .ok_or_else(|| anyhow::anyhow!("score probability missing `label`"))?;
                    if meta.levels.get(idx).map(String::as_str) != Some(label) {
                        bail!("score label/index mismatch for `{q_name}`");
                    }
                    let p = valid_unit_prob(item.get("probability"), q_name)?;
                    sum += p;
                    #[allow(clippy::cast_precision_loss)]
                    {
                        mean += (idx as f64) * p;
                    }
                    probs_map.insert(label.to_owned(), json!(p));
                }
                if probs_map.len() != meta.levels.len() || (sum - 1.0).abs() > 0.002 {
                    bail!("incomplete or unnormalized score distribution for `{q_name}`");
                }
                if ((mean / sum) - raw).abs() > 0.001 * max_f.max(1.0) {
                    bail!("score disagrees with distribution for `{q_name}`");
                }
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let nearest_idx = (raw.round() as usize).min(max_idx);
                let nearest_level = meta.levels.get(nearest_idx).cloned();
                let level_prob = nearest_level
                    .as_ref()
                    .and_then(|l| probs_map.get(l))
                    .and_then(Value::as_f64);
                let normalized = (raw / max_f.max(1.0)).clamp(0.0, 1.0);
                summary_parts.push(format!(
                    "{q_name}={}:{raw:.2}",
                    nearest_level.as_deref().unwrap_or("?")
                ));
                answers_json.insert(
                    q_name.clone(),
                    json!({
                        "kind": "score",
                        "refused": false,
                        "value": nearest_level,
                        "level": nearest_level,
                        "score": raw,
                        "normalized_score": normalized,
                        "probability": level_prob,
                        "probabilities": Value::Object(probs_map),
                        "confidence": conf,
                        "selected": Value::Null,
                    }),
                );
            }
            _ => bail!("OpenAI answer type `{ans_type}` does not match schema kind `{}` for `{q_name}`", meta.kind),
        }
    }

    exec.report_progress(
        ProgressKind::Log,
        format!(
            "decision `openai` -> [{}] ({latency_ms}ms)",
            summary_parts.join(", ")
        ),
    );

    let usage_obj = root_obj.get("usage").and_then(Value::as_object);
    let in_tok = usage_obj
        .and_then(|u| u.get("input_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let out_tok = usage_obj
        .and_then(|u| u.get("output_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let total_tok = usage_obj
        .and_then(|u| u.get("total_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(in_tok + out_tok);

    let reported_cost = usage_obj.and_then(|u| u.get("cost")).and_then(Value::as_f64);
    let token_usage = TokenUsage {
        input_tokens: in_tok,
        output_tokens: out_tok,
        cache_read_tokens: None,
        cache_write_tokens: None,
        reasoning_tokens: None,
        total_tokens: total_tok,
    }
    .normalized();
    let resolved = PricingService::global().resolve_cost(
        DriverFamily::Decide,
        "openai",
        returned_model.as_deref().unwrap_or(model_str),
        endpoint_opt,
        true,
        starness_ir::BillingMode::Auto,
        None,
        reported_cost,
        &token_usage,
    );
    exec.report_usage(UsageSample {
        provider: "openai".to_owned(),
        model: returned_model.clone().unwrap_or_else(|| model_str.to_owned()),
        billing: resolved.effective_billing,
        tokens: token_usage,
        metered_cost_usd: resolved.metered_cost_usd,
        equivalent_cost_usd: resolved.equivalent_cost_usd,
        cost_source: resolved.source,
    })?;

    Ok(json!({
        "provider": "openai",
        "model": model_str,
        "wire_model": model_str,
        "returned_model": returned_model,
        "request_id": req_id,
        "response_id": response_id,
        "attempts": 1,
        "latency_ms": latency_ms,
        "answers": Value::Object(answers_json),
        "usage": {
            "input_tokens": token_usage.input_tokens,
            "output_tokens": token_usage.output_tokens,
            "total_tokens": token_usage.total_tokens,
            "cached_tokens": Value::Null,
            "cache_write_tokens": Value::Null,
            "reasoning_tokens": Value::Null,
            "reported_cost_usd": reported_cost,
            "cost_usd": resolved.metered_cost_usd,
            "equivalent_cost_usd": resolved.equivalent_cost_usd,
            "cost_source": resolved.source,
            "billing": resolved.effective_billing,
        },
    }))
}

fn valid_unit_prob(val: Option<&Value>, q_name: &str) -> anyhow::Result<f64> {
    let p = val
        .and_then(Value::as_f64)
        .ok_or_else(|| anyhow::anyhow!("missing numeric probability for `{q_name}`"))?;
    let checked = decision_rs::Probability::try_from(p)
        .map_err(|_| anyhow::anyhow!("invalid probability `{p}` for `{q_name}`"))?;
    Ok(checked.get())
}

fn extract_http_error_detail(body: &[u8]) -> String {
    if body.is_empty() {
        return String::new();
    }
    if let Ok(val) = serde_json::from_slice::<Value>(body)
        && let Some(msg) = val
            .get("error")
            .and_then(|e| e.get("message").or(Some(e)))
            .and_then(Value::as_str)
            .or_else(|| val.get("message").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        return truncate_error_detail(msg, 400);
    }
    let raw = String::from_utf8_lossy(body);
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        String::new()
    } else {
        truncate_error_detail(trimmed, 400)
    }
}

fn truncate_error_detail(s: &str, max_chars: usize) -> String {
    let compact: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = compact.chars();
    let truncated: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{truncated}...")
    } else {
        truncated
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn hosted_openai_decision_rejects_chat_model_before_http() {
        let input = json!({
            "provider": {
                "provider": "openai",
                "model": "gpt-5.4-mini",
                "api_key": "sk-test-fake"
            },
            "evidence": "test",
            "questions": {
                "ok": { "kind": "noul", "instructions": "is ok?" }
            }
        });
        let err = execute_decision(&ExecCtx::empty(), Value::Null, input)
            .await
            .expect_err("chat model must be rejected for hosted openai_decision");
        let msg = err.to_string();
        assert!(
            msg.contains("gpt-5.4-mini") && msg.contains("/v1/decisions") && msg.contains("gpt-6-luna"),
            "expected actionable error message, got: {msg}"
        );
    }

    #[test]
    fn extract_http_error_detail_parses_openai_json_error() {
        let body = br#"{"error":{"message":"The model `gpt-5.4-mini` does not exist","type":"invalid_request_error"}}"#;
        assert_eq!(
            extract_http_error_detail(body),
            "The model `gpt-5.4-mini` does not exist"
        );
    }

    struct ScopedEnvVar {
        key: &'static str,
        prev: Option<String>,
    }

    impl ScopedEnvVar {
        fn set(key: &'static str, value: Option<&str>) -> Self {
            let prev = std::env::var(key).ok();
            // SAFETY: callers hold `crate::builtins::secrets::TEST_ENV_LOCK`.
            unsafe {
                match value {
                    Some(v) => std::env::set_var(key, v),
                    None => std::env::remove_var(key),
                }
            }
            Self { key, prev }
        }
    }

    impl Drop for ScopedEnvVar {
        fn drop(&mut self) {
            // SAFETY: callers hold `crate::builtins::secrets::TEST_ENV_LOCK`.
            unsafe {
                match &self.prev {
                    Some(v) => std::env::set_var(self.key, v),
                    None => std::env::remove_var(self.key),
                }
            }
        }
    }

    #[test]
    fn bare_jev_uses_env_key_when_set() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let _env_lock = crate::builtins::secrets::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _env_guard = ScopedEnvVar::set("TYPESAFE_API_KEY", Some("ts_env_secret_123"));

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();

            let server = tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 32768];
                let n = sock.read(&mut buf).await.unwrap();
                let req_str = String::from_utf8_lossy(&buf[..n]).into_owned();
                let body = json!({
                    "model": "jev-1.14.0",
                    "answers": {
                        "urgent": { "type": "noul", "noul": 0.92 }
                    },
                    "usage": {
                        "input_tokens": 10,
                        "output_tokens": 0,
                        "total_tokens": 10
                    }
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
                let _ = sock.shutdown().await;
                req_str
            });

            let hub = crate::trace::TraceHub::with_instance_context(
                "env_decide",
                Some("run-env-1".to_owned()),
                0,
                std::collections::HashMap::new(),
                64,
            );
            let exec = ExecCtx::new(Some(Arc::clone(&hub)), None);
            let gw = GatewayEnvConfig {
                base_url: Some(format!("http://{addr}/gw")),
                token: Some(SecretString::from("unused_gateway_token".to_owned())),
            };

            let out = execute_decision_with_gateway(
                &exec,
                Value::Null,
                json!({
                    "provider": {
                        "provider": "typesafe",
                        "model": "jev-1.14.0",
                        "api_key": null
                    },
                    "evidence": "Database is down",
                    "questions": {
                        "urgent": { "kind": "noul", "instructions": "Is this urgent?" }
                    }
                }),
                gw,
            )
            .await
            .expect("bare jev() should succeed with TYPESAFE_API_KEY env var");
            assert_eq!(out["answers"]["urgent"]["value"], true);
            assert!(
                exec.scrub_text("leaked ts_env_secret_123")
                    .contains("<secret:TYPESAFE_API_KEY>")
            );

            let req = server.await.unwrap();
            let req_lower = req.to_ascii_lowercase();
            assert!(
                req_lower.contains("authorization: bearer ts_env_secret_123"),
                "expected TYPESAFE_API_KEY to be sent, got:\n{req}"
            );
            assert!(
                !req_lower.contains("unused_gateway_token"),
                "env key must take precedence over gateway fallback token"
            );
        });
    }

    #[test]
    fn bare_jev_fails_hard_when_neither_env_nor_gateway_is_set() {
        let _env_lock = crate::builtins::secrets::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _env_guard = ScopedEnvVar::set("TYPESAFE_API_KEY", None);

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let err = execute_decision_with_gateway(
                &ExecCtx::empty(),
                Value::Null,
                json!({
                    "provider": {
                        "provider": "typesafe",
                        "model": "jev-1.14.0",
                        "api_key": null
                    },
                    "evidence": "test",
                    "questions": {
                        "urgent": { "kind": "noul", "instructions": "Is this urgent?" }
                    }
                }),
                GatewayEnvConfig::default(),
            )
            .await
            .expect_err("bare jev() without TYPESAFE_API_KEY or gateway must fail hard");
            let msg = err.to_string();
            assert!(
                msg.contains("TYPESAFE_API_KEY"),
                "error must name TYPESAFE_API_KEY, got: {msg}"
            );
        });
    }

    #[test]
    fn explicit_secret_fails_hard_when_missing_even_with_gateway() {
        let _env_lock = crate::builtins::secrets::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _env_guard = ScopedEnvVar::set("STARNESS_TEST_UNSET_EXPLICIT_TYPESAFE_KEY", None);

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let gw = GatewayEnvConfig {
                base_url: Some("http://127.0.0.1:1/gw".to_owned()),
                token: Some(SecretString::from("st_sp_gw_token".to_owned())),
            };
            let err = execute_decision_with_gateway(
                &ExecCtx::empty(),
                Value::Null,
                json!({
                    "provider": {
                        "provider": "typesafe",
                        "model": "jev-1.14.0",
                        "api_key": {
                            "$starness_secret": {
                                "name": "STARNESS_TEST_UNSET_EXPLICIT_TYPESAFE_KEY",
                                "source": "env",
                                "service": "starness",
                                "prefix": "",
                                "optional": false
                            }
                        }
                    },
                    "evidence": "test",
                    "questions": {
                        "urgent": { "kind": "noul", "instructions": "Is this urgent?" }
                    }
                }),
                gw,
            )
            .await
            .expect_err("explicit required secret must fail hard when missing");
            let msg = err.to_string();
            assert!(
                msg.contains("STARNESS_TEST_UNSET_EXPLICIT_TYPESAFE_KEY"),
                "error must name missing explicit secret, got: {msg}"
            );
        });
    }

    #[test]
    fn gateway_routing_attaches_attribution_headers_and_falls_back_to_gateway_token() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let _env_lock = crate::builtins::secrets::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _ts_guard = ScopedEnvVar::set("TYPESAFE_API_KEY", None);
        let _oai_guard = ScopedEnvVar::set("OPENAI_API_KEY", None);

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();

            let server = tokio::spawn(async move {
                let mut captured = Vec::new();
                for idx in 0..2 {
                    let (mut sock, _) = listener.accept().await.unwrap();
                    let mut buf = vec![0u8; 32768];
                    let n = sock.read(&mut buf).await.unwrap();
                    let req_str = String::from_utf8_lossy(&buf[..n]).into_owned();
                    captured.push(req_str);

                    let body = if idx == 0 {
                        // TypeSafe System One response format
                        json!({
                            "model": "jev-1.14.0",
                            "answers": {
                                "urgent": { "type": "noul", "noul": 0.91 }
                            },
                            "usage": {
                                "input_tokens": 12,
                                "output_tokens": 0,
                                "total_tokens": 12
                            }
                        })
                        .to_string()
                    } else {
                        // OpenAI Decisions response format
                        json!({
                            "id": "dec-oai-1",
                            "model": "gpt-6-luna",
                            "answers": [
                                { "name": "urgent", "type": "predicate", "probability": 0.87 }
                            ],
                            "usage": {
                                "input_tokens": 15,
                                "output_tokens": 0,
                                "total_tokens": 15
                            }
                        })
                        .to_string()
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    sock.write_all(resp.as_bytes()).await.unwrap();
                    let _ = sock.shutdown().await;
                }
                captured
            });

            let hub = crate::trace::TraceHub::with_instance_context(
                "triage_decide",
                Some("run-dec-42".to_owned()),
                0,
                std::collections::HashMap::new(),
                64,
            );
            let meta = crate::exec_ctx::InvokeMeta {
                invoke_id: "inv-dec-1".to_owned(),
                state: "score_ticket".to_owned(),
                src: "decide".to_owned(),
                ordinal: 0,
                branch_name: None,
            };
            let exec = ExecCtx::new(Some(std::sync::Arc::clone(&hub)), Some(meta));
            let gw = GatewayEnvConfig {
                base_url: Some(format!("http://{addr}/gw")),
                token: Some(SecretString::from("st_sp_decide_gw_secret".to_owned())),
            };

            // 1. Bare `jev()` with unset TYPESAFE_API_KEY falls back to gateway token and sends
            // attribution headers through the loopback proxy.
            let out_jev = execute_decision_with_gateway(
                &exec,
                Value::Null,
                json!({
                    "provider": {
                        "provider": "typesafe",
                        "model": "jev-1.14.0",
                        "api_key": null
                    },
                    "evidence": "Production database is down",
                    "questions": {
                        "urgent": { "kind": "noul", "instructions": "Is this urgent?" }
                    }
                }),
                gw.clone(),
            )
            .await
            .expect("jev gateway call should succeed");
            assert_eq!(out_jev["answers"]["urgent"]["value"], true);

            // 2. Bare `openai_decision()` with unset OPENAI_API_KEY falls back to gateway token
            // and sends attribution headers directly.
            let out_oai = execute_decision_with_gateway(
                &exec,
                Value::Null,
                json!({
                    "provider": {
                        "provider": "openai",
                        "model": "gpt-6-luna",
                        "api_key": null
                    },
                    "evidence": "Production database is down",
                    "questions": {
                        "urgent": { "kind": "noul", "instructions": "Is this urgent?" }
                    }
                }),
                gw,
            )
            .await
            .expect("openai gateway call should succeed");
            assert_eq!(out_oai["answers"]["urgent"]["value"], true);

            assert!(
                exec.scrub_text("leaked st_sp_decide_gw_secret")
                    .contains("<secret:STARNESS_AI_GATEWAY_TOKEN>")
            );

            let captured = server.await.unwrap();
            let req_jev = &captured[0];
            let req_jev_lower = req_jev.to_ascii_lowercase();
            assert!(
                req_jev.starts_with("POST /gw/decide/typesafe/ "),
                "unexpected typesafe decide path:\n{req_jev}"
            );
            assert!(req_jev_lower.contains("authorization: bearer st_sp_decide_gw_secret"));
            assert!(req_jev_lower.contains("x-starness-machine: triage_decide"));
            assert!(req_jev_lower.contains("x-starness-run-id: run-dec-42"));
            assert!(req_jev_lower.contains("x-starness-state: score_ticket"));

            let req_oai = &captured[1];
            let req_oai_lower = req_oai.to_ascii_lowercase();
            assert!(
                req_oai.starts_with("POST /gw/decide/openai/ "),
                "unexpected openai decide path:\n{req_oai}"
            );
            assert!(req_oai_lower.contains("authorization: bearer st_sp_decide_gw_secret"));
            assert!(req_oai_lower.contains("x-starness-machine: triage_decide"));
            assert!(req_oai_lower.contains("x-starness-run-id: run-dec-42"));
            assert!(req_oai_lower.contains("x-starness-state: score_ticket"));
        });
    }

    #[test]
    fn default_decision_models_build_hosted_clients() {
        use starness_ir::model::{ProviderId, default_decision_model_for_provider};

        let pool = shared_decision_http().expect("http pool").clone();
        let cases = [
            (ProviderId::OpenAi, DecisionProviderKind::OpenAi, "openai", None),
            (ProviderId::Google, DecisionProviderKind::Gemini, "gemini", None),
            (
                ProviderId::TypeSafe,
                DecisionProviderKind::TypeSafe,
                "typesafe",
                None,
            ),
            (
                ProviderId::OpenRouter,
                DecisionProviderKind::OpenRouter,
                "openrouter",
                None,
            ),
            (
                ProviderId::CloudflareWorkersAi,
                DecisionProviderKind::Cloudflare,
                "cloudflare",
                Some(SecretString::from(
                    "0123456789abcdef0123456789abcdef".to_owned(),
                )),
            ),
        ];

        for (prov_id, kind, slug, account_id) in cases {
            let model = default_decision_model_for_provider(&prov_id)
                .unwrap_or_else(|| panic!("missing default model for `{}`", prov_id.as_str()));
            build_decision_client(
                kind,
                slug,
                model,
                None,
                Some(SecretString::from("test-api-key".to_owned())),
                account_id,
                pool.clone(),
                Settings::default(),
            )
            .unwrap_or_else(|e| {
                panic!("default model `{model}` for `{slug}` failed to build hosted client: {e:#}")
            });
        }
    }
}

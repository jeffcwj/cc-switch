//! Copy providers from one app's list into another app's list.
//!
//! OpenCode's provider key is the row id and also the key DSH uses in
//! `providers.<key>`, so an OpenCode sync upserts by that key. Codex, Claude Code and
//! Claude Desktop have no per-provider key — their rows are matched by name instead.
//!
//! Rows are created through the same service calls the UI uses (`add` / `update`), so
//! a sync behaves exactly like adding the provider by hand: no schema changes, no extra
//! metadata keys.

use crate::app_config::AppType;
use crate::error::AppError;
use crate::provider::{Provider, ProviderMeta};
use crate::services::provider::ProviderService;
use crate::store::AppState;
use serde::Serialize;
use serde_json::{json, Map, Value};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncSkip {
    pub id: String,
    pub name: String,
    pub reason: String,
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncReport {
    /// Provider keys created in the target app.
    pub created: Vec<String>,
    /// Provider keys updated in place.
    pub updated: Vec<String>,
    /// Sources that could not be converted, with the reason shown to the user.
    pub skipped: Vec<SyncSkip>,
}

impl SyncReport {
    fn absorb(&mut self, other: SyncReport) {
        self.created.extend(other.created);
        self.updated.extend(other.updated);
        self.skipped.extend(other.skipped);
    }
}

/// Sync targets exposed by the OpenCode card and the page-level action.
pub fn target_app(raw: &str) -> Result<AppType, AppError> {
    match raw {
        "opencode" => Ok(AppType::OpenCode),
        "dsh" => Ok(AppType::Dsh),
        "codex" => Ok(AppType::Codex),
        "claude" => Ok(AppType::Claude),
        "claude-desktop" => Ok(AppType::ClaudeDesktop),
        "agy" | "antigravity" | "antigravity-cli" => Ok(AppType::Agy),
        other => Err(AppError::InvalidInput(format!(
            "unsupported sync target '{other}'"
        ))),
    }
}

/// Apps that take part in provider copying. Every one of them can hand a provider to any of
/// the others; whether a given pair converts depends on the wire format, and an incompatible
/// pair lands in `skipped` with the reason instead of being silently dropped.
const SYNC_APPS: [AppType; 6] = [
    AppType::OpenCode,
    AppType::Codex,
    AppType::Dsh,
    AppType::Claude,
    AppType::ClaudeDesktop,
    AppType::Agy,
];

/// Every other sync app. The card menu is built straight from this, so all six apps offer the
/// same five targets. Apps outside the list (Gemini, OpenClaw, …) get none.
pub fn available_targets(source: AppType) -> Vec<AppType> {
    if !SYNC_APPS.contains(&source) {
        return Vec::new();
    }
    SYNC_APPS
        .iter()
        .copied()
        .filter(|app| *app != source)
        .collect()
}

fn ensure_target(source: AppType, target: AppType) -> Result<(), AppError> {
    if available_targets(source).contains(&target) {
        return Ok(());
    }
    Err(AppError::InvalidInput(format!(
        "cannot copy {} providers into {}",
        source.as_str(),
        target.as_str()
    )))
}

/// Sync a single provider (by key) into `target`.
pub fn sync_one(
    state: &AppState,
    source_app: AppType,
    key: &str,
    target: AppType,
) -> Result<SyncReport, AppError> {
    ensure_target(source_app, target)?;
    let source = ProviderService::list(state, source_app)?
        .get(key)
        .cloned()
        .ok_or_else(|| {
            AppError::InvalidInput(format!(
                "{} provider '{key}' not found",
                source_app.as_str()
            ))
        })?;
    let mut report = SyncReport::default();
    sync_provider(state, source_app, &source, target, &mut report)?;
    Ok(report)
}

/// Sync every provider of `source_app` into `target`.
///
/// For OpenCode only rows present in its live config are copied: the panel also lists
/// providers that were never added there, and turning those into cards elsewhere would
/// surprise the user. Conversion failures are reported per provider instead of aborting the
/// run, so one Anthropic-only row cannot block the rest.
pub fn sync_all(
    state: &AppState,
    source_app: AppType,
    target: AppType,
) -> Result<SyncReport, AppError> {
    ensure_target(source_app, target)?;
    let sources: Vec<Provider> = match source_app {
        AppType::OpenCode => {
            let added = crate::opencode_config::get_providers()?;
            ProviderService::list(state, AppType::OpenCode)?
                .into_iter()
                .filter(|(key, _)| added.contains_key(key))
                .map(|(_, provider)| provider)
                .collect()
        }
        _ => ProviderService::list(state, source_app)?
            .into_values()
            // 官方卡后面没有中转端点，`source_view` 会拒绝它并落进 skipped；其余都算候选。
            .filter(|provider| !provider.name.to_lowercase().contains("official"))
            .collect(),
    };

    let mut report = SyncReport::default();
    for source in sources {
        if let Err(error) = sync_provider(state, source_app, &source, target, &mut report) {
            report.skipped.push(SyncSkip {
                id: source.id.clone(),
                name: source.name.clone(),
                reason: error.to_string(),
            });
        }
    }
    Ok(report)
}

fn sync_provider(
    state: &AppState,
    source_app: AppType,
    source: &Provider,
    target: AppType,
    report: &mut SyncReport,
) -> Result<(), AppError> {
    let mut one = SyncReport::default();
    let result = match target {
        AppType::Dsh => sync_dsh(state, source_app, source, &mut one),
        AppType::Codex => sync_codex(state, source_app, source, &mut one),
        AppType::ClaudeDesktop => sync_desktop(state, source_app, source, &mut one),
        AppType::Claude => sync_claude(state, source_app, source, &mut one),
        AppType::Agy => sync_agy(state, source_app, source, &mut one),
        AppType::OpenCode => sync_into_opencode(state, source_app, source, &mut one),
        _ => Err(AppError::InvalidInput(format!(
            "app '{}' is not a sync target",
            target.as_str()
        ))),
    };
    report.absorb(one);
    result
}

/// The parts of an OpenCode row the DSH / Codex row needs.
struct SourceView {
    key: String,
    name: String,
    npm: String,
    base_url: String,
    api_key: String,
    models: Vec<(String, Value)>,
}

impl SourceView {
    fn of(source: &Provider) -> Result<Self, AppError> {
        let config = &source.settings_config;
        let npm = config
            .get("npm")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string();
        let options = config.get("options");
        let base_url = options
            .and_then(|value| value.get("baseURL"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .trim_end_matches('/')
            .to_string();
        let api_key = options
            .and_then(|value| value.get("apiKey"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string();
        if base_url.is_empty() {
            return Err(AppError::InvalidInput(format!(
                "OpenCode provider '{}' has no baseURL",
                source.id
            )));
        }
        if api_key.is_empty() {
            return Err(AppError::InvalidInput(format!(
                "OpenCode provider '{}' has no apiKey",
                source.id
            )));
        }
        let models = config
            .get("models")
            .and_then(Value::as_object)
            .map(|models| {
                models
                    .iter()
                    .map(|(id, model)| (id.clone(), model.clone()))
                    .collect()
            })
            .unwrap_or_default();
        // 卡片名是用户在 CC Switch 里看到、也可能改过的名字，优先用它；只有卡片名为空时才退回
        // OpenCode 配置里的 `name`，否则同一家的多个变体在 Codex / DSH 列表里会重名。
        let name = Some(source.name.trim())
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .or_else(|| {
                config
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| source.id.clone());
        Ok(Self {
            key: source.id.clone(),
            name,
            npm,
            base_url,
            api_key,
            models,
        })
    }

    /// The gateway/env shape Claude Code and Claude Desktop rows share.
    fn from_env(source: &Provider, models: Vec<(String, Value)>) -> Result<Self, AppError> {
        let base_url = env_text(source, "ANTHROPIC_BASE_URL")
            .map(|url| url.trim_end_matches('/').to_string())
            .ok_or_else(|| {
                AppError::InvalidInput(format!(
                    "provider '{}' has no ANTHROPIC_BASE_URL",
                    source.name
                ))
            })?;
        let api_key = env_text(source, "ANTHROPIC_AUTH_TOKEN")
            .or_else(|| env_text(source, "ANTHROPIC_API_KEY"))
            .ok_or_else(|| {
                AppError::InvalidInput(format!(
                    "provider '{}' has no ANTHROPIC_AUTH_TOKEN",
                    source.name
                ))
            })?;
        let format = source
            .meta
            .as_ref()
            .and_then(|meta| meta.api_format.as_deref());
        let name = source.name.trim();
        Ok(Self {
            key: source.id.clone(),
            name: if name.is_empty() {
                source.id.clone()
            } else {
                name.to_string()
            },
            npm: npm_for_format(format).to_string(),
            base_url,
            api_key,
            models,
        })
    }
}

/// Read a provider row of any supported source app into the shape the converters below use.
fn source_view(app: AppType, source: &Provider) -> Result<SourceView, AppError> {
    match app {
        AppType::OpenCode => SourceView::of(source),
        AppType::Claude => SourceView::from_env(
            source,
            claude_env_models(source)
                .into_iter()
                .map(|id| (id, Value::Null))
                .collect(),
        ),
        AppType::ClaudeDesktop => SourceView::from_env(
            source,
            desktop_route_models(source)
                .into_iter()
                .map(|id| (id, Value::Null))
                .collect(),
        ),
        AppType::Dsh => dsh_source_view(source),
        AppType::Codex => codex_source_view(source),
        AppType::Agy => agy_source_view(source),
        other => Err(AppError::InvalidInput(format!(
            "app '{}' is not a sync source",
            other.as_str()
        ))),
    }
}

/// Reasoning levels OpenCode publishes as `variants`. DSH's `reasoningEfforts` uses the same
/// names plus `off`, which is not a variant.
const VARIANT_LEVELS: [&str; 6] = ["minimal", "low", "medium", "high", "xhigh", "max"];

/// Copy one model of a foreign row into OpenCode's model shape, so every downstream builder
/// (`dsh_provider`, `codex_provider`, `agy_provider`, …) reads the same keys.
fn model_as_opencode(model: &Value) -> Value {
    let mut out = Map::new();
    if let Some(name) = model
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        out.insert("name".into(), json!(name));
    }
    let mut limit = Map::new();
    if let Some(context) = model.pointer("/limit/context").and_then(Value::as_u64) {
        limit.insert("context".into(), json!(context));
    }
    if let Some(output) = model.pointer("/limit/output").and_then(Value::as_u64) {
        limit.insert("output".into(), json!(output));
    }
    if !limit.is_empty() {
        out.insert("limit".into(), Value::Object(limit));
    }
    if let Some(input) = model
        .pointer("/modalities/input")
        .and_then(Value::as_array)
        .cloned()
    {
        out.insert("modalities".into(), json!({ "input": input }));
    }
    if let Some(variants) = model.get("variants").and_then(Value::as_object) {
        out.insert("variants".into(), Value::Object(variants.clone()));
        out.insert("reasoning".into(), json!(true));
    } else if let Some(efforts) = model.get("reasoningEfforts").and_then(Value::as_object) {
        // DSH 原生认 `reasoningEfforts`，OpenCode 认 `variants`；`off` 不是档位。
        let variants: Map<String, Value> = efforts
            .iter()
            .filter(|(level, value)| level.as_str() != "off" && value.is_string())
            .map(|(level, _)| (level.clone(), json!({ "reasoningEffort": level })))
            .collect();
        if !variants.is_empty() {
            out.insert("variants".into(), Value::Object(variants));
            out.insert("reasoning".into(), json!(true));
        }
    } else if model.get("reasoning").and_then(Value::as_bool) == Some(false) {
        out.insert("reasoning".into(), json!(false));
    }
    Value::Object(out)
}

/// The `npm` family a DSH row's `api` field stands for.
fn npm_for_dsh_api(api: &str) -> Option<&'static str> {
    match api {
        "openai-completions" => Some("@ai-sdk/openai-compatible"),
        "openai-responses" => Some("@ai-sdk/openai"),
        "anthropic-messages" => Some("@ai-sdk/anthropic"),
        _ => None,
    }
}

fn dsh_source_view(source: &Provider) -> Result<SourceView, AppError> {
    let config = &source.settings_config;
    let api = config
        .get("api")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    let npm = npm_for_dsh_api(&api).ok_or_else(|| {
        AppError::InvalidInput(format!(
            "DeepSeek Harness provider '{}' speaks '{}', which has no npm family",
            source.name, api
        ))
    })?;
    let base_url = config
        .pointer("/options/baseURL")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .trim_end_matches('/')
        .to_string();
    let api_key = config
        .pointer("/options/apiKey")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    if base_url.is_empty() || api_key.is_empty() {
        return Err(AppError::InvalidInput(format!(
            "DeepSeek Harness provider '{}' has no baseURL or apiKey",
            source.name
        )));
    }
    let models = config
        .get("models")
        .and_then(Value::as_object)
        .map(|models| {
            models
                .iter()
                .map(|(id, model)| (id.clone(), model_as_opencode(model)))
                .collect()
        })
        .unwrap_or_default();
    Ok(SourceView {
        key: source.id.clone(),
        name: provider_label(source),
        npm: npm.to_string(),
        base_url,
        api_key,
        models,
    })
}

fn agy_source_view(source: &Provider) -> Result<SourceView, AppError> {
    let config = &source.settings_config;
    let wire = config
        .pointer("/gateway/wireProtocol")
        .and_then(Value::as_str)
        .unwrap_or("genai");
    let npm = match wire {
        "openai" => "@ai-sdk/openai-compatible",
        "genai" => "@ai-sdk/google",
        other => {
            return Err(AppError::InvalidInput(format!(
                "Antigravity provider '{}' speaks '{}', which has no npm family",
                source.name, other
            )))
        }
    };
    let base_url = env_text(source, "GOOGLE_GEMINI_BASE_URL")
        .map(|url| url.trim_end_matches('/').to_string())
        .ok_or_else(|| {
            AppError::InvalidInput(format!(
                "Antigravity provider '{}' has no GOOGLE_GEMINI_BASE_URL",
                source.name
            ))
        })?;
    let api_key = env_text(source, "GEMINI_API_KEY").ok_or_else(|| {
        AppError::InvalidInput(format!(
            "Antigravity provider '{}' has no GEMINI_API_KEY",
            source.name
        ))
    })?;
    let options = config
        .get("gateway")
        .and_then(|gateway| gateway.get("modelOptions"));
    let mut models = Vec::new();
    for id in config
        .pointer("/gateway/models")
        .and_then(Value::as_array)
        .map(|ids| ids.iter().filter_map(Value::as_str).collect::<Vec<_>>())
        .unwrap_or_default()
    {
        let mut model = Map::new();
        let entry = options.and_then(|options| options.get(id));
        if let Some(name) = entry
            .and_then(|entry| entry.get("displayName"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            model.insert("name".into(), json!(name));
        }
        let mut limit = Map::new();
        if let Some(context) = entry
            .and_then(|entry| entry.get("maxTokens"))
            .and_then(Value::as_u64)
        {
            limit.insert("context".into(), json!(context));
        }
        if let Some(output) = entry
            .and_then(|entry| entry.get("maxOutputTokens"))
            .and_then(Value::as_u64)
        {
            limit.insert("output".into(), json!(output));
        }
        if !limit.is_empty() {
            model.insert("limit".into(), Value::Object(limit));
        }
        if entry
            .and_then(|entry| entry.get("supportsImages"))
            .and_then(Value::as_bool)
            == Some(true)
        {
            model.insert("modalities".into(), json!({ "input": ["text", "image"] }));
        }
        if let Some(levels) = entry
            .and_then(|entry| entry.get("effortVariants"))
            .and_then(Value::as_array)
        {
            let variants: Map<String, Value> = levels
                .iter()
                .filter_map(Value::as_str)
                .filter(|level| VARIANT_LEVELS.contains(level))
                .map(|level| (level.to_string(), json!({ "reasoningEffort": level })))
                .collect();
            if !variants.is_empty() {
                model.insert("variants".into(), Value::Object(variants));
                model.insert("reasoning".into(), json!(true));
            }
        }
        models.push((id.to_string(), Value::Object(model)));
    }
    Ok(SourceView {
        key: source.id.clone(),
        name: provider_label(source),
        npm: npm.to_string(),
        base_url,
        api_key,
        models,
    })
}

fn codex_source_view(source: &Provider) -> Result<SourceView, AppError> {
    let config = &source.settings_config;
    let text = config
        .get("config")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let document: toml::Value = toml::from_str(text).map_err(|error| {
        AppError::InvalidInput(format!(
            "Codex provider '{}' has an unreadable config: {error}",
            source.name
        ))
    })?;
    let route = document
        .get("model_providers")
        .and_then(|providers| providers.get("custom"));
    let base_url = route
        .and_then(|route| route.get("base_url"))
        .and_then(toml::Value::as_str)
        .unwrap_or_default()
        .trim()
        .trim_end_matches('/')
        .to_string();
    let wire = route
        .and_then(|route| route.get("wire_api"))
        .and_then(toml::Value::as_str)
        .unwrap_or_default();
    let api_key = config
        .pointer("/auth/OPENAI_API_KEY")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    if base_url.is_empty() || api_key.is_empty() {
        return Err(AppError::InvalidInput(format!(
            "Codex provider '{}' has no custom base_url or OPENAI_API_KEY",
            source.name
        )));
    }
    let npm = match wire {
        "responses" => "@ai-sdk/openai",
        "chat" => "@ai-sdk/openai-compatible",
        other => {
            return Err(AppError::InvalidInput(format!(
                "Codex provider '{}' speaks '{}', which has no npm family",
                source.name, other
            )))
        }
    };
    let mut models = Vec::new();
    for key in ["model", "review_model"] {
        if let Some(model) = document.get(key).and_then(toml::Value::as_str) {
            let model = model.trim();
            if !model.is_empty() && !models.iter().any(|(id, _)| id == model) {
                models.push((model.to_string(), json!({ "name": model })));
            }
        }
    }
    Ok(SourceView {
        key: source.id.clone(),
        name: provider_label(source),
        npm: npm.to_string(),
        base_url,
        api_key,
        models,
    })
}

/// The card name, falling back to the row id.
fn provider_label(source: &Provider) -> String {
    let name = source.name.trim();
    if name.is_empty() {
        source.id.clone()
    } else {
        name.to_string()
    }
}

fn env_text(source: &Provider, key: &str) -> Option<String> {
    source
        .settings_config
        .pointer("/env")
        .and_then(|env| env.get(key))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

/// The SDK family a row speaks, expressed the way OpenCode's `npm` field spells it. Claude
/// Code and Claude Desktop rows carry no `npm`, only the format the gateway expects.
fn npm_for_format(format: Option<&str>) -> &'static str {
    match format {
        Some("openai_chat") => "@ai-sdk/openai-compatible",
        Some("openai_responses") => "@ai-sdk/openai",
        _ => "@ai-sdk/anthropic",
    }
}

/// Claude Code's model aliases, in the order DSH/Codex should list them.
fn claude_env_models(source: &Provider) -> Vec<String> {
    const KEYS: [&str; 4] = [
        "ANTHROPIC_MODEL",
        "ANTHROPIC_DEFAULT_HAIKU_MODEL",
        "ANTHROPIC_DEFAULT_SONNET_MODEL",
        "ANTHROPIC_DEFAULT_OPUS_MODEL",
    ];
    let mut seen: Vec<String> = Vec::new();
    for key in KEYS {
        if let Some(model) = env_text(source, key) {
            if !seen.contains(&model) {
                seen.push(model);
            }
        }
    }
    seen
}

/// Claude Desktop's route table flattened into model ids, keeping the role order.
fn desktop_route_models(source: &Provider) -> Vec<String> {
    let Some(routes) = source
        .meta
        .as_ref()
        .map(|meta| &meta.claude_desktop_model_routes)
    else {
        return Vec::new();
    };
    let mut seen: Vec<String> = Vec::new();
    for route in crate::claude_desktop_config::DEFAULT_PROXY_ROUTES {
        if let Some(mapped) = routes.get(route.route_id) {
            let model = mapped.model.trim();
            if !model.is_empty() && !seen.iter().any(|item| item == model) {
                seen.push(model.to_string());
            }
        }
    }
    for mapped in routes.values() {
        let model = mapped.model.trim();
        if !model.is_empty() && !seen.iter().any(|item| item == model) {
            seen.push(model.to_string());
        }
    }
    seen
}

/// DSH's `api` values, which mirror the SDK family the provider speaks.
fn dsh_api(npm: &str) -> Option<&'static str> {
    match npm {
        "@ai-sdk/openai" => Some("openai-responses"),
        "@ai-sdk/openai-compatible" => Some("openai-completions"),
        "@ai-sdk/anthropic" => Some("anthropic-messages"),
        _ => None,
    }
}

/// Codex only speaks Responses or Chat Completions; Anthropic needs the local router.
fn codex_wire_api(npm: &str) -> Option<&'static str> {
    match npm {
        "@ai-sdk/openai" => Some("responses"),
        "@ai-sdk/openai-compatible" => Some("chat"),
        _ => None,
    }
}

/// DSH's `input` accepts only `text` and `image` (`MODALITIES` in dsh-llm-pi-ai); anything
/// else makes the whole profile fail to load, so unsupported modalities are dropped rather
/// than copied.
fn dsh_input_modalities(model: &Value) -> Option<Vec<Value>> {
    let input = model.pointer("/modalities/input")?.as_array()?;
    let kept: Vec<Value> = input
        .iter()
        .filter(|item| matches!(item.as_str(), Some("text") | Some("image")))
        .cloned()
        .collect();
    (!kept.is_empty()).then_some(kept)
}

fn dsh_provider(view: &SourceView) -> Result<Provider, AppError> {
    let api = dsh_api(&view.npm).ok_or_else(|| {
        AppError::InvalidInput(format!(
            "DSH cannot load npm package '{}' of '{}'",
            view.npm, view.name
        ))
    })?;

    let models: Map<String, Value> = view
        .models
        .iter()
        .map(|(id, model)| {
            let mut entry = Map::new();
            let display = model
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .unwrap_or(id)
                .to_string();
            entry.insert("name".into(), json!(display));
            // Limits mean the same thing in both schemas; carry them over so DSH can size the
            // context. Modalities do not: OpenCode also models pdf/video input, while DSH only
            // accepts `text` and `image` (`MODALITIES` in dsh-llm-pi-ai) and rejects the whole
            // config on anything else.
            if let Some(limit) = model.get("limit") {
                entry.insert("limit".into(), limit.clone());
            }
            if let Some(input) = dsh_input_modalities(model) {
                entry.insert("modalities".into(), json!({ "input": input }));
            }
            // OpenCode models describe their thinking levels as `variants`; DSH calls the
            // same thing `reasoningEfforts` (a name → effort map, or `false` for none).
            let efforts = model
                .get("variants")
                .and_then(Value::as_object)
                .map(|variants| {
                    variants
                        .iter()
                        .filter_map(|(name, variant)| {
                            let effort = variant
                                .get("reasoningEffort")
                                .and_then(Value::as_str)
                                .or_else(|| variant.as_str())?;
                            Some((name.clone(), json!(effort)))
                        })
                        .collect::<Map<String, Value>>()
                })
                .unwrap_or_default();
            match (model.get("reasoning").and_then(Value::as_bool), efforts) {
                // The model is not a reasoning model at all.
                (Some(false), _) => {
                    entry.insert("reasoningEfforts".into(), Value::Bool(false));
                }
                (_, efforts) if !efforts.is_empty() => {
                    let mut ordered = Map::new();
                    // "off" first: it means "send no effort at all".
                    if !efforts.contains_key("off") {
                        ordered.insert("off".into(), Value::Null);
                    }
                    ordered.extend(efforts);
                    entry.insert("reasoningEfforts".into(), Value::Object(ordered));
                }
                // Reasoning model without declared variants: let DSH fill in its defaults.
                (Some(true), _) => {
                    entry.insert("reasoning".into(), Value::Bool(true));
                }
                _ => {}
            }
            (id.clone(), Value::Object(entry))
        })
        .collect();

    let mut provider = Provider::with_id(
        view.key.clone(),
        view.name.clone(),
        json!({
            "name": view.name,
            "api": api,
            "options": { "baseURL": view.base_url, "apiKey": view.api_key },
            "models": Value::Object(models),
        }),
        Some(view.base_url.clone()),
    );
    provider.meta = Some(ProviderMeta {
        endpoint_auto_select: Some(true),
        ..Default::default()
    });
    Ok(provider)
}

fn codex_provider(view: &SourceView, id: String) -> Result<Provider, AppError> {
    let wire_api = codex_wire_api(&view.npm).ok_or_else(|| {
        AppError::InvalidInput(format!(
            "Codex cannot talk to npm package '{}' of '{}'; route it through the local proxy",
            view.npm, view.name
        ))
    })?;

    let model = view.models.first().map(|(id, _)| id.as_str()).unwrap_or("");
    let mut config = String::from("model_provider = \"custom\"\n");
    if !model.is_empty() {
        config.push_str(&format!("model = {}\n", toml_string(model)));
    }
    config.push_str("\n[model_providers]\n[model_providers.custom]\n");
    config.push_str("name = \"custom\"\n");
    config.push_str(&format!("wire_api = {}\n", toml_string(wire_api)));
    config.push_str("requires_openai_auth = true\n");
    config.push_str(&format!("base_url = {}\n", toml_string(&view.base_url)));

    let mut provider = Provider::with_id(
        id,
        view.name.clone(),
        json!({
            "auth": { "OPENAI_API_KEY": view.api_key },
            "config": config,
        }),
        Some(view.base_url.clone()),
    );
    provider.meta = Some(ProviderMeta {
        endpoint_auto_select: Some(true),
        api_format: Some(
            if wire_api == "responses" {
                "openai_responses"
            } else {
                "openai_chat"
            }
            .to_string(),
        ),
        ..Default::default()
    });
    Ok(provider)
}

/// Minimal TOML basic-string escaping for the values we emit (keys, model ids, URLs).
fn toml_string(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len() + 2);
    escaped.push('"');
    for character in value.chars() {
        match character {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            _ => escaped.push(character),
        }
    }
    escaped.push('"');
    escaped
}

fn sync_dsh(
    state: &AppState,
    source_app: AppType,
    source: &Provider,
    report: &mut SyncReport,
) -> Result<(), AppError> {
    let view = source_view(source_app, source)?;
    let provider = dsh_provider(&view)?;
    let key = view.key.clone();
    let settings_config = provider.settings_config.clone();

    let exists = state.db.get_provider_by_id(&key, &AppType::Dsh)?.is_some();
    if exists {
        ProviderService::update(state, AppType::Dsh, Some(&key), provider)?;
        report.updated.push(key.clone());
    } else {
        match ProviderService::add(state, AppType::Dsh, provider, true) {
            Ok(_) => report.created.push(key.clone()),
            // Live 里已经有这一家、只是数据库没这行时，`add` 会拒绝建行。此时把配置推进
            // live 就够了：DSH 面板列的是 live，用户看到的仍然是同一家。
            Err(_) if crate::dsh_config::provider_key_exists(&key).unwrap_or(false) => {
                crate::dsh_config::set_provider(&key, settings_config.clone())?;
                report.updated.push(key.clone());
            }
            Err(error) => return Err(error),
        }
    }

    // Adding writes the profile(s); updating only rewrites live when the key is already
    // there, so a row created outside CC Switch still gets its profile entry.
    if !crate::dsh_config::provider_key_exists(&key)? {
        crate::dsh_config::set_provider(&key, settings_config)?;
    }
    Ok(())
}

fn sync_codex(
    state: &AppState,
    source_app: AppType,
    source: &Provider,
    report: &mut SyncReport,
) -> Result<(), AppError> {
    let view = source_view(source_app, source)?;
    let existing = ProviderService::list(state, AppType::Codex)?
        .into_values()
        .find(|provider| provider.name.eq_ignore_ascii_case(&view.name));

    match existing {
        Some(current) => {
            let id = current.id.clone();
            let provider = codex_provider(&view, id.clone())?;
            ProviderService::update(state, AppType::Codex, Some(&id), provider)?;
            report.updated.push(view.name.clone());
        }
        None => {
            let provider = codex_provider(&view, uuid::Uuid::new_v4().to_string())?;
            ProviderService::add(state, AppType::Codex, provider, false)?;
            report.created.push(view.name.clone());
        }
    }
    Ok(())
}

/// Claude Desktop 3P only speaks Anthropic Messages; every other SDK family reaches it through
/// the local router, which converts the request on the way out.
fn desktop_api_format(npm: &str) -> Option<&'static str> {
    match npm {
        "@ai-sdk/anthropic" => Some("anthropic"),
        "@ai-sdk/openai" => Some("openai_responses"),
        "@ai-sdk/openai-compatible" => Some("openai_chat"),
        _ => None,
    }
}

/// A Claude Desktop card in local-route mode: Desktop keeps its four role slots, so the source's
/// models are spread across them in order and the first one repeats when there are fewer models
/// than slots.
fn desktop_provider(view: &SourceView) -> Result<Provider, AppError> {
    let api_format = desktop_api_format(&view.npm).ok_or_else(|| {
        AppError::InvalidInput(format!(
            "Claude Desktop cannot route npm package '{}' of '{}'",
            view.npm, view.name
        ))
    })?;
    let models: Vec<String> = view.models.iter().map(|(id, _)| id.clone()).collect();
    if models.is_empty() {
        return Err(AppError::InvalidInput(format!(
            "OpenCode provider '{}' has no models to show in Claude Desktop",
            view.name
        )));
    }

    let mut routes = std::collections::HashMap::new();
    for (index, route) in crate::claude_desktop_config::DEFAULT_PROXY_ROUTES
        .iter()
        .enumerate()
    {
        let model = models[index % models.len()].clone();
        routes.insert(
            route.route_id.to_string(),
            crate::provider::ClaudeDesktopModelRoute {
                label_override: Some(model.clone()),
                model,
                supports_1m: Some(route.supports_1m),
            },
        );
    }

    let mut provider = Provider::with_id(
        uuid::Uuid::new_v4().to_string(),
        view.name.clone(),
        json!({
            "env": {
                "ANTHROPIC_BASE_URL": view.base_url,
                "ANTHROPIC_AUTH_TOKEN": view.api_key,
            },
        }),
        Some(view.base_url.clone()),
    );
    provider.meta = Some(ProviderMeta {
        endpoint_auto_select: Some(true),
        api_format: Some(api_format.to_string()),
        claude_desktop_mode: Some(crate::provider::ClaudeDesktopMode::Proxy),
        claude_desktop_model_routes: routes,
        ..Default::default()
    });
    Ok(provider)
}

fn sync_desktop(
    state: &AppState,
    source_app: AppType,
    source: &Provider,
    report: &mut SyncReport,
) -> Result<(), AppError> {
    let view = source_view(source_app, source)?;
    let existing = ProviderService::list(state, AppType::ClaudeDesktop)?
        .into_values()
        .find(|provider| provider.name.eq_ignore_ascii_case(&view.name));

    match existing {
        Some(current) => {
            let id = current.id.clone();
            let mut provider = desktop_provider(&view)?;
            provider.id = id.clone();
            ProviderService::update(state, AppType::ClaudeDesktop, Some(&id), provider)?;
            report.updated.push(view.name.clone());
        }
        None => {
            let provider = desktop_provider(&view)?;
            ProviderService::add(state, AppType::ClaudeDesktop, provider, false)?;
            report.created.push(view.name.clone());
        }
    }
    Ok(())
}

/// Claude Code reads its gateway from the `env` block of `~/.claude/settings.json`. Its model
/// aliases are role slots like Desktop's, so the source's models fill the default plus the
/// haiku / sonnet / opus defaults in order, repeating when the source has fewer models.
fn claude_provider(view: &SourceView) -> Result<Provider, AppError> {
    let api_format = desktop_api_format(&view.npm).ok_or_else(|| {
        AppError::InvalidInput(format!(
            "Claude Code cannot route npm package '{}' of '{}'",
            view.npm, view.name
        ))
    })?;
    let models: Vec<String> = view.models.iter().map(|(id, _)| id.clone()).collect();

    let mut env = Map::new();
    env.insert("ANTHROPIC_BASE_URL".to_string(), json!(view.base_url));
    env.insert("ANTHROPIC_AUTH_TOKEN".to_string(), json!(view.api_key));
    if let Some(first) = models.first() {
        env.insert("ANTHROPIC_MODEL".to_string(), json!(first));
        if models.len() > 1 {
            let alias = |offset: usize| models[offset % models.len()].clone();
            env.insert("ANTHROPIC_DEFAULT_HAIKU_MODEL".to_string(), json!(alias(1)));
            env.insert(
                "ANTHROPIC_DEFAULT_SONNET_MODEL".to_string(),
                json!(alias(2)),
            );
            env.insert("ANTHROPIC_DEFAULT_OPUS_MODEL".to_string(), json!(alias(3)));
        }
    }

    let mut provider = Provider::with_id(
        uuid::Uuid::new_v4().to_string(),
        view.name.clone(),
        json!({ "env": Value::Object(env) }),
        Some(view.base_url.clone()),
    );
    provider.meta = Some(ProviderMeta {
        endpoint_auto_select: Some(true),
        api_format: Some(api_format.to_string()),
        ..Default::default()
    });
    Ok(provider)
}

fn sync_claude(
    state: &AppState,
    source_app: AppType,
    source: &Provider,
    report: &mut SyncReport,
) -> Result<(), AppError> {
    let view = source_view(source_app, source)?;
    let existing = ProviderService::list(state, AppType::Claude)?
        .into_values()
        .find(|provider| provider.name.eq_ignore_ascii_case(&view.name));

    match existing {
        Some(current) => {
            let id = current.id.clone();
            let mut provider = claude_provider(&view)?;
            provider.id = id.clone();
            ProviderService::update(state, AppType::Claude, Some(&id), provider)?;
            report.updated.push(view.name.clone());
        }
        None => {
            let provider = claude_provider(&view)?;
            ProviderService::add(state, AppType::Claude, provider, false)?;
            report.created.push(view.name.clone());
        }
    }
    Ok(())
}

/// Antigravity's gateway speaks either the Gemini wire format or the OpenAI one. An Anthropic
/// relay has no equivalent there, so those rows are refused instead of half-converted.
fn agy_wire_protocol(npm: &str) -> Option<&'static str> {
    match npm {
        "@ai-sdk/openai" | "@ai-sdk/openai-compatible" => Some("openai"),
        "@ai-sdk/google" => Some("genai"),
        _ => None,
    }
}

/// Reasoning levels Antigravity publishes as `<model>@effort-<level>` variants in route mode.
const AGY_EFFORT_LEVELS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

/// Build the Antigravity card: `env` carries key and address, `gateway` carries the wire
/// protocol plus the model table `~/.gemini/config/config.json` wants.
fn agy_provider(view: &SourceView) -> Result<Provider, AppError> {
    let wire = agy_wire_protocol(&view.npm).ok_or_else(|| {
        AppError::InvalidInput(format!(
            "Antigravity cannot route npm package '{}' of '{}'",
            view.npm, view.name
        ))
    })?;
    if view.models.is_empty() {
        return Err(AppError::InvalidInput(format!(
            "'{}' has no models to copy",
            view.name
        )));
    }

    let ids: Vec<String> = view.models.iter().map(|(id, _)| id.clone()).collect();
    let mut model_options = Map::new();
    for (id, model) in &view.models {
        let mut options = Map::new();
        let label = model
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty() && *name != id.as_str());
        if let Some(label) = label {
            options.insert("displayName".to_string(), json!(label));
        }
        if let Some(limit) = model.get("limit") {
            if let Some(context) = limit.get("context").and_then(Value::as_u64) {
                options.insert("maxTokens".to_string(), json!(context));
            }
            if let Some(output) = limit.get("output").and_then(Value::as_u64) {
                options.insert("maxOutputTokens".to_string(), json!(output));
            }
        }
        let images = model
            .get("modalities")
            .and_then(|modalities| modalities.get("input"))
            .and_then(Value::as_array)
            .is_some_and(|inputs| inputs.iter().any(|input| input.as_str() == Some("image")));
        if images {
            options.insert("supportsImages".to_string(), json!(true));
        }
        let levels: Vec<&str> = model
            .get("variants")
            .and_then(Value::as_object)
            .map(|variants| {
                variants
                    .keys()
                    .filter(|level| AGY_EFFORT_LEVELS.contains(&level.as_str()))
                    .map(String::as_str)
                    .collect()
            })
            .unwrap_or_default();
        if !levels.is_empty() {
            options.insert("effortVariants".to_string(), json!(levels));
        }
        if !options.is_empty() {
            model_options.insert(id.clone(), Value::Object(options));
        }
    }

    let mut gateway = Map::new();
    gateway.insert("wireProtocol".to_string(), json!(wire));
    gateway.insert("models".to_string(), json!(ids));
    gateway.insert("defaultModel".to_string(), json!(ids[0]));
    if !model_options.is_empty() {
        gateway.insert("modelOptions".to_string(), Value::Object(model_options));
    }

    let mut provider = Provider::with_id(
        uuid::Uuid::new_v4().to_string(),
        view.name.clone(),
        json!({
            "env": {
                "GEMINI_API_KEY": view.api_key,
                "GOOGLE_GEMINI_BASE_URL": view.base_url,
            },
            "gateway": Value::Object(gateway),
        }),
        Some(view.base_url.clone()),
    );
    provider.meta = Some(ProviderMeta {
        endpoint_auto_select: Some(true),
        ..Default::default()
    });
    Ok(provider)
}

fn sync_agy(
    state: &AppState,
    source_app: AppType,
    source: &Provider,
    report: &mut SyncReport,
) -> Result<(), AppError> {
    let view = source_view(source_app, source)?;
    let existing = ProviderService::list(state, AppType::Agy)?
        .into_values()
        .find(|provider| provider.name.eq_ignore_ascii_case(&view.name));

    match existing {
        Some(current) => {
            let id = current.id.clone();
            let mut provider = agy_provider(&view)?;
            provider.id = id.clone();
            ProviderService::update(state, AppType::Agy, Some(&id), provider)?;
            report.updated.push(view.name.clone());
        }
        None => {
            let provider = agy_provider(&view)?;
            ProviderService::add(state, AppType::Agy, provider, false)?;
            report.created.push(view.name.clone());
        }
    }
    Ok(())
}

/// Build an OpenCode row: the npm family plus base URL, key and model table
/// `opencode.json` wants. `setCacheKey` matches what the OpenCode presets ship with.
fn opencode_card(view: &SourceView) -> Result<Provider, AppError> {
    if view.models.is_empty() {
        return Err(AppError::InvalidInput(format!(
            "'{}' has no models to copy",
            view.name
        )));
    }
    let mut models = Map::new();
    for (id, model) in &view.models {
        let entry = if model.is_object() {
            model.clone()
        } else {
            json!({ "name": id })
        };
        models.insert(id.clone(), entry);
    }
    let mut provider = Provider::with_id(
        uuid::Uuid::new_v4().to_string(),
        view.name.clone(),
        json!({
            "npm": view.npm,
            "name": view.name,
            "options": {
                "baseURL": view.base_url,
                "apiKey": view.api_key,
                "setCacheKey": true,
            },
            "models": Value::Object(models),
        }),
        Some(view.base_url.clone()),
    );
    provider.meta = Some(ProviderMeta {
        endpoint_auto_select: Some(true),
        ..Default::default()
    });
    Ok(provider)
}

fn sync_into_opencode(
    state: &AppState,
    source_app: AppType,
    source: &Provider,
    report: &mut SyncReport,
) -> Result<(), AppError> {
    let view = source_view(source_app, source)?;
    let existing = ProviderService::list(state, AppType::OpenCode)?
        .into_iter()
        .find(|(_, provider)| provider.name.eq_ignore_ascii_case(&view.name))
        .map(|(key, _)| key);

    match existing {
        Some(key) => {
            let mut provider = opencode_card(&view)?;
            provider.id = key.clone();
            ProviderService::update(state, AppType::OpenCode, Some(&key), provider)?;
            report.updated.push(view.name.clone());
        }
        None => {
            let provider = opencode_card(&view)?;
            // OpenCode keeps every row in its own config file, so a new card goes live at once.
            ProviderService::add(state, AppType::OpenCode, provider, true)?;
            report.created.push(view.name.clone());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opencode_provider(npm: &str) -> Provider {
        Provider::with_id(
            "sample".to_string(),
            "Sample".to_string(),
            json!({
                "npm": npm,
                "name": "Sample",
                "options": { "baseURL": "https://api.example.com/v1/", "apiKey": "sk-test" },
                "models": {
                    "model-a": {
                        "name": "Model A",
                        "limit": { "context": 200000, "output": 64000 },
                        "modalities": { "input": ["text", "image"] }
                    }
                }
            }),
            Some("https://api.example.com/v1/".to_string()),
        )
    }

    #[test]
    fn maps_sdk_families_to_target_apis() {
        assert_eq!(dsh_api("@ai-sdk/openai"), Some("openai-responses"));
        assert_eq!(
            dsh_api("@ai-sdk/openai-compatible"),
            Some("openai-completions")
        );
        assert_eq!(dsh_api("@ai-sdk/anthropic"), Some("anthropic-messages"));
        assert_eq!(dsh_api("@ai-sdk/google"), None);
        assert_eq!(codex_wire_api("@ai-sdk/openai"), Some("responses"));
        assert_eq!(codex_wire_api("@ai-sdk/openai-compatible"), Some("chat"));
        assert_eq!(codex_wire_api("@ai-sdk/anthropic"), None);
    }

    #[test]
    fn dsh_row_keeps_key_url_and_model_labels() {
        let view = SourceView::of(&opencode_provider("@ai-sdk/openai-compatible")).unwrap();
        assert_eq!(view.base_url, "https://api.example.com/v1");
        let provider = dsh_provider(&view).unwrap();
        assert_eq!(provider.id, "sample");
        assert_eq!(provider.settings_config["api"], "openai-completions");
        assert_eq!(
            provider.settings_config["options"]["apiKey"],
            Value::String("sk-test".into())
        );
        assert_eq!(
            provider.settings_config["models"]["model-a"]["name"],
            "Model A"
        );
        assert_eq!(
            provider.settings_config["models"]["model-a"]["limit"]["context"],
            200000
        );
        assert_eq!(
            provider
                .meta
                .as_ref()
                .and_then(|meta| meta.endpoint_auto_select),
            Some(true)
        );
    }

    #[test]
    fn dsh_row_drops_modalities_dsh_would_reject() {
        let mut provider = opencode_provider("@ai-sdk/openai-compatible");
        provider.settings_config["models"]["model-a"]["modalities"]["input"] =
            json!(["text", "image", "pdf"]);
        provider.settings_config["models"]["model-b"] = json!({
            "name": "Model B",
            "modalities": { "input": ["pdf"] }
        });
        let view = SourceView::of(&provider).unwrap();
        let row = dsh_provider(&view).unwrap();
        assert_eq!(
            row.settings_config["models"]["model-a"]["modalities"]["input"],
            json!(["text", "image"])
        );
        // Nothing DSH accepts is left, so the field is omitted instead of written empty.
        assert!(row.settings_config["models"]["model-b"]
            .get("modalities")
            .is_none());
    }

    #[test]
    fn codex_row_emits_a_loadable_route() {
        let view = SourceView::of(&opencode_provider("@ai-sdk/openai")).unwrap();
        let provider = codex_provider(&view, "row-id".to_string()).unwrap();
        let config = provider.settings_config["config"].as_str().unwrap();
        assert!(config.contains("model_provider = \"custom\""));
        assert!(config.contains("model = \"model-a\""));
        assert!(config.contains("[model_providers.custom]"));
        assert!(config.contains("wire_api = \"responses\""));
        assert!(config.contains("base_url = \"https://api.example.com/v1\""));
        assert_eq!(
            provider.settings_config["auth"]["OPENAI_API_KEY"],
            Value::String("sk-test".into())
        );
        assert_eq!(
            provider
                .meta
                .as_ref()
                .and_then(|meta| meta.api_format.as_deref()),
            Some("openai_responses")
        );
        // Must parse as TOML, otherwise Codex refuses the whole file.
        let parsed: toml::Value = toml::from_str(config).expect("valid toml");
        assert_eq!(
            parsed["model_providers"]["custom"]["base_url"].as_str(),
            Some("https://api.example.com/v1")
        );
    }

    #[test]
    fn anthropic_families_are_skipped_for_codex() {
        let view = SourceView::of(&opencode_provider("@ai-sdk/anthropic")).unwrap();
        assert!(codex_provider(&view, "row-id".to_string()).is_err());
        // DSH can still take it.
        assert!(dsh_provider(&view).is_ok());
    }

    fn reasoning_model(reasoning: Value, variants: Value) -> Provider {
        Provider::with_id(
            "sample".to_string(),
            "Sample".to_string(),
            json!({
                "npm": "@ai-sdk/openai",
                "name": "Sample",
                "options": { "baseURL": "https://api.example.com/v1", "apiKey": "sk-test" },
                "models": {
                    "model-a": {
                        "name": "Model A",
                        "reasoning": reasoning,
                        "variants": variants
                    }
                }
            }),
            Some("https://api.example.com/v1".to_string()),
        )
    }

    #[test]
    fn dsh_row_keeps_opencode_thinking_variants_as_efforts() {
        let source = reasoning_model(
            json!(true),
            json!({
                "low": { "reasoningEffort": "low" },
                "max": { "reasoningEffort": "max" }
            }),
        );
        let view = SourceView::of(&source).unwrap();
        let provider = dsh_provider(&view).unwrap();
        let efforts = &provider.settings_config["models"]["model-a"]["reasoningEfforts"];
        assert_eq!(efforts["low"], "low");
        assert_eq!(efforts["max"], "max");
        // DSH exposes an explicit "off" level; it must be first-class, not missing.
        assert!(efforts.get("off").is_some());
    }

    #[test]
    fn dsh_row_marks_non_reasoning_models() {
        let source = reasoning_model(json!(false), Value::Null);
        let view = SourceView::of(&source).unwrap();
        let provider = dsh_provider(&view).unwrap();
        assert_eq!(
            provider.settings_config["models"]["model-a"]["reasoningEfforts"],
            Value::Bool(false)
        );
    }

    #[test]
    fn dsh_row_keeps_reasoning_flag_when_variants_are_missing() {
        let source = reasoning_model(json!(true), Value::Null);
        let view = SourceView::of(&source).unwrap();
        let provider = dsh_provider(&view).unwrap();
        // Let dsh_config fill in its standard effort set.
        assert_eq!(
            provider.settings_config["models"]["model-a"]["reasoning"],
            Value::Bool(true)
        );
    }

    #[test]
    fn desktop_row_hands_the_relay_to_the_local_proxy() {
        let view = SourceView::of(&opencode_provider("@ai-sdk/anthropic")).unwrap();
        let provider = desktop_provider(&view).unwrap();

        assert_eq!(
            provider.settings_config["env"]["ANTHROPIC_BASE_URL"],
            Value::String("https://api.example.com/v1".into())
        );
        assert_eq!(
            provider.settings_config["env"]["ANTHROPIC_AUTH_TOKEN"],
            Value::String("sk-test".into())
        );

        let meta = provider.meta.expect("meta");
        assert_eq!(
            meta.claude_desktop_mode,
            Some(crate::provider::ClaudeDesktopMode::Proxy)
        );
        assert_eq!(meta.api_format.as_deref(), Some("anthropic"));
        // Desktop keeps its four role slots; every one of them has to point somewhere.
        assert_eq!(
            meta.claude_desktop_model_routes.len(),
            crate::claude_desktop_config::DEFAULT_PROXY_ROUTES.len()
        );
        for route in crate::claude_desktop_config::DEFAULT_PROXY_ROUTES {
            let mapped = meta
                .claude_desktop_model_routes
                .get(route.route_id)
                .expect("route is mapped");
            assert_eq!(mapped.model, "model-a");
        }
    }

    #[test]
    fn desktop_row_rejects_unknown_sdk_families() {
        let view = SourceView::of(&opencode_provider("@ai-sdk/google")).unwrap();
        assert!(desktop_provider(&view).is_err());
    }

    #[test]
    fn claude_row_writes_the_gateway_env() {
        let view = SourceView::of(&opencode_provider("@ai-sdk/anthropic")).unwrap();
        let provider = claude_provider(&view).unwrap();
        let env = &provider.settings_config["env"];

        assert_eq!(env["ANTHROPIC_BASE_URL"], "https://api.example.com/v1");
        assert_eq!(env["ANTHROPIC_AUTH_TOKEN"], "sk-test");
        assert_eq!(env["ANTHROPIC_MODEL"], "model-a");
        // One model cannot fill the role aliases; leaving them out keeps Claude Code's own
        // defaults instead of inventing entries.
        assert!(env.get("ANTHROPIC_DEFAULT_OPUS_MODEL").is_none());
        assert_eq!(
            provider.meta.expect("meta").api_format.as_deref(),
            Some("anthropic")
        );
    }

    #[test]
    fn claude_row_spreads_models_across_the_role_aliases() {
        let mut source = opencode_provider("@ai-sdk/openai");
        source.settings_config["models"] = json!({ "a": {}, "b": {}, "c": {}, "d": {} });
        let view = SourceView::of(&source).unwrap();
        let provider = claude_provider(&view).unwrap();
        let env = &provider.settings_config["env"];

        assert_eq!(env["ANTHROPIC_MODEL"], "a");
        let mut aliases: Vec<&str> = [
            "ANTHROPIC_DEFAULT_HAIKU_MODEL",
            "ANTHROPIC_DEFAULT_SONNET_MODEL",
            "ANTHROPIC_DEFAULT_OPUS_MODEL",
        ]
        .iter()
        .filter_map(|key| env.get(*key).and_then(Value::as_str))
        .collect();
        aliases.sort_unstable();
        assert_eq!(aliases, vec!["b", "c", "d"]);
    }

    #[test]
    fn claude_row_rejects_unknown_sdk_families() {
        let view = SourceView::of(&opencode_provider("@ai-sdk/google")).unwrap();
        assert!(claude_provider(&view).is_err());
    }

    fn claude_row() -> Provider {
        Provider::with_id(
            "claude-relay".to_string(),
            "Claude Relay".to_string(),
            json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "https://claude.example.com/",
                    "ANTHROPIC_AUTH_TOKEN": "sk-claude",
                    "ANTHROPIC_MODEL": "claude-sonnet-5",
                    "ANTHROPIC_DEFAULT_OPUS_MODEL": "claude-opus-5"
                }
            }),
            None,
        )
    }

    fn desktop_row() -> Provider {
        let mut provider = Provider::with_id(
            "desktop-relay".to_string(),
            "Desktop Relay".to_string(),
            json!({
                "env": {
                    "ANTHROPIC_BASE_URL": "https://desktop.example.com",
                    "ANTHROPIC_AUTH_TOKEN": "sk-desktop"
                }
            }),
            None,
        );
        provider.meta = Some(ProviderMeta {
            claude_desktop_mode: Some(crate::provider::ClaudeDesktopMode::Proxy),
            claude_desktop_model_routes: [(
                "claude-sonnet-5".to_string(),
                crate::provider::ClaudeDesktopModelRoute {
                    model: "gpt-5.6-sol".to_string(),
                    label_override: Some("Sol".to_string()),
                    supports_1m: Some(true),
                },
            )]
            .into_iter()
            .collect(),
            ..Default::default()
        });
        provider
    }

    #[test]
    fn claude_row_feeds_the_desktop_route_table() {
        let view = source_view(AppType::Claude, &claude_row()).unwrap();
        assert_eq!(view.npm, "@ai-sdk/anthropic");
        assert_eq!(view.base_url, "https://claude.example.com");
        assert_eq!(view.api_key, "sk-claude");
        assert_eq!(view.models.len(), 2);

        let provider = desktop_provider(&view).unwrap();
        assert_eq!(
            provider.settings_config["env"]["ANTHROPIC_BASE_URL"],
            json!("https://claude.example.com")
        );
        let routes = &provider
            .meta
            .as_ref()
            .expect("desktop rows always carry meta")
            .claude_desktop_model_routes;
        assert_eq!(routes["claude-sonnet-5"].model, "claude-sonnet-5");
        assert_eq!(routes["claude-opus-5"].model, "claude-opus-5");
    }

    #[test]
    fn desktop_row_feeds_the_claude_aliases() {
        let view = source_view(AppType::ClaudeDesktop, &desktop_row()).unwrap();
        assert_eq!(view.npm, "@ai-sdk/anthropic");
        assert_eq!(view.base_url, "https://desktop.example.com");
        assert_eq!(view.models.len(), 1);
        assert_eq!(view.models[0].0, "gpt-5.6-sol");

        let provider = claude_provider(&view).unwrap();
        assert_eq!(
            provider.settings_config["env"]["ANTHROPIC_MODEL"],
            json!("gpt-5.6-sol")
        );
        assert_eq!(
            provider.settings_config["env"]["ANTHROPIC_AUTH_TOKEN"],
            json!("sk-desktop")
        );
    }

    #[test]
    fn sync_pairs_stay_inside_the_shipped_matrix() {
        // 六个应用两两互通：每个都给出另外五个目标，谁也不指向自己。
        for app in SYNC_APPS {
            let targets = available_targets(app);
            assert_eq!(targets.len(), SYNC_APPS.len() - 1);
            assert!(!targets.contains(&app));
            for target in targets {
                assert!(ensure_target(app, target).is_ok());
            }
        }
        // 不在同步名单里的应用没有目标。
        assert!(available_targets(AppType::Gemini).is_empty());
        assert!(ensure_target(AppType::Gemini, AppType::OpenCode).is_err());
    }

    #[test]
    fn dsh_row_feeds_the_opencode_card() {
        let source = Provider::with_id(
            "opencode-go".to_string(),
            "OpenCode Go".to_string(),
            json!({
                "name": "OpenCode Go",
                "api": "openai-completions",
                "options": { "baseURL": "https://gateway.example/v1/", "apiKey": "sk-dsh" },
                "models": {
                    "deepseek-v4.1-flash": {
                        "name": "DeepSeek V4.1 Flash",
                        "limit": { "context": 128000, "output": 8192 },
                        "modalities": { "input": ["text", "image"] },
                        "reasoning": true,
                        "reasoningEfforts": { "off": null, "low": "low", "high": "high" }
                    }
                }
            }),
            None,
        );
        let view = source_view(AppType::Dsh, &source).unwrap();
        assert_eq!(view.npm, "@ai-sdk/openai-compatible");
        assert_eq!(view.base_url, "https://gateway.example/v1");
        assert_eq!(view.api_key, "sk-dsh");
        let model = &view.models[0].1;
        assert_eq!(model["name"], json!("DeepSeek V4.1 Flash"));
        assert_eq!(model["limit"]["context"], json!(128000));
        assert_eq!(model["modalities"]["input"], json!(["text", "image"]));
        // off 不是档位，不能被当成 variant 带出去。
        assert_eq!(
            model["variants"]["high"],
            json!({ "reasoningEffort": "high" })
        );
        assert!(model["variants"]["off"].is_null());

        let row = opencode_card(&view).unwrap();
        assert_eq!(
            row.settings_config["npm"],
            json!("@ai-sdk/openai-compatible")
        );
        assert_eq!(row.settings_config["options"]["setCacheKey"], json!(true));
        assert_eq!(
            row.settings_config["models"]["deepseek-v4.1-flash"]["limit"]["output"],
            json!(8192)
        );
    }

    #[test]
    fn codex_row_feeds_the_opencode_card() {
        let source = Provider::with_id(
            "codex-relay".to_string(),
            "Codex Relay".to_string(),
            json!({
                "auth": { "OPENAI_API_KEY": "sk-codex" },
                "config": "model = \"gpt-5.6-sol\"\nmodel_provider = \"custom\"\n\n[model_providers.custom]\nname = \"custom\"\nwire_api = \"responses\"\nbase_url = \"https://relay.example/v1\"\n"
            }),
            None,
        );
        let view = source_view(AppType::Codex, &source).unwrap();
        assert_eq!(view.npm, "@ai-sdk/openai");
        assert_eq!(view.base_url, "https://relay.example/v1");
        assert_eq!(view.api_key, "sk-codex");
        assert_eq!(view.models[0].0, "gpt-5.6-sol");
    }

    #[test]
    fn agy_row_feeds_the_opencode_card() {
        let source = Provider::with_id(
            "agy-relay".to_string(),
            "Agy Relay".to_string(),
            json!({
                "env": {
                    "GEMINI_API_KEY": "sk-agy",
                    "GOOGLE_GEMINI_BASE_URL": "https://agy.example/v1"
                },
                "gateway": {
                    "wireProtocol": "openai",
                    "models": ["gpt-5.6-sol"],
                    "defaultModel": "gpt-5.6-sol",
                    "modelOptions": {
                        "gpt-5.6-sol": {
                            "displayName": "GPT 5.6 Sol",
                            "maxTokens": 272000,
                            "maxOutputTokens": 128000,
                            "supportsImages": true,
                            "effortVariants": ["low", "high"]
                        }
                    }
                }
            }),
            None,
        );
        let view = source_view(AppType::Agy, &source).unwrap();
        assert_eq!(view.npm, "@ai-sdk/openai-compatible");
        let model = &view.models[0].1;
        assert_eq!(model["name"], json!("GPT 5.6 Sol"));
        assert_eq!(model["limit"]["context"], json!(272000));
        assert_eq!(model["limit"]["output"], json!(128000));
        assert_eq!(model["modalities"]["input"], json!(["text", "image"]));
        assert_eq!(
            model["variants"]["high"],
            json!({ "reasoningEffort": "high" })
        );
    }

    #[test]
    fn agy_row_hands_the_relay_to_the_gemini_gateway() {
        let source = opencode_provider("@ai-sdk/openai-compatible");
        let view = SourceView::of(&source).unwrap();
        let row = agy_provider(&view).unwrap();
        assert_eq!(
            row.settings_config["env"]["GEMINI_API_KEY"],
            json!("sk-test")
        );
        assert_eq!(
            row.settings_config["env"]["GOOGLE_GEMINI_BASE_URL"],
            json!("https://api.example.com/v1")
        );
        assert_eq!(
            row.settings_config["gateway"]["wireProtocol"],
            json!("openai")
        );
        assert_eq!(row.settings_config["gateway"]["models"], json!(["model-a"]));
        assert_eq!(
            row.settings_config["gateway"]["defaultModel"],
            json!("model-a")
        );
        let options = &row.settings_config["gateway"]["modelOptions"]["model-a"];
        assert_eq!(options["maxTokens"], json!(200000));
        assert_eq!(options["maxOutputTokens"], json!(64000));
        assert_eq!(options["supportsImages"], json!(true));
    }

    #[test]
    fn agy_row_rejects_anthropic_relays() {
        let source = opencode_provider("@ai-sdk/anthropic");
        let view = SourceView::of(&source).unwrap();
        assert!(agy_provider(&view).is_err());
    }
}

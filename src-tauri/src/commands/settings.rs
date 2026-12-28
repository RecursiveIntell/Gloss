use crate::db::app_db::{AppDb, ModelRecord, Provider};
use crate::error::GlossError;
use crate::features::{self, FeatureFlagStatus};
use crate::memory::MemoryBackendStatus;
use crate::providers::{self, lan_local_providers_allowed, ModelInfo, ModelRegistry, ProviderType};
use crate::redaction::redact_path;
use crate::retrieval::source_scope::SourceScope;
use crate::state::AppState;
use crate::tool_invocation::{run_tool_status_receipt, ToolInvocationReceiptV1};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::time::Instant;
use tauri::State;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MemoryProfile {
    GlossLocal,
    SemanticMemorySafe,
    SemanticMemoryStrict,
    SemanticMemoryTurboQuantSafe,
    SemanticMemoryTurboQuantStrict,
}

impl MemoryProfile {
    fn parse(input: &str) -> Result<Self, GlossError> {
        match input.trim().to_ascii_lowercase().as_str() {
            "gloss-local" => Ok(Self::GlossLocal),
            "semantic-memory" | "semantic-memory-hybrid" | "semantic-memory-safe" => {
                Ok(Self::SemanticMemorySafe)
            }
            "semantic-memory-strict" => Ok(Self::SemanticMemoryStrict),
            "semantic-memory-turbo-quant"
            | "semantic-memory+tq"
            | "semantic-memory-sm-tq"
            | "semantic-memory-turbo-quant-safe" => Ok(Self::SemanticMemoryTurboQuantSafe),
            "semantic-memory-turbo-quant-strict" => Ok(Self::SemanticMemoryTurboQuantStrict),
            other => Err(GlossError::Config(format!(
                "Unknown memory backend profile '{other}'"
            ))),
        }
    }

    fn id(self) -> &'static str {
        match self {
            Self::GlossLocal => "gloss-local",
            Self::SemanticMemorySafe => "semantic-memory-safe",
            Self::SemanticMemoryStrict => "semantic-memory-strict",
            Self::SemanticMemoryTurboQuantSafe => "semantic-memory-turbo-quant-safe",
            Self::SemanticMemoryTurboQuantStrict => "semantic-memory-turbo-quant-strict",
        }
    }

    fn is_strict(self) -> bool {
        matches!(
            self,
            Self::SemanticMemoryStrict | Self::SemanticMemoryTurboQuantStrict
        )
    }

    fn requires_semantic_memory(self) -> bool {
        !matches!(self, Self::GlossLocal)
    }

    fn requires_turbo_quant(self) -> bool {
        matches!(
            self,
            Self::SemanticMemoryTurboQuantSafe | Self::SemanticMemoryTurboQuantStrict
        )
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct MemoryBackendProfileReceipt {
    pub profile: String,
    pub requested_backend: String,
    pub backend_used: String,
    pub strict_mode: bool,
    pub semantic_memory_auto_project: bool,
    pub turbo_quant_requested: bool,
    pub turbo_quant_active: bool,
    pub blocked: bool,
    pub next_action: Option<String>,
    pub blocking_reasons: Vec<String>,
    pub receipt_id: String,
    pub status: MemoryBackendStatus,
}

#[derive(Debug, Serialize)]
pub struct MemoryRepairWorkflowReceipt {
    pub schema: &'static str,
    pub receipt_id: String,
    pub notebook_id: String,
    pub requested_profile: String,
    pub staging_profile: String,
    pub native_dense_rebuild: Option<crate::ingestion::dense::NativeDenseRebuildReceipt>,
    pub projection_backfill: Option<crate::commands::sources::SemanticMemoryBackfillReceipt>,
    pub vector_artifact_receipt: Option<serde_json::Value>,
    pub retrieval_probe: Option<crate::commands::sources::RetrievalProbeReceipt>,
    pub configured_search_timeout_ms: u64,
    pub effective_search_timeout_ms: u64,
    pub search_timeout_adjusted: bool,
    pub retrieval_probe_elapsed_ms: Option<u64>,
    pub final_profile: MemoryBackendProfileReceipt,
    pub recorded_utc: String,
}

static MEMORY_REPAIR_WORKFLOW_GATE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

fn admit_memory_settings_change() -> Result<tokio::sync::SemaphorePermit<'static>, GlossError> {
    MEMORY_REPAIR_WORKFLOW_GATE.try_acquire().map_err(|_| {
        GlossError::Config(
            "Memory profile repair is in progress; retry settings changes after it finishes".into(),
        )
    })
}

const MEMORY_PROFILE_SETTING_KEYS: [&str; 9] = [
    features::EXPERIMENTAL_FEATURES_ENABLED,
    "memory_backend",
    "memory_backend_fallback",
    features::SEMANTIC_MEMORY_AUTO_PROJECT,
    features::SEMANTIC_MEMORY_STRICT_TESTING,
    features::FEATURE_SEMANTIC_MEMORY_TURBO_QUANT_ENABLED,
    features::SEMANTIC_MEMORY_TURBO_QUANT_REQUIRE_FRESH_ARTIFACTS,
    features::SEMANTIC_MEMORY_PROVEKV_POOL_CANDIDATES_ENABLED,
    "semantic_memory_search_timeout_ms",
];

type MemoryProfileSettingsSnapshot = Vec<(String, Option<String>)>;

fn snapshot_memory_profile_settings(
    app_db: &AppDb,
) -> Result<MemoryProfileSettingsSnapshot, GlossError> {
    MEMORY_PROFILE_SETTING_KEYS
        .iter()
        .map(|key| {
            app_db
                .get_setting(key)
                .map(|value| ((*key).to_string(), value))
        })
        .collect()
}

fn restore_memory_profile_settings(
    app_db: &AppDb,
    snapshot: &MemoryProfileSettingsSnapshot,
) -> Result<(), GlossError> {
    let refs = snapshot
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_deref()))
        .collect::<Vec<_>>();
    app_db.restore_settings_atomically(&refs)?;
    for (key, expected) in snapshot {
        if app_db.get_setting(key)? != *expected {
            return Err(GlossError::Other(format!(
                "Profile rollback read-back mismatch for {key}"
            )));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize)]
pub struct NativeFastEmbedDiagnostics {
    pub init_ok: bool,
    pub embed_one_ok: bool,
    pub model_cached: bool,
    pub dims: Option<usize>,
    pub cache_dir: String,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SemanticMemoryProviderDiagnostics {
    pub provider: String,
    pub dims: Option<usize>,
    pub dimensions: Option<usize>,
    pub model: String,
    pub probe_ok: Option<bool>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExternalToolAvailabilityReceipt {
    pub available: bool,
    pub receipt: ToolInvocationReceiptV1,
}

#[derive(Debug, Clone, Serialize)]
pub struct OptionalOllamaEmbeddingDiagnostics {
    pub configured: bool,
    pub url: Option<String>,
    pub embed_ok: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
pub struct EmbeddingDiagnosticsReceipt {
    pub native_fastembed: NativeFastEmbedDiagnostics,
    pub semantic_memory_provider: SemanticMemoryProviderDiagnostics,
    pub optional_ollama: OptionalOllamaEmbeddingDiagnostics,
    pub projection_summary: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SemanticMemoryProfileStatus {
    pub compiled_semantic_memory: bool,
    pub compiled_turbo_quant: bool,
    pub experimental_enabled: bool,
    pub semantic_memory_flag_enabled: bool,
    pub turbo_quant_flag_enabled: bool,
    pub selected_backend: String,
    pub effective_backend: String,
    pub fallback_allowed: bool,
    pub strict_testing: bool,
    pub projection_summary: Option<crate::db::notebook_db::SemanticMemoryProjectionSummary>,
    pub turbo_quant_status: Option<crate::commands::sources::VectorArtifactStatus>,
    pub next_actions: Vec<String>,
    pub blocking_reasons: Vec<String>,
}

fn scoped_projection_summary(
    state: &AppState,
    notebook_id: Option<&str>,
    source_scope: Option<SourceScope>,
) -> Result<Option<crate::db::notebook_db::SemanticMemoryProjectionSummary>, GlossError> {
    let Some(notebook_id) = notebook_id else {
        return Ok(None);
    };
    state.with_notebook_db(notebook_id, |db| {
        let resolved_scope = if let Some(scope) = source_scope {
            let sources = db.list_sources()?;
            scope.resolve(&sources)
        } else {
            let sources = db.list_sources()?;
            SourceScope::All.resolve(&sources)
        };
        db.semantic_memory_projection_summary(notebook_id, &resolved_scope)
            .map(Some)
    })
}

fn projection_ready_for_strict(
    state: &AppState,
    notebook_id: Option<&str>,
) -> Result<(bool, Vec<String>), GlossError> {
    let Some(summary) = scoped_projection_summary(state, notebook_id, None)? else {
        return Ok((
            false,
            vec!["select a notebook before enabling strict semantic-memory".to_string()],
        ));
    };
    let mut reasons = Vec::new();
    if summary.chunk_bearing_sources == 0 || summary.total_chunks == 0 {
        reasons.push("selected scope has no chunk-bearing sources".to_string());
    }
    if summary.projection_required {
        reasons.push("projection required for selected source scope".to_string());
    }
    if summary.failed_sources > 0 {
        reasons.push("one or more source projections failed".to_string());
    }
    Ok((reasons.is_empty(), reasons))
}

fn secret_setting_key(provider_type: ProviderType) -> Option<&'static str> {
    provider_type.api_key_setting_key()
}

fn provider_type_from_id(provider_id: &str) -> Result<ProviderType, GlossError> {
    ProviderType::from_id(provider_id.trim())
        .ok_or_else(|| GlossError::Config(format!("Unknown provider id '{provider_id}'")))
}

fn model_records_to_infos(records: Vec<ModelRecord>) -> Vec<ModelInfo> {
    records
        .into_iter()
        .filter(|m| m.available && !m.stale)
        .filter_map(|m| {
            ProviderType::from_id(&m.provider_id).map(|provider| ModelInfo {
                id: m.id,
                display_name: m.display_name,
                provider,
                parameter_size: m.parameter_size,
                context_window: m.context_window,
            })
        })
        .collect()
}

fn rebuild_model_registry(state: &AppState) -> Result<(), GlossError> {
    rebuild_model_registry_with_checkpoints(state, || {}, || {})
}

fn rebuild_model_registry_with_checkpoints<BeforeLock, AfterLock>(
    state: &AppState,
    before_app_db_lock: BeforeLock,
    after_app_db_lock: AfterLock,
) -> Result<(), GlossError>
where
    BeforeLock: FnOnce(),
    AfterLock: FnOnce(),
{
    // Keep the same app_db -> model_registry order as chat and Studio.
    // Both guards stay in this synchronous scope; no provider call is made.
    before_app_db_lock();
    let app_db = state
        .app_db
        .lock()
        .map_err(|e| GlossError::Other(e.to_string()))?;
    after_app_db_lock();
    let new_registry = ModelRegistry::new(&app_db, &state.secret_store)?;
    let mut registry = state
        .model_registry
        .lock()
        .map_err(|e| GlossError::Other(e.to_string()))?;
    *registry = new_registry;
    Ok(())
}

#[cfg(test)]
pub(crate) fn rebuild_model_registry_for_test<BeforeLock, AfterLock>(
    state: &AppState,
    before_app_db_lock: BeforeLock,
    after_app_db_lock: AfterLock,
) -> Result<(), GlossError>
where
    BeforeLock: FnOnce(),
    AfterLock: FnOnce(),
{
    rebuild_model_registry_with_checkpoints(state, before_app_db_lock, after_app_db_lock)
}

fn provider_console_url(id: &str) -> Option<&'static str> {
    match id {
        "openai" => Some("https://platform.openai.com/api-keys"),
        "anthropic" => Some("https://platform.claude.com/settings/keys"),
        "gemini" => Some("https://aistudio.google.com/api-keys"),
        "grok" => Some("https://console.x.ai/"),
        _ => None,
    }
}

#[tauri::command]
pub async fn open_provider_console(
    id: String,
    app_handle: tauri::AppHandle,
) -> Result<(), GlossError> {
    use tauri_plugin_opener::OpenerExt;
    let url = provider_console_url(&id)
        .ok_or_else(|| GlossError::Config("No API key console for this provider".into()))?;
    app_handle
        .opener()
        .open_url(url, None::<&str>)
        .map_err(|_| GlossError::Other("Could not open the system browser".into()))
}

#[tauri::command]
pub async fn get_providers(state: State<'_, AppState>) -> Result<Vec<Provider>, GlossError> {
    let app_db = state
        .app_db
        .lock()
        .map_err(|e| GlossError::Other(e.to_string()))?;
    let mut providers = app_db.list_providers()?;
    drop(app_db);

    for provider in &mut providers {
        if let Some(provider_type) = ProviderType::from_id(&provider.id) {
            if let Some(secret_key) = secret_setting_key(provider_type) {
                provider.has_api_key = state.secret_store.contains(secret_key)?;
            }
        }
    }

    Ok(providers)
}

#[tauri::command]
pub async fn update_provider(
    id: String,
    enabled: bool,
    base_url: Option<String>,
    api_key: Option<String>,
    state: State<'_, AppState>,
) -> Result<(), GlossError> {
    let provider_type = ProviderType::from_id(&id).ok_or_else(|| {
        GlossError::Other(format!(
            "Unrecognized provider type '{id}'; cannot update an unknown provider"
        ))
    })?;
    {
        let (allow_lan, allow_custom_cloud_endpoints, current_url) = {
            let app_db = state
                .app_db
                .lock()
                .map_err(|e| GlossError::Other(e.to_string()))?;
            let lan = lan_local_providers_allowed(&app_db);
            let allow_custom_cloud_endpoints = providers::custom_cloud_endpoints_allowed(&app_db);
            // When the caller is not setting a new base_url, validate the
            // URL that is actually stored. Without this, a previous custom
            // (un-validated) URL would silently survive a no-op update even
            // if the LAN policy has since been tightened.
            let current = if base_url.is_none() {
                app_db.get_provider_url(&id).unwrap_or(None)
            } else {
                None
            };
            (lan, allow_custom_cloud_endpoints, current)
        };
        let candidate_url = match base_url.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
            Some(value) => value.to_string(),
            None => current_url.unwrap_or_else(|| provider_type.default_base_url().to_string()),
        };
        providers::validate_provider_base_url(
            provider_type,
            &candidate_url,
            allow_lan,
            allow_custom_cloud_endpoints,
        )?;
        if let Some(secret_key) = secret_setting_key(provider_type) {
            if let Some(api_key) = api_key.as_deref() {
                state.secret_store.set(secret_key, Some(api_key))?;
            }
        }
    }

    {
        let app_db = state
            .app_db
            .lock()
            .map_err(|e| GlossError::Other(e.to_string()))?;
        app_db.update_provider(&id, enabled, base_url.as_deref())?;
    }

    rebuild_model_registry(&state)?;

    Ok(())
}

#[tauri::command]
pub async fn test_provider(
    provider_id: String,
    state: State<'_, AppState>,
) -> Result<bool, GlossError> {
    // Build provider config without holding lock across await
    let config = {
        let app_db = state
            .app_db
            .lock()
            .map_err(|e| GlossError::Other(e.to_string()))?;
        let provider_type = provider_type_from_id(&provider_id)?;
        providers::provider_config_from_db(&app_db, &state.secret_store, provider_type)?
    };

    let provider = providers::build_provider(&config, &state.secret_store)?;
    provider.health_check().await
}

/// Test whether a specific model is available on the named provider.
/// Returns (health_ok, model_found, model_available).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderModelTestResult {
    pub provider_healthy: bool,
    pub model_found: bool,
    pub model_available: bool,
    pub model_list_error: Option<String>,
    pub model_list_count: usize,
}

#[tauri::command]
pub async fn test_provider_model(
    provider_id: String,
    model_id: String,
    state: State<'_, AppState>,
) -> Result<ProviderModelTestResult, GlossError> {
    let config = {
        let app_db = state
            .app_db
            .lock()
            .map_err(|e| GlossError::Other(e.to_string()))?;
        let provider_type = provider_type_from_id(&provider_id)?;
        providers::provider_config_from_db(&app_db, &state.secret_store, provider_type)?
    };

    let provider = providers::build_provider(&config, &state.secret_store)?;

    let provider_healthy = match provider.health_check().await {
        Ok(ok) => ok,
        Err(e) => {
            return Ok(ProviderModelTestResult {
                provider_healthy: false,
                model_found: false,
                model_available: false,
                model_list_error: Some(format!("health_check: {e}")),
                model_list_count: 0,
            });
        }
    };

    let models = match provider.list_models().await {
        Ok(m) => m,
        Err(e) => {
            return Ok(ProviderModelTestResult {
                provider_healthy,
                model_found: false,
                model_available: false,
                model_list_error: Some(format!("list_models: {e}")),
                model_list_count: 0,
            });
        }
    };

    let found = models.iter().find(|m| m.id == model_id);
    let model_list_count = models.len();
    Ok(ProviderModelTestResult {
        provider_healthy,
        model_found: found.is_some(),
        model_available: found.is_some(), // list_models already filters unavailable
        model_list_error: None,
        model_list_count,
    })
}

#[tauri::command]
pub async fn refresh_models(
    provider_id: Option<String>,
    state: State<'_, AppState>,
) -> Result<Vec<ModelInfo>, GlossError> {
    let requested_provider = provider_id
        .as_deref()
        .map(provider_type_from_id)
        .transpose()?;

    // Build requested/enabled provider configs without holding lock across await
    let configs: Vec<providers::ProviderConfig> = {
        let app_db = state
            .app_db
            .lock()
            .map_err(|e| GlossError::Other(e.to_string()))?;
        let providers = app_db.list_providers()?;

        let mut cfgs = Vec::new();
        let provider_types = if let Some(provider_type) = requested_provider {
            vec![provider_type]
        } else {
            vec![
                ProviderType::Ollama,
                ProviderType::OpenAI,
                ProviderType::Anthropic,
                ProviderType::Gemini,
                ProviderType::Grok,
                ProviderType::LlamaCpp,
            ]
        };

        for provider_type in provider_types {
            let provider_row = providers
                .iter()
                .find(|provider| provider.id == provider_type.as_str());
            if provider_row.is_some_and(|provider| !provider.enabled) {
                if requested_provider.is_some() {
                    return Err(GlossError::Config(format!(
                        "Provider '{}' is disabled",
                        provider_type.as_str()
                    )));
                }
                continue;
            }

            let config =
                providers::provider_config_from_db(&app_db, &state.secret_store, provider_type)?;
            let missing_secret = provider_type.api_key_setting_key().is_some()
                && config.api_key.as_deref().unwrap_or("").is_empty();
            let missing_url = matches!(provider_type, ProviderType::LlamaCpp)
                && config.base_url.trim().is_empty();
            if missing_secret || missing_url {
                if requested_provider.is_some() {
                    return Err(GlossError::Config(format!(
                        "Provider '{}' is not fully configured",
                        provider_type.as_str()
                    )));
                }
                continue;
            }
            cfgs.push(config);
        }

        cfgs
    };

    // Fetch models from each provider (no locks held)
    let mut refreshed_models = Vec::new();
    let mut failed_providers = Vec::new();
    for config in &configs {
        let provider = providers::build_provider(config, &state.secret_store)?;
        match provider.list_models().await {
            Ok(models) => refreshed_models.extend(models),
            Err(e) => {
                tracing::warn!(
                    provider = config.provider_type.as_str(),
                    "Failed to refresh models: {}",
                    e
                );
                failed_providers.push((config.provider_type, e.to_string()));
            }
        }
    }

    // Store in DB and update registry (lock held briefly, no await)
    let available_models = {
        let app_db = state
            .app_db
            .lock()
            .map_err(|e| GlossError::Other(e.to_string()))?;
        let records = ModelRegistry::to_model_records(&refreshed_models);

        for config in &configs {
            let provider_type = config.provider_type;
            let provider_records: Vec<ModelRecord> = records
                .iter()
                .filter(|r| r.provider_id == provider_type.as_str())
                .cloned()
                .collect();
            if failed_providers
                .iter()
                .any(|(failed_type, _)| *failed_type == provider_type)
            {
                continue;
            }
            app_db.replace_models(provider_type.as_str(), &provider_records)?;
        }

        for (provider_type, error) in &failed_providers {
            app_db.mark_models_unavailable(provider_type.as_str(), error)?;
        }

        model_records_to_infos(app_db.get_all_models()?)
    };

    {
        let mut registry = state
            .model_registry
            .lock()
            .map_err(|e| GlossError::Other(e.to_string()))?;
        registry.cached_models = available_models.clone();
    }

    Ok(available_models)
}

#[tauri::command]
pub async fn get_all_models(state: State<'_, AppState>) -> Result<Vec<ModelRecord>, GlossError> {
    let app_db = state
        .app_db
        .lock()
        .map_err(|e| GlossError::Other(e.to_string()))?;
    app_db.get_all_models()
}

#[tauri::command]
pub async fn get_settings(
    state: State<'_, AppState>,
) -> Result<HashMap<String, String>, GlossError> {
    let app_db = state
        .app_db
        .lock()
        .map_err(|e| GlossError::Other(e.to_string()))?;
    let mut settings = app_db.get_settings()?;
    let providers = app_db.list_providers()?;
    drop(app_db);

    for (provider_id, setting_key, default_url) in [
        (
            "gemini",
            "gemini_base_url",
            ProviderType::Gemini.default_base_url(),
        ),
        (
            "grok",
            "grok_base_url",
            ProviderType::Grok.default_base_url(),
        ),
        (
            ProviderType::Ollama.as_str(),
            "ollama_url",
            ProviderType::Ollama.default_base_url(),
        ),
        (
            ProviderType::OpenAI.as_str(),
            "openai_base_url",
            ProviderType::OpenAI.default_base_url(),
        ),
        (
            ProviderType::Anthropic.as_str(),
            "anthropic_base_url",
            ProviderType::Anthropic.default_base_url(),
        ),
        (
            ProviderType::LlamaCpp.as_str(),
            "llamacpp_url",
            ProviderType::LlamaCpp.default_base_url(),
        ),
    ] {
        let base_url = providers
            .iter()
            .find(|provider| provider.id == provider_id)
            .and_then(|provider| provider.base_url.as_deref())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(default_url);
        settings.insert(setting_key.to_string(), base_url.to_string());
    }

    for secret_key in [
        "openai_api_key",
        "anthropic_api_key",
        "gemini_api_key",
        "grok_api_key",
    ] {
        settings.insert(secret_key.to_string(), String::new());
        settings.insert(
            format!("{secret_key}_configured"),
            if state.secret_store.contains(secret_key)? {
                "1".to_string()
            } else {
                "0".to_string()
            },
        );
    }

    Ok(settings)
}

#[tauri::command]
pub async fn run_embedding_diagnostics(
    state: State<'_, AppState>,
) -> Result<EmbeddingDiagnosticsReceipt, GlossError> {
    use crate::ingestion::embed::{candle_model_is_cached, hf_hub_cache_dir};
    use crate::ingestion::embedding_contract::NativeEmbeddingConfig;

    // Inspect the selected configuration once; diagnostics never initialize or
    // replace native state, and a missing native cache cannot block this probe.
    let (configured_provider, configured_model, config_result) = {
        let app_db = state
            .app_db
            .lock()
            .map_err(|error| GlossError::Other(error.to_string()))?;
        (
            app_db
                .get_setting("semantic_memory_embedding_provider")?
                .unwrap_or_else(|| "ollama".into()),
            app_db
                .get_setting("semantic_memory_embedding_model")?
                .unwrap_or_else(|| "bge-m3".into()),
            NativeEmbeddingConfig::read(&app_db),
        )
    };
    let ensure_current_config = |expected: &NativeEmbeddingConfig| -> Result<(), String> {
        let app_db = state.app_db.lock().map_err(|error| error.to_string())?;
        let current = NativeEmbeddingConfig::read(&app_db).map_err(|error| error.to_string())?;
        if &current != expected {
            return Err(
                "Embedding configuration changed during diagnostics; retry required".into(),
            );
        }
        Ok(())
    };

    let cache_dir = state.data_dir.join("models");
    let mut native_fastembed = NativeFastEmbedDiagnostics {
        init_ok: false,
        embed_one_ok: false,
        model_cached: candle_model_is_cached(&hf_hub_cache_dir(), &cache_dir),
        dims: None,
        cache_dir: redact_path(&cache_dir),
        error: None,
    };
    let native_probe = (|| -> Result<usize, String> {
        let config = config_result.as_ref().map_err(|error| error.to_string())?;
        let service = state
            .embedder
            .read()
            .map_err(|error| error.to_string())?
            .as_ref()
            .cloned()
            .ok_or_else(|| {
                "Native embedding backend is not initialized; its cache was not changed by diagnostics"
                    .to_string()
            })?;
        if service.configured_identity.as_ref() != Some(config) {
            return Err("Native embedding cache belongs to a previous configuration; rebuild the native index to initialize the selected backend".into());
        }
        let _inference = state
            .try_native_inference()
            .map_err(|error| error.to_string())?;
        ensure_current_config(config)?;
        native_fastembed.init_ok = true;
        let dimensions = service.dims();
        // A synchronous worker scope retains the permits until actual completion.
        tokio::task::block_in_place(|| service.embed_one("gloss embedding diagnostics"))
            .map_err(|error| error.to_string())?;
        ensure_current_config(config)?;
        Ok(dimensions)
    })();
    match native_probe {
        Ok(dimensions) => {
            native_fastembed.embed_one_ok = true;
            native_fastembed.dims = Some(dimensions);
        }
        Err(error) => native_fastembed.error = Some(error),
    }

    let mut semantic_memory_provider = SemanticMemoryProviderDiagnostics {
        provider: configured_provider.clone(),
        dims: None,
        dimensions: None,
        model: configured_model,
        probe_ok: None,
        error: None,
    };
    let mut optional_ollama = OptionalOllamaEmbeddingDiagnostics {
        configured: configured_provider == "ollama",
        url: config_result
            .as_ref()
            .ok()
            .and_then(|config| (config.provider == "ollama").then(|| config.url.clone())),
        embed_ok: None,
    };
    match config_result.as_ref() {
        Err(error) => {
            semantic_memory_provider.probe_ok = Some(false);
            semantic_memory_provider.error = Some(error.to_string());
        }
        Ok(config) if config.provider == "ollama" => {
            let semantic_probe = (|| -> Result<usize, String> {
                let _inference = state
                    .try_native_inference()
                    .map_err(|error| error.to_string())?;
                ensure_current_config(config)?;
                // Only a successful strict embedding response proves inference;
                // /api/show metadata must never promote a failed embedding probe.
                let client = crate::ingestion::embedding_contract::ollama_client(
                    &config.url,
                    &config.model,
                    config.timeout_secs,
                    config.allow_lan,
                )
                .map_err(|error| error.to_string())?;
                let vectors = crate::ingestion::embedding_contract::ollama_embed_sync(
                    &client,
                    &config.url,
                    &config.model,
                    &["gloss semantic embedding diagnostics"],
                )
                .map_err(|error| error.to_string())?;
                let dimensions = vectors
                    .first()
                    .map(Vec::len)
                    .ok_or_else(|| "Embedding probe returned no vector".to_string())?;
                ensure_current_config(config)?;
                Ok(dimensions)
            })();
            semantic_memory_provider.probe_ok = Some(semantic_probe.is_ok());
            optional_ollama.embed_ok = Some(semantic_probe.is_ok());
            match semantic_probe {
                Ok(dimensions) => {
                    semantic_memory_provider.dims = Some(dimensions);
                    semantic_memory_provider.dimensions = Some(dimensions);
                }
                Err(error) => semantic_memory_provider.error = Some(error),
            }
        }
        Ok(config) if matches!(config.provider.as_str(), "fastembed" | "native") => {
            // These are declared model dimensions, not a successful inference
            // probe; testing must not initialize or download a local model.
            semantic_memory_provider.model =
                crate::memory::semantic_memory_adapter::FASTEMBED_MODEL_NAME.into();
            semantic_memory_provider.dims =
                Some(crate::memory::semantic_memory_adapter::FASTEMBED_DIMENSIONS);
            semantic_memory_provider.dimensions = semantic_memory_provider.dims;
        }
        Ok(_) => {
            semantic_memory_provider.probe_ok = Some(false);
            semantic_memory_provider.error = Some("Unsupported embedding provider".into());
        }
    }

    Ok(EmbeddingDiagnosticsReceipt {
        native_fastembed,
        semantic_memory_provider,
        optional_ollama,
        projection_summary: None,
    })
}

#[tauri::command]
pub async fn select_chat_model(
    provider_id: String,
    model_id: String,
    state: State<'_, AppState>,
) -> Result<(), GlossError> {
    let app_db = state
        .app_db
        .lock()
        .map_err(|e| GlossError::Other(e.to_string()))?;
    app_db.select_chat_model(&provider_id, &model_id)
}

#[tauri::command]
pub async fn update_embedding_settings(
    config: crate::settings_contract::EmbeddingSettings,
    state: State<'_, AppState>,
) -> Result<Vec<String>, GlossError> {
    // A failed profile repair must not roll back a newer acknowledged Apply.
    let _settings_guard = admit_memory_settings_change()?;
    let app_db = state
        .app_db
        .lock()
        .map_err(|e| GlossError::Other(e.to_string()))?;
    let notebooks = app_db.list_notebooks()?;
    if !crate::settings_contract::save_embedding_settings(&app_db, &config)? {
        return Ok(Vec::new());
    }
    // Fence configuration and invalidation against in-flight publication.
    // Resolve pool paths from this locked snapshot, never re-lock AppDb inside it.
    let mut warnings = Vec::new();
    for notebook in notebooks {
        let result = state
            .notebook_pools
            .get_or_create(&notebook.id, || {
                Ok(std::path::PathBuf::from(&notebook.directory).join("notebook.db"))
            })
            .and_then(|pool| {
                pool.write(crate::settings_contract::invalidate_existing_embedding_indexes)
            });
        if let Err(error) = result {
            warnings.push(format!("Notebook {}: {error}", notebook.id));
        }
    }
    drop(app_db);
    Ok(warnings)
}

#[tauri::command]
pub async fn update_setting(
    key: String,
    value: String,
    state: State<'_, AppState>,
) -> Result<(), GlossError> {
    let _settings_guard = if MEMORY_PROFILE_SETTING_KEYS.contains(&key.as_str()) {
        Some(admit_memory_settings_change()?)
    } else {
        None
    };
    if matches!(key.as_str(), "default_model" | "default_provider") {
        return Err(GlossError::Config(
            "Use select_chat_model to update provider and model atomically".into(),
        ));
    }
    if crate::settings_contract::requires_atomic_embedding_update(&key) {
        return Err(GlossError::Config(
            "Apply the complete embedding configuration together".into(),
        ));
    }
    if key.starts_with("feature_") || key == features::EXPERIMENTAL_FEATURES_ENABLED {
        return Err(GlossError::Config(
            "Use update_feature_flag for feature settings".into(),
        ));
    }
    if key == "summary_mode" {
        return Err(GlossError::Config(
            "Use the dedicated summary queue control".into(),
        ));
    }
    if key == "theme" {
        return Err(GlossError::Config(
            "Theme is managed by appearance controls on this device".into(),
        ));
    }
    /// Known setting keys that may be written via update_setting.
    const KNOWN_SETTINGS: &[&str] = &[
        "summary_mode",
        "summary_model",
        "vision_model",
        "theme",
        "default_model",
        "default_provider",
        "memory_backend",
        "memory_backend_fallback",
        "allow_lan_local_providers",
        "allow_custom_cloud_endpoints",
        "chunk_target_tokens",
        "semantic_memory_auto_project",
        "semantic_memory_turbo_quant_require_fresh_artifacts",
        "semantic_memory_strict_testing",
        "semantic_memory_embedding_provider",
        "semantic_memory_embedding_url",
        "semantic_memory_embedding_model",
        "semantic_memory_embedding_timeout_secs",
        "semantic_memory_search_timeout_ms",
        "semantic_memory_provekv_pool_candidates_enabled",
        "generation_temperature",
        "generation_top_p",
        "generation_top_k",
        "generation_min_p",
        "generation_repeat_penalty",
        // Feature flags
        "experimental_features_enabled",
        "feature_semantic_memory_preview_enabled",
        "feature_semantic_memory_turbo_quant_enabled",
        "feature_chat_diagnostics_enabled",
        "feature_provider_smoke_tools_enabled",
        "feature_advanced_retrieval_controls_enabled",
        "feature_index_replay_tools_enabled",
        "feature_package_release_panel_enabled",
        "feature_vision_jobs_enabled",
        "feature_video_import_enabled",
        "feature_background_summaries_enabled",
        "feature_external_tools_enabled",
        "feature_local_rag_enabled",
        "feature_source_scope_enabled",
        "fastembed_download_consent",
    ];

    let is_known = KNOWN_SETTINGS.contains(&key.as_str())
        || matches!(key.as_str(), "openai_api_key" | "anthropic_api_key");

    if !is_known {
        return Err(GlossError::Config(format!(
            "Unrecognized setting key '{key}'"
        )));
    }

    if matches!(
        key.as_str(),
        "ollama_url" | "openai_base_url" | "anthropic_base_url" | "llamacpp_url"
    ) {
        return Err(GlossError::Config(format!(
            "Provider URL setting '{key}' is read from the provider table; use update_provider"
        )));
    }

    if matches!(key.as_str(), "openai_api_key" | "anthropic_api_key") {
        state.secret_store.set(&key, Some(&value))?;
        let app_db = state
            .app_db
            .lock()
            .map_err(|e| GlossError::Other(e.to_string()))?;
        app_db.set_setting(&key, "")?;
        drop(app_db);
        rebuild_model_registry(&state)?;
        return Ok(());
    }

    {
        let app_db = state
            .app_db
            .lock()
            .map_err(|e| GlossError::Other(e.to_string()))?;
        features::validate_setting_update(&app_db, &key, &value)?;
        if matches!(key.as_str(), "summary_model" | "vision_model") {
            let model_id = if value.is_empty() {
                if app_db.get_setting("default_provider")?.as_deref() != Some("ollama") {
                    return Err(GlossError::Config(
                        "Choose an Ollama background model instead of the current chat provider"
                            .into(),
                    ));
                }
                app_db.get_setting("default_model")?.unwrap_or_default()
            } else {
                value.clone()
            };
            if !app_db
                .list_providers()?
                .iter()
                .any(|provider| provider.id == "ollama" && provider.enabled)
            {
                return Err(GlossError::Config(
                    "Enable Ollama before selecting a background model".into(),
                ));
            }
            let model = app_db
                .get_all_models()?
                .into_iter()
                .find(|model| {
                    model.id == model_id
                        && model.provider_id == "ollama"
                        && model.available
                        && !model.stale
                })
                .ok_or_else(|| {
                    GlossError::Config(
                        "Select an available Ollama model for background jobs".into(),
                    )
                })?;
            if key == "vision_model" && !crate::commands::sources::has_vision_capability(&model) {
                return Err(GlossError::Config(
                    "Select a vision-capable Ollama model".into(),
                ));
            }
        }
        app_db.set_setting(&key, &value)?;
    }
    Ok(())
}

#[tauri::command]
pub async fn get_feature_flags(
    state: State<'_, AppState>,
) -> Result<Vec<FeatureFlagStatus>, GlossError> {
    let app_db = state
        .app_db
        .lock()
        .map_err(|e| GlossError::Other(e.to_string()))?;
    features::feature_flag_statuses(&app_db)
}

#[tauri::command]
pub async fn update_feature_flag(
    id: String,
    enabled: bool,
    state: State<'_, AppState>,
) -> Result<Vec<FeatureFlagStatus>, GlossError> {
    let _settings_guard = admit_memory_settings_change()?;
    let app_db = state
        .app_db
        .lock()
        .map_err(|e| GlossError::Other(e.to_string()))?;
    features::update_feature_flag(&app_db, &id, enabled)?;
    features::feature_flag_statuses(&app_db)
}

#[tauri::command]
pub async fn set_memory_backend_profile(
    profile: String,
    notebook_id: Option<String>,
    state: State<'_, AppState>,
) -> Result<MemoryBackendProfileReceipt, GlossError> {
    let _settings_guard = admit_memory_settings_change()?;
    set_memory_backend_profile_inner(profile, notebook_id, state).await
}

async fn set_memory_backend_profile_inner(
    profile: String,
    notebook_id: Option<String>,
    state: State<'_, AppState>,
) -> Result<MemoryBackendProfileReceipt, GlossError> {
    let profile = MemoryProfile::parse(&profile)?;
    let normalized = profile.id().to_string();
    let mut blocked = false;
    let mut next_action = None;
    let mut blocking_reasons = Vec::new();

    if profile.requires_semantic_memory() && !cfg!(feature = "semantic-memory-backend") {
        blocked = true;
        next_action = Some("rebuild_with_semantic_memory_backend".to_string());
        blocking_reasons.push(
            "semantic-memory profile requires the semantic-memory-backend build feature"
                .to_string(),
        );
    }

    if profile.requires_turbo_quant() && !cfg!(feature = "semantic-memory-turbo-quant") {
        blocked = true;
        next_action = Some("rebuild_with_semantic_memory_turbo_quant".to_string());
        blocking_reasons.push(
            "TurboQuant profile requires the semantic-memory-turbo-quant build feature".to_string(),
        );
    }

    if profile.is_strict() && !blocked {
        let (ready, reasons) = projection_ready_for_strict(&state, notebook_id.as_deref())?;
        if !ready {
            blocked = true;
            next_action = Some("run_projection_backfill".to_string());
            blocking_reasons = reasons;
        }
    }
    if profile.is_strict() && profile.requires_turbo_quant() && !blocked {
        if let Some(notebook_id) = notebook_id.clone() {
            let tq_status = crate::commands::sources::semantic_memory_vector_artifact_status(
                notebook_id,
                state.clone(),
            )
            .await?;
            if !tq_status.turbo_quant_proof_ready() {
                blocked = true;
                next_action =
                    Some("run_retrieval_probe_and_rebuild_turbo_quant_artifacts".to_string());
                blocking_reasons.push(
                    "TurboQuant strict mode requires fresh artifact digest/generation and exact rerank proof"
                        .to_string(),
                );
            }
        } else {
            blocked = true;
            next_action = Some("select_notebook".to_string());
            blocking_reasons.push(
                "TurboQuant strict mode requires a notebook-scoped probe receipt".to_string(),
            );
        }
    }

    if blocked {
        let semantic_memory_auto_project = {
            let app_db = state
                .app_db
                .lock()
                .map_err(|e| GlossError::Other(e.to_string()))?;
            super::chat::setting_is_enabled(
                app_db.get_setting(features::SEMANTIC_MEMORY_AUTO_PROJECT)?,
            )
        };
        let status = crate::commands::sources::memory_backend_status(notebook_id, state).await?;
        return Ok(MemoryBackendProfileReceipt {
            profile: normalized,
            requested_backend: status.backend_id.clone(),
            backend_used: status.backend_used.clone(),
            strict_mode: false,
            semantic_memory_auto_project,
            turbo_quant_requested: profile.requires_turbo_quant(),
            turbo_quant_active: false,
            blocked,
            next_action,
            blocking_reasons,
            receipt_id: uuid::Uuid::new_v4().to_string(),
            status,
        });
    }

    let (requested_backend, strict_mode, semantic_memory_auto_project, turbo_quant_requested) = {
        let app_db = state
            .app_db
            .lock()
            .map_err(|e| GlossError::Other(e.to_string()))?;

        match profile {
            MemoryProfile::GlossLocal => {
                app_db.set_settings_atomically(&[
                    (features::EXPERIMENTAL_FEATURES_ENABLED, "false"),
                    ("memory_backend", features::MEMORY_BACKEND_GLOSS_LOCAL),
                    ("memory_backend_fallback", "true"),
                    (features::SEMANTIC_MEMORY_AUTO_PROJECT, "false"),
                    (features::SEMANTIC_MEMORY_STRICT_TESTING, "false"),
                    (
                        features::FEATURE_SEMANTIC_MEMORY_TURBO_QUANT_ENABLED,
                        "false",
                    ),
                    (
                        features::SEMANTIC_MEMORY_TURBO_QUANT_REQUIRE_FRESH_ARTIFACTS,
                        "true",
                    ),
                    (
                        features::SEMANTIC_MEMORY_PROVEKV_POOL_CANDIDATES_ENABLED,
                        "false",
                    ),
                ])?;
            }
            MemoryProfile::SemanticMemorySafe => {
                app_db.set_settings_atomically(&[
                    (
                        "memory_backend",
                        features::MEMORY_BACKEND_SEMANTIC_MEMORY_PREVIEW,
                    ),
                    ("memory_backend_fallback", "true"),
                    (features::SEMANTIC_MEMORY_AUTO_PROJECT, "true"),
                    (features::SEMANTIC_MEMORY_STRICT_TESTING, "false"),
                    (
                        features::FEATURE_SEMANTIC_MEMORY_TURBO_QUANT_ENABLED,
                        "false",
                    ),
                    (
                        features::SEMANTIC_MEMORY_TURBO_QUANT_REQUIRE_FRESH_ARTIFACTS,
                        "true",
                    ),
                    (
                        features::SEMANTIC_MEMORY_PROVEKV_POOL_CANDIDATES_ENABLED,
                        "false",
                    ),
                ])?;
            }
            MemoryProfile::SemanticMemoryStrict => {
                app_db.set_settings_atomically(&[
                    (
                        "memory_backend",
                        features::MEMORY_BACKEND_SEMANTIC_MEMORY_PREVIEW,
                    ),
                    ("memory_backend_fallback", "false"),
                    (features::SEMANTIC_MEMORY_AUTO_PROJECT, "true"),
                    (features::SEMANTIC_MEMORY_STRICT_TESTING, "true"),
                    (
                        features::FEATURE_SEMANTIC_MEMORY_TURBO_QUANT_ENABLED,
                        "false",
                    ),
                    (
                        features::SEMANTIC_MEMORY_TURBO_QUANT_REQUIRE_FRESH_ARTIFACTS,
                        "true",
                    ),
                    (
                        features::SEMANTIC_MEMORY_PROVEKV_POOL_CANDIDATES_ENABLED,
                        "false",
                    ),
                ])?;
            }
            MemoryProfile::SemanticMemoryTurboQuantSafe => {
                app_db.set_settings_atomically(&[
                    (
                        "memory_backend",
                        features::MEMORY_BACKEND_SEMANTIC_MEMORY_PREVIEW,
                    ),
                    ("memory_backend_fallback", "true"),
                    (features::SEMANTIC_MEMORY_AUTO_PROJECT, "true"),
                    (features::SEMANTIC_MEMORY_STRICT_TESTING, "false"),
                    (
                        features::FEATURE_SEMANTIC_MEMORY_TURBO_QUANT_ENABLED,
                        "true",
                    ),
                    (
                        features::SEMANTIC_MEMORY_TURBO_QUANT_REQUIRE_FRESH_ARTIFACTS,
                        "true",
                    ),
                    (
                        features::SEMANTIC_MEMORY_PROVEKV_POOL_CANDIDATES_ENABLED,
                        "false",
                    ),
                ])?;
            }
            MemoryProfile::SemanticMemoryTurboQuantStrict => {
                app_db.set_settings_atomically(&[
                    (
                        "memory_backend",
                        features::MEMORY_BACKEND_SEMANTIC_MEMORY_PREVIEW,
                    ),
                    ("memory_backend_fallback", "false"),
                    (features::SEMANTIC_MEMORY_AUTO_PROJECT, "true"),
                    (features::SEMANTIC_MEMORY_STRICT_TESTING, "true"),
                    (
                        features::FEATURE_SEMANTIC_MEMORY_TURBO_QUANT_ENABLED,
                        "true",
                    ),
                    (
                        features::SEMANTIC_MEMORY_TURBO_QUANT_REQUIRE_FRESH_ARTIFACTS,
                        "true",
                    ),
                    (
                        features::SEMANTIC_MEMORY_PROVEKV_POOL_CANDIDATES_ENABLED,
                        "false",
                    ),
                ])?;
            }
        }

        let requested_backend = app_db
            .get_setting("memory_backend")?
            .unwrap_or_else(|| features::MEMORY_BACKEND_GLOSS_LOCAL.to_string());
        let strict_mode =
            !super::chat::setting_is_enabled(app_db.get_setting("memory_backend_fallback")?);
        let semantic_memory_auto_project = super::chat::setting_is_enabled(
            app_db.get_setting(features::SEMANTIC_MEMORY_AUTO_PROJECT)?,
        );
        let turbo_quant_requested = requested_backend
            == features::MEMORY_BACKEND_SEMANTIC_MEMORY_PREVIEW
            && features::turbo_quant_requested(&app_db)?;
        (
            requested_backend,
            strict_mode,
            semantic_memory_auto_project,
            turbo_quant_requested,
        )
    };

    let status =
        crate::commands::sources::memory_backend_status(notebook_id.clone(), state.clone()).await?;
    let turbo_quant_active = if turbo_quant_requested {
        if let Some(notebook_id) = notebook_id {
            crate::commands::sources::semantic_memory_vector_artifact_status(notebook_id, state)
                .await?
                .turbo_quant_effective()
        } else {
            false
        }
    } else {
        false
    };
    Ok(MemoryBackendProfileReceipt {
        profile: normalized,
        requested_backend,
        backend_used: status.backend_used.clone(),
        strict_mode,
        semantic_memory_auto_project,
        turbo_quant_requested,
        turbo_quant_active,
        receipt_id: uuid::Uuid::new_v4().to_string(),
        blocked,
        next_action,
        blocking_reasons,
        status,
    })
}

#[tauri::command]
pub async fn repair_and_set_memory_profile(
    profile: String,
    notebook_id: String,
    state: State<'_, AppState>,
    app_handle: tauri::AppHandle,
) -> Result<MemoryRepairWorkflowReceipt, GlossError> {
    let _workflow_guard = MEMORY_REPAIR_WORKFLOW_GATE
        .acquire()
        .await
        .map_err(|error| GlossError::Other(format!("Memory repair gate closed: {error}")))?;
    let workflow_receipt_id = uuid::Uuid::new_v4().to_string();

    let requested = MemoryProfile::parse(&profile)?;
    let requested_profile = requested.id().to_string();
    let (configured_search_timeout_ms, embedding_timeout_secs) = {
        let app_db = state
            .app_db
            .lock()
            .map_err(|error| GlossError::Other(error.to_string()))?;
        (
            app_db
                .get_setting("semantic_memory_search_timeout_ms")?
                .and_then(|value| value.parse::<u64>().ok())
                .unwrap_or(crate::settings_contract::DEFAULT_SEMANTIC_SEARCH_TIMEOUT_MS),
            app_db
                .get_setting("semantic_memory_embedding_timeout_secs")?
                .and_then(|value| value.parse::<u64>().ok())
                .unwrap_or(10),
        )
    };
    if requested == MemoryProfile::GlossLocal {
        let final_profile = set_memory_backend_profile_inner(
            requested_profile.clone(),
            Some(notebook_id.clone()),
            state,
        )
        .await?;
        return Ok(MemoryRepairWorkflowReceipt {
            schema: "MemoryRepairWorkflowReceiptV1",
            receipt_id: workflow_receipt_id,
            notebook_id,
            requested_profile: requested_profile.clone(),
            staging_profile: requested_profile,
            native_dense_rebuild: None,
            projection_backfill: None,
            vector_artifact_receipt: None,
            retrieval_probe: None,
            configured_search_timeout_ms,
            effective_search_timeout_ms: configured_search_timeout_ms,
            search_timeout_adjusted: false,
            retrieval_probe_elapsed_ms: None,
            final_profile,
            recorded_utc: crate::time_compat::now_rfc3339(),
        });
    }

    let snapshot = {
        let app_db = state
            .app_db
            .lock()
            .map_err(|error| GlossError::Other(error.to_string()))?;
        snapshot_memory_profile_settings(&app_db)?
    };
    let staging_profile = if requested.requires_turbo_quant() {
        MemoryProfile::SemanticMemoryTurboQuantSafe
    } else {
        MemoryProfile::SemanticMemorySafe
    };
    let staging_profile_id = staging_profile.id().to_string();

    let workflow = async {
        let staging = set_memory_backend_profile_inner(
            staging_profile_id.clone(),
            Some(notebook_id.clone()),
            state.clone(),
        )
        .await?;
        if staging.blocked {
            return Err(GlossError::Config(format!(
                "Memory repair staging profile is blocked: {}",
                staging.blocking_reasons.join(", ")
            )));
        }

        let (needs_native_rebuild, needs_projection_backfill, total_chunks) =
            state.with_notebook_db(&notebook_id, |db| {
                let sources = db.list_sources()?;
                let resolved = SourceScope::All.resolve(&sources);
                let coverage = db.retrieval_coverage(&resolved)?;
                let native_metadata = db.embedding_index_metadata(
                    crate::db::notebook_db::NATIVE_HNSW_INDEX_ID,
                )?;
                let semantic_metadata = db.embedding_index_metadata(
                    crate::db::notebook_db::SEMANTIC_MEMORY_INDEX_ID,
                )?;
                let projection =
                    db.semantic_memory_projection_summary(&notebook_id, &resolved)?;
                Ok((
                    coverage.total_chunks > 0
                        && (coverage.missing_embeddings > 0
                            || native_metadata
                                .as_ref()
                                .is_none_or(|metadata| metadata.status != "ready")),
                    coverage.total_chunks > 0
                        && (projection.projection_required
                            || projection.failed_sources > 0
                            || projection.stale_sources > 0
                            || semantic_metadata
                                .as_ref()
                                .is_none_or(|metadata| metadata.status != "ready")),
                    coverage.total_chunks,
                ))
            })?;

        let native_dense_rebuild = if needs_native_rebuild {
            Some(
                crate::commands::sources::native_dense_rebuild(
                    notebook_id.clone(),
                    app_handle.clone(),
                )
                .await?,
            )
        } else {
            None
        };

        let projection_backfill = if needs_projection_backfill {
            let receipt = crate::commands::sources::semantic_memory_backfill_notebook(
                notebook_id.clone(),
                state.clone(),
            )
            .await?;
            if receipt.failed_sources > 0
                || receipt.stale_sources > 0
                || receipt.projection_summary.projection_required
            {
                return Err(GlossError::Config(format!(
                    "Projection backfill left {} failed and {} stale sources",
                    receipt.failed_sources, receipt.stale_sources
                )));
            }
            Some(receipt)
        } else {
            None
        };
        let mut vector_artifact_receipt = projection_backfill
            .as_ref()
            .and_then(|receipt| receipt.vector_artifact_receipt.clone());

        if requested.requires_turbo_quant() {
            let artifact_status =
                crate::commands::sources::semantic_memory_vector_artifact_status(
                    notebook_id.clone(),
                    state.clone(),
                )
                .await?;
            if artifact_status.artifact_generation_id.is_none()
                || artifact_status.vector_artifact_manifest_digest.is_none()
                || artifact_status.vector_artifact_missing_count > 0
                || artifact_status.vector_artifact_stale_count > 0
            {
                vector_artifact_receipt =
                    crate::commands::sources::semantic_memory_rebuild_vector_artifacts(
                        notebook_id.clone(),
                        state.clone(),
                    )
                    .await?;
            }
        }

        let (retrieval_probe, retrieval_probe_elapsed_ms) = if total_chunks > 0 {
            let probe_started = Instant::now();
            let receipt = crate::commands::sources::run_retrieval_probe(
                notebook_id.clone(),
                "Verify semantic memory readiness for this notebook".to_string(),
                SourceScope::All,
                Some(8),
                state.clone(),
            )
            .await?;
            let elapsed_ms = u64::try_from(probe_started.elapsed().as_millis()).unwrap_or(u64::MAX);
            if receipt.backend_used != crate::memory::MEMORY_BACKEND_SEMANTIC_MEMORY_PREVIEW
                || receipt.vector_candidates == 0
                || receipt.fallback_used
            {
                return Err(GlossError::Config(format!(
                    "Semantic retrieval proof failed: backend={}, vector_candidates={}, fallback_used={}",
                    receipt.backend_used, receipt.vector_candidates, receipt.fallback_used
                )));
            }
            (Some(receipt), Some(elapsed_ms))
        } else {
            (None, None)
        };

        let effective_search_timeout_ms = crate::settings_contract::proven_semantic_search_timeout_ms(
            configured_search_timeout_ms,
            embedding_timeout_secs,
            retrieval_probe_elapsed_ms.unwrap_or_default(),
            requested.requires_turbo_quant(),
        );
        let search_timeout_adjusted = effective_search_timeout_ms != configured_search_timeout_ms;
        if search_timeout_adjusted {
            let value = effective_search_timeout_ms.to_string();
            let app_db = state
                .app_db
                .lock()
                .map_err(|error| GlossError::Other(error.to_string()))?;
            crate::settings_contract::validate_search_timeout_for_current_embedding(&app_db, &value)?;
            app_db.set_setting("semantic_memory_search_timeout_ms", &value)?;
            if app_db
                .get_setting("semantic_memory_search_timeout_ms")?
                .as_deref()
                != Some(value.as_str())
            {
                return Err(GlossError::Other(
                    "Semantic search timeout read-back mismatch".to_string(),
                ));
            }
        }

        if requested.requires_turbo_quant() {
            let tq_status = crate::commands::sources::semantic_memory_vector_artifact_status(
                notebook_id.clone(),
                state.clone(),
            )
            .await?;
            if !tq_status.turbo_quant_proof_ready() {
                return Err(GlossError::Config(
                    "TurboQuant artifacts or exact-rerank probe are not current".to_string(),
                ));
            }
        }

        let final_profile = set_memory_backend_profile_inner(
            requested_profile.clone(),
            Some(notebook_id.clone()),
            state.clone(),
        )
        .await?;
        if final_profile.blocked {
            return Err(GlossError::Config(format!(
                "Memory repair did not satisfy the requested profile: {}",
                final_profile.blocking_reasons.join(", ")
            )));
        }

        Ok(MemoryRepairWorkflowReceipt {
            schema: "MemoryRepairWorkflowReceiptV1",
            receipt_id: workflow_receipt_id.clone(),
            notebook_id: notebook_id.clone(),
            requested_profile: requested_profile.clone(),
            staging_profile: staging_profile_id.clone(),
            native_dense_rebuild,
            projection_backfill,
            vector_artifact_receipt,
            retrieval_probe,
            configured_search_timeout_ms,
            effective_search_timeout_ms,
            search_timeout_adjusted,
            retrieval_probe_elapsed_ms,
            final_profile,
            recorded_utc: crate::time_compat::now_rfc3339(),
        })
    }
    .await;

    match workflow {
        Ok(receipt) => Ok(receipt),
        Err(error) => {
            let restore = (|| -> Result<(), GlossError> {
                let app_db = state
                    .app_db
                    .lock()
                    .map_err(|lock_error| GlossError::Other(lock_error.to_string()))?;
                restore_memory_profile_settings(&app_db, &snapshot)
            })();
            if let Err(restore_error) = restore {
                return Err(GlossError::Other(format!(
                    "{error}; profile rollback also failed: {restore_error}"
                )));
            }
            Err(GlossError::Config(format!(
                "MemoryRepairWorkflowReceiptV1 {} failed; previous profile restored: {error}",
                workflow_receipt_id
            )))
        }
    }
}

#[tauri::command]
pub async fn get_semantic_memory_profile_status(
    notebook_id: Option<String>,
    source_scope: Option<SourceScope>,
    state: State<'_, AppState>,
) -> Result<SemanticMemoryProfileStatus, GlossError> {
    let (
        experimental_enabled,
        semantic_memory_flag_enabled,
        turbo_quant_flag_enabled,
        selected_backend,
        fallback_allowed,
        strict_testing,
    ) = {
        let app_db = state
            .app_db
            .lock()
            .map_err(|e| GlossError::Other(e.to_string()))?;
        let selected_backend = app_db
            .get_setting("memory_backend")?
            .unwrap_or_else(|| features::MEMORY_BACKEND_GLOSS_LOCAL.to_string());
        (
            super::chat::setting_is_enabled(
                app_db.get_setting(features::EXPERIMENTAL_FEATURES_ENABLED)?,
            ),
            selected_backend == features::MEMORY_BACKEND_SEMANTIC_MEMORY_PREVIEW,
            features::turbo_quant_requested(&app_db)?,
            selected_backend,
            super::chat::setting_is_enabled(app_db.get_setting("memory_backend_fallback")?),
            super::chat::setting_is_enabled(
                app_db.get_setting(features::SEMANTIC_MEMORY_STRICT_TESTING)?,
            ),
        )
    };
    let projection_summary =
        scoped_projection_summary(&state, notebook_id.as_deref(), source_scope)?;
    let turbo_quant_status = if let Some(id) = notebook_id.clone() {
        Some(
            crate::commands::sources::semantic_memory_vector_artifact_status(id, state.clone())
                .await?,
        )
    } else {
        None
    };
    let backend_status =
        crate::commands::sources::memory_backend_status(notebook_id.clone(), state).await?;

    let mut next_actions = Vec::new();
    let mut blocking_reasons = Vec::new();
    if projection_summary
        .as_ref()
        .is_some_and(|summary| summary.projection_required)
    {
        next_actions.push("run_projection_backfill".to_string());
        blocking_reasons.push("projection required for selected source scope".to_string());
    }
    if selected_backend == features::MEMORY_BACKEND_SEMANTIC_MEMORY_PREVIEW
        && turbo_quant_flag_enabled
        && turbo_quant_status.as_ref().is_some_and(|status| {
            status.artifact_generation_id.is_none()
                || status.vector_artifact_manifest_digest.is_none()
                || !status.exact_rerank
                || status.exact_rerank_count == 0
        })
    {
        next_actions.push("rebuild_turbo_quant_artifacts_and_run_retrieval_probe".to_string());
        blocking_reasons.push("TurboQuant strict proof is not fresh".to_string());
    }

    Ok(SemanticMemoryProfileStatus {
        compiled_semantic_memory: cfg!(feature = "semantic-memory-backend"),
        compiled_turbo_quant: cfg!(feature = "semantic-memory-turbo-quant"),
        experimental_enabled,
        semantic_memory_flag_enabled,
        turbo_quant_flag_enabled,
        selected_backend,
        effective_backend: backend_status.backend_used,
        fallback_allowed,
        strict_testing,
        projection_summary,
        turbo_quant_status,
        next_actions,
        blocking_reasons,
    })
}

/// Check availability of external tools (ffmpeg, etc.) with invocation receipts.
#[tauri::command]
pub async fn check_external_tools(
) -> Result<HashMap<String, ExternalToolAvailabilityReceipt>, GlossError> {
    let mut tools = HashMap::new();

    for tool in ["ffmpeg", "ffprobe"] {
        let receipt = run_tool_status_receipt(
            tool,
            "settings_availability_probe",
            &["-version"],
            std::time::Duration::from_secs(3),
        )
        .await
        .map_err(|e| GlossError::Other(e.to_string()))?;
        tools.insert(
            tool.to_string(),
            ExternalToolAvailabilityReceipt {
                available: receipt.success,
                receipt,
            },
        );
    }

    Ok(tools)
}

pub fn embedded_assets(app: &tauri::AppHandle) -> crate::bridge_server::AssetFn {
    use std::sync::Arc;
    let resolver = app.asset_resolver();
    Arc::new(move |path: &str| {
        resolver
            .get(path.to_string())
            .map(|a| (a.bytes.to_vec(), a.mime_type.to_string()))
    })
}

#[tauri::command]
pub async fn bridge_status(
    state: State<'_, AppState>,
) -> Result<crate::bridge_control::BridgeStatus, GlossError> {
    let app_db = state
        .app_db
        .lock()
        .map_err(|e| GlossError::Other(e.to_string()))?;
    Ok(crate::bridge_control::status(&app_db))
}

#[tauri::command]
pub async fn bridge_set_enabled(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    enabled: bool,
) -> Result<crate::bridge_control::BridgeStatus, GlossError> {
    let app_db = state
        .app_db
        .lock()
        .map_err(|e| GlossError::Other(e.to_string()))?;
    if enabled {
        crate::bridge_control::enable(&app_db, &state.data_dir, embedded_assets(&app))
    } else {
        crate::bridge_control::disable(&app_db)
    }
    .map_err(GlossError::Other)
}

#[tauri::command]
pub async fn bridge_offer_pairing(
    name: String,
    state: State<'_, AppState>,
) -> Result<crate::bridge_control::PairingOffer, GlossError> {
    let app_db = state
        .app_db
        .lock()
        .map_err(|e| GlossError::Other(e.to_string()))?;
    crate::bridge_control::offer_pairing(&app_db, &name).map_err(GlossError::Other)
}

#[tauri::command]
pub async fn bridge_list_devices() -> Result<Vec<String>, GlossError> {
    let shared = crate::bridge_control::shared_devices().map_err(GlossError::Other)?;
    let reg = shared
        .read()
        .map_err(|_| GlossError::Other("device registry lock poisoned".into()))?;
    Ok(reg.devices.iter().map(|d| d.name.clone()).collect())
}

#[tauri::command]
pub async fn bridge_revoke_device(name: String) -> Result<bool, GlossError> {
    crate::bridge_control::revoke(&name).map_err(GlossError::Other)
}

#[tauri::command]
pub async fn bridge_list_pending() -> Result<Vec<crate::bridge::RequestView>, GlossError> {
    Ok(crate::bridge_control::pending_requests())
}

#[tauri::command]
pub async fn bridge_approve_request(id: String, name: String) -> Result<(), GlossError> {
    crate::bridge_control::approve_request(&id, &name).map_err(GlossError::Other)
}

#[tauri::command]
pub async fn bridge_deny_request(id: String) -> Result<bool, GlossError> {
    Ok(crate::bridge_control::deny_request(&id))
}

/// Status of the OpenAI — Sign in with ChatGPT OAuth session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatGptOAuthStatus {
    pub signed_in: bool,
    pub email: String,
    pub subject: String,
    pub plan_usage_enabled: bool,
    pub expires_at_ms: Option<i64>,
    pub client_id: String,
}

fn chatgpt_oauth_status_from_record(
    record: Option<crate::providers::chatgpt_oauth::ChatGptTokenRecord>,
) -> ChatGptOAuthStatus {
    match record {
        Some(record) => ChatGptOAuthStatus {
            signed_in: record.signed_in(),
            plan_usage_enabled: record.signed_in() && record.has_direct_scope(),
            email: record.email,
            subject: record.subject,
            expires_at_ms: Some(record.expires_at_ms),
            client_id: record.client_id,
        },
        None => ChatGptOAuthStatus {
            signed_in: false,
            email: String::new(),
            subject: String::new(),
            plan_usage_enabled: false,
            expires_at_ms: None,
            client_id: String::new(),
        },
    }
}

/// Sign in to OpenAI — Sign in with ChatGPT via the SIWC loopback OAuth flow.
#[tauri::command]
pub async fn chatgpt_oauth_sign_in(
    app_handle: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<ChatGptOAuthStatus, GlossError> {
    use crate::providers::chatgpt_oauth::{self, ChatGptAuthError};
    use tauri_plugin_opener::OpenerExt;

    let client = crate::providers::build_shared_client()?;
    let opener = app_handle.clone();
    let record = chatgpt_oauth::sign_in(&state.secret_store, &client, move |url| {
        opener.opener().open_url(url, None::<&str>).map_err(|_| {
            ChatGptAuthError::new(
                "chatgpt_browser_open_failed",
                "Could not open the system browser for ChatGPT sign-in.",
                false,
            )
        })
    })
    .await
    .map_err(GlossError::from)?;

    // The provider row stays disabled until an explicit sign-in exists; enable
    // it now so the freshly authorized model catalog can be listed by the
    // normal refresh path.
    {
        let app_db = state
            .app_db
            .lock()
            .map_err(|e| GlossError::Other(e.to_string()))?;
        app_db.update_provider("openai-chatgpt", true, None)?;
    }
    Ok(chatgpt_oauth_status_from_record(Some(record)))
}

/// Sign out of OpenAI — Sign in with ChatGPT (revoke remotely, clear tokens).
/// Returns whether remote revocation was confirmed.
#[tauri::command]
pub async fn chatgpt_oauth_sign_out(state: State<'_, AppState>) -> Result<bool, GlossError> {
    use crate::providers::chatgpt_oauth;

    let client = crate::providers::build_shared_client()?;
    let confirmed = chatgpt_oauth::sign_out(&state.secret_store, &client)
        .await
        .map_err(GlossError::from)?;
    {
        let app_db = state
            .app_db
            .lock()
            .map_err(|e| GlossError::Other(e.to_string()))?;
        app_db.update_provider("openai-chatgpt", false, None)?;
    }
    Ok(confirmed)
}

/// Get the current OpenAI — Sign in with ChatGPT OAuth status without network I/O.
#[tauri::command]
pub async fn chatgpt_oauth_status(
    state: State<'_, AppState>,
) -> Result<ChatGptOAuthStatus, GlossError> {
    use crate::providers::chatgpt_oauth;

    let record = chatgpt_oauth::status(&state.secret_store)?;
    Ok(chatgpt_oauth_status_from_record(record))
}

#[cfg(test)]
mod tests {
    use super::{restore_memory_profile_settings, snapshot_memory_profile_settings, MemoryProfile};
    #[test]
    fn provider_console_only_accepts_known_provider_ids() {
        for id in ["openai", "anthropic", "gemini", "grok"] {
            assert!(super::provider_console_url(id)
                .unwrap()
                .starts_with("https://"));
        }
        for id in ["ollama", "https://example.invalid", "openai/other"] {
            assert_eq!(super::provider_console_url(id), None);
        }
    }

    #[tokio::test]
    async fn profile_repair_blocks_external_settings_writes_before_acknowledgement() {
        use tauri::Manager;
        let root = tempfile::tempdir().unwrap();
        let app = tauri::test::mock_app();
        app.manage(crate::state::AppState::initialize_for_test(root.path()).unwrap());
        let state = app.state::<crate::state::AppState>();
        let before = state.app_db.lock().unwrap().get_settings().unwrap();
        let repair = super::MEMORY_REPAIR_WORKFLOW_GATE.acquire().await.unwrap();
        let config = crate::settings_contract::EmbeddingSettings {
            provider: "ollama".into(),
            url: "http://localhost:11434".into(),
            model: "synthetic-model".into(),
            timeout_secs: 10,
            download_consent: false,
            search_timeout_ms: 60000,
            chunk_target_tokens: 1100,
        };
        let errors = [
            super::update_embedding_settings(config, state.clone())
                .await
                .unwrap_err()
                .to_string(),
            super::update_setting(
                "memory_backend_fallback".into(),
                "false".into(),
                state.clone(),
            )
            .await
            .unwrap_err()
            .to_string(),
            super::update_feature_flag("semantic_memory_preview".into(), true, state.clone())
                .await
                .unwrap_err()
                .to_string(),
            super::set_memory_backend_profile("gloss-local".into(), None, state.clone())
                .await
                .unwrap_err()
                .to_string(),
        ];
        assert!(errors
            .iter()
            .all(|error| error.contains("Memory profile repair is in progress")));
        assert_eq!(state.app_db.lock().unwrap().get_settings().unwrap(), before);
        drop(repair);
        super::update_setting(
            "memory_backend_fallback".into(),
            "false".into(),
            state.clone(),
        )
        .await
        .unwrap();
        assert_eq!(
            state
                .app_db
                .lock()
                .unwrap()
                .get_setting("memory_backend_fallback")
                .unwrap()
                .as_deref(),
            Some("false")
        );
    }
    use crate::db::app_db::AppDb;

    #[test]
    fn memory_profile_parser_normalizes_safe_and_strict_profiles() {
        assert_eq!(
            MemoryProfile::parse("semantic-memory").unwrap(),
            MemoryProfile::SemanticMemorySafe
        );
        assert_eq!(
            MemoryProfile::parse("semantic-memory-turbo-quant-safe").unwrap(),
            MemoryProfile::SemanticMemoryTurboQuantSafe
        );
        assert!(MemoryProfile::SemanticMemoryStrict.is_strict());
        assert!(MemoryProfile::SemanticMemoryTurboQuantStrict.requires_turbo_quant());
        assert_eq!(MemoryProfile::GlossLocal.id(), "gloss-local");
    }

    #[test]
    fn profile_rollback_preserves_absent_and_explicitly_empty_settings() {
        let dir = tempfile::tempdir().unwrap();
        let db = AppDb::open(&dir.path().join("app.db")).unwrap();
        db.restore_settings_atomically(&[
            ("memory_backend_fallback", None),
            ("semantic_memory_auto_project", Some("")),
        ])
        .unwrap();
        let before = db.get_settings().unwrap();
        let snapshot = snapshot_memory_profile_settings(&db).unwrap();

        db.set_settings_atomically(&[
            ("memory_backend_fallback", "false"),
            ("semantic_memory_auto_project", "true"),
            ("memory_backend", "semantic-memory-preview"),
        ])
        .unwrap();
        restore_memory_profile_settings(&db, &snapshot).unwrap();

        assert_eq!(db.get_settings().unwrap(), before);
        assert_eq!(db.get_setting("memory_backend_fallback").unwrap(), None);
        assert_eq!(
            db.get_setting("semantic_memory_auto_project").unwrap(),
            Some(String::new())
        );
    }
}

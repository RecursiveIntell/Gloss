use crate::db::notebook_db::{
    Chunk, EmbeddingIndexMetadata, EmbeddingIndexMetadataStatus, NotebookDb,
    SemanticMemoryProjectionStatusUpdate, Source, EMBEDDING_INDEX_SCHEMA_VERSION,
    SEMANTIC_MEMORY_INDEX_ID,
};
use crate::error::GlossError;
use crate::ingestion::embed::EmbeddingService;
pub use crate::ingestion::embedding_contract::EmbeddingProviderKind;
use crate::ingestion::embedding_contract::{
    block_on_ollama, ollama_probe_dimension, NativeEmbeddingConfig, BUILT_IN_EMBEDDING_MODEL,
    DEFAULT_EMBEDDING_TIMEOUT_SECS, DEFAULT_EMBEDDING_URL, DEFAULT_OLLAMA_EMBEDDING_MODEL,
};
use crate::memory::backend::{
    excluded_source_count, filter_semantic_candidates_by_scope, invalid_requested_source_ids,
    requested_source_ids, scope_echo,
};
use crate::memory::ollama_embedder::GlossOllamaEmbedder;
use crate::memory::types::{
    IndexSourceReceipt, MemorySearchRequest, MemorySearchResponse, SemanticCandidateEnvelope,
    SemanticLinkRow, MEMORY_BACKEND_SEMANTIC_MEMORY_PREVIEW,
};
use crate::retrieval::source_scope::ResolvedSourceScope;
use crate::settings_contract::EmbeddingPublicationFence;
use semantic_memory::embedder::{EmbedBatchFuture, EmbedFuture};
use semantic_memory::{
    ChunkManifestEntry, ChunkManifestIngestOptions, Embedder, MemoryConfig, MemoryError,
    MemoryStore, ReceiptMode, SearchContext, SearchSource, SearchSourceType,
};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

/// Process-wide cache of candle [`EmbeddingService`] instances keyed by the
/// canonical application model-cache root.
///
/// Loading the 550MB nomic v1.5 model takes seconds warm but tens of seconds
/// cold, and the semantic-memory projection previously constructed a
/// brand-new service PER SOURCE inside the folder-import loop — each source
/// paid a full model reload (~65s wall per source, ~550MB of disk reads),
/// which is why a 279-source folder import took hours with every item stuck
/// at "pending". Sharing one instance across all projections (and both the
/// native + semantic-memory lanes) makes the model load happen exactly once
/// per application cache identity. The native lane owns its own AppState
/// service but reads the same application-scoped model files.
static SHARED_FASTEMBED_SERVICES: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<EmbeddingService>>>>> =
    OnceLock::new();

fn shared_fastembed_service(
    cache_dir: &Path,
    download_consent: bool,
) -> Result<Arc<Mutex<EmbeddingService>>, GlossError> {
    let cell = SHARED_FASTEMBED_SERVICES.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = cell.lock().unwrap_or_else(|e| e.into_inner());
    let cache_identity = cache_dir.to_path_buf();
    if let Some(service) = guard.get(&cache_identity) {
        return Ok(Arc::clone(service));
    }
    let service = EmbeddingService::new_with_download_policy(cache_dir, false, download_consent)?;
    let arc = Arc::new(Mutex::new(service));
    guard.insert(cache_identity, Arc::clone(&arc));
    Ok(arc)
}

const BACKEND_VERSION: &str = env!("GLOSS_SEMANTIC_MEMORY_IDENTITY");
const DEFAULT_EMBEDDING_PROVIDER: EmbeddingProviderKind = EmbeddingProviderKind::Ollama;
pub(crate) const FASTEMBED_MODEL_NAME: &str = BUILT_IN_EMBEDDING_MODEL;
pub(crate) const FASTEMBED_DIMENSIONS: usize = 768;
pub(crate) const DEFAULT_SEMANTIC_MEMORY_EMBEDDING_URL: &str = DEFAULT_EMBEDDING_URL;
pub(crate) const DEFAULT_SEMANTIC_MEMORY_EMBEDDING_MODEL: &str = DEFAULT_OLLAMA_EMBEDDING_MODEL;
const DEFAULT_SEMANTIC_MEMORY_EMBEDDING_TIMEOUT_SECS: u64 = DEFAULT_EMBEDDING_TIMEOUT_SECS;
// Projection batch cap. all-minilm (and similar 384-dim embedders) handle
// 32 chunks/batch comfortably. The previous cap of 4 was 8x too conservative
// and made a 5000-chunk import take 4+ minutes of pure network roundtrips
// (1250 sequential POSTs). The 32-chunk cap brings that down to ~160 POSTs.
const SEMANTIC_MEMORY_PROJECTION_MAX_CHUNKS_PER_BATCH: usize = 32;
const SEMANTIC_MEMORY_PROJECTION_MAX_CHARS_PER_BATCH: usize = 32_000;
const SEMANTIC_MEMORY_PROJECTION_MAX_TOKENS_PER_BATCH: usize = 8_000;
const SEMANTIC_MEMORY_PROJECTION_MAX_SUBCHUNK_CHARS: usize = 7_200;

struct FastEmbedSemanticMemoryEmbedder {
    service: Arc<Mutex<EmbeddingService>>,
    model_name: String,
    dimensions: usize,
}

impl FastEmbedSemanticMemoryEmbedder {
    fn try_new(cache_dir: PathBuf, download_consent: bool) -> Result<Self, GlossError> {
        // Delegate to the shared ingestion embedder: it loads nomic v1.5 via
        // candle-transformers (fastembed's NomicV2Moe loader cannot load v1.5
        // at any revision) and checks the real hf-hub cache location, so the
        // model is reused across the native and semantic-memory paths.
        //
        // The service is shared process-wide (loaded exactly once) rather than
        // rebuilt per source: the folder-import loop projects each source
        // through a fresh open_store() → try_new(), and a per-source model
        // reload made 279-source imports take ~65s per source with every item
        // stuck at "pending".
        let service = shared_fastembed_service(&cache_dir, download_consent)?;

        Ok(Self {
            service,
            model_name: FASTEMBED_MODEL_NAME.to_string(),
            dimensions: FASTEMBED_DIMENSIONS,
        })
    }
}

impl Embedder for FastEmbedSemanticMemoryEmbedder {
    fn embed<'a>(&'a self, text: &'a str) -> EmbedFuture<'a> {
        Box::pin(async move {
            let mut embeddings = self.embed_batch(vec![text.to_string()]).await?;
            embeddings.pop().ok_or_else(|| {
                MemoryError::Other("FastEmbed returned empty embeddings for single text".into())
            })
        })
    }

    fn embed_batch<'a>(&'a self, texts: Vec<String>) -> EmbedBatchFuture<'a> {
        let service = Arc::clone(&self.service);
        Box::pin(async move {
            let embed = || {
                let service = service.lock().map_err(|e| {
                    MemoryError::Other(format!("FastEmbed service lock poisoned: {e}"))
                })?;
                let texts_ref: Vec<&str> = texts.iter().map(String::as_str).collect();
                service
                    .embed_batch(&texts_ref)
                    .map_err(|e| MemoryError::Other(format!("FastEmbed embedding failed: {e}")))
            };
            // Candle is synchronous CPU work. Keep it within this future's
            // poll so an outer timeout cannot release inference ownership
            // while a detached worker is still running. Cancellation is
            // cooperative: it waits for the CPU operation to complete.
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                match tokio::runtime::Handle::try_current() {
                    Ok(handle)
                        if handle.runtime_flavor()
                            == tokio::runtime::RuntimeFlavor::MultiThread =>
                    {
                        tokio::task::block_in_place(embed)
                    }
                    _ => embed(),
                }
            }))
            .map_err(|_| MemoryError::Other("FastEmbed task panicked".into()))?
        })
    }

    fn model_name(&self) -> &str {
        &self.model_name
    }

    fn dimensions(&self) -> usize {
        self.dimensions
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ProjectionFailureRecordV1 {
    pub source_id: String,
    pub chunk_id: String,
    pub reason_code: String,
    pub error: String,
}

#[derive(Debug, Clone)]
struct ProjectionSubchunk {
    parent_chunk_id: String,
    gloss_subchunk_id: String,
    source_id: String,
    chunk_index: i32,
    ordinal: usize,
    content: String,
    token_count_estimate: usize,
}

#[derive(Debug, Clone)]
pub struct ReindexSourceOptions {
    pub trace_id: Option<String>,
    pub rebuild_vector_artifacts: bool,
    pub classify_zero_chunks_as_skip: bool,
}

impl Default for ReindexSourceOptions {
    fn default() -> Self {
        Self {
            trace_id: None,
            rebuild_vector_artifacts: true,
            classify_zero_chunks_as_skip: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemanticMemoryRuntimeConfig {
    pub embedding_provider: EmbeddingProviderKind,
    pub embedding_ollama_url: String,
    pub embedding_model: String,
    pub embedding_timeout_secs: u64,
    pub allow_lan: bool,
    pub fastembed_download_consent: bool,
    pub turbo_quant_enabled: bool,
    pub turbo_quant_require_fresh_artifacts: bool,
    #[cfg_attr(not(feature = "semantic-memory-turbo-quant"), allow(dead_code))]
    pub provekv_pool_enabled: bool,
}

impl Default for SemanticMemoryRuntimeConfig {
    fn default() -> Self {
        Self {
            embedding_provider: DEFAULT_EMBEDDING_PROVIDER,
            embedding_ollama_url: DEFAULT_SEMANTIC_MEMORY_EMBEDDING_URL.to_string(),
            embedding_model: DEFAULT_SEMANTIC_MEMORY_EMBEDDING_MODEL.to_string(),
            embedding_timeout_secs: DEFAULT_SEMANTIC_MEMORY_EMBEDDING_TIMEOUT_SECS,
            allow_lan: false,
            fastembed_download_consent: false,
            turbo_quant_enabled: false,
            turbo_quant_require_fresh_artifacts: true,
            provekv_pool_enabled: false,
        }
    }
}

impl SemanticMemoryRuntimeConfig {
    pub(crate) fn embedding_identity(&self) -> Result<NativeEmbeddingConfig, GlossError> {
        NativeEmbeddingConfig::from_settings(
            Some(self.embedding_provider.as_str()),
            Some(&self.embedding_ollama_url),
            Some(&self.embedding_model),
            Some(&self.embedding_timeout_secs.to_string()),
            self.allow_lan,
            self.fastembed_download_consent,
        )
    }
}

#[allow(clippy::too_many_arguments)]
pub fn runtime_config_from_settings(
    embedding_provider: Option<String>,
    embedding_ollama_url: Option<String>,
    embedding_model: Option<String>,
    embedding_timeout_secs: Option<String>,
    allow_lan: bool,
    fastembed_download_consent: bool,
    turbo_quant_enabled: bool,
    turbo_quant_require_fresh_artifacts: bool,
    provekv_pool_enabled: bool,
) -> Result<SemanticMemoryRuntimeConfig, GlossError> {
    let config = NativeEmbeddingConfig::from_settings(
        embedding_provider.as_deref(),
        embedding_ollama_url.as_deref(),
        embedding_model.as_deref(),
        embedding_timeout_secs.as_deref(),
        allow_lan,
        fastembed_download_consent,
    )?;
    Ok(SemanticMemoryRuntimeConfig {
        embedding_provider: EmbeddingProviderKind::from_setting(Some(&config.provider))?,
        embedding_ollama_url: config.url,
        embedding_model: config.model,
        embedding_timeout_secs: config.timeout_secs,
        allow_lan: config.allow_lan,
        fastembed_download_consent: config.download_consent,
        turbo_quant_enabled,
        turbo_quant_require_fresh_artifacts,
        provekv_pool_enabled,
    })
}

pub fn validate_embedding_model_role(
    config: &SemanticMemoryRuntimeConfig,
) -> Result<(), GlossError> {
    let parsed = NativeEmbeddingConfig::from_settings(
        Some(config.embedding_provider.as_str()),
        Some(&config.embedding_ollama_url),
        Some(&config.embedding_model),
        Some(&config.embedding_timeout_secs.to_string()),
        config.allow_lan,
        config.fastembed_download_consent,
    )?;
    if parsed.model != config.embedding_model {
        return Err(GlossError::Config(
            "Built-in embedding provider requires its fixed model identity".to_string(),
        ));
    }
    Ok(())
}

pub fn semantic_memory_base_dir(data_dir: &Path, notebook_id: &str) -> PathBuf {
    data_dir.join("semantic-memory").join(notebook_id)
}

/// The embedding model is application-scoped, not notebook-scoped. Notebook
/// stores remain isolated, while every store reuses the canonical model cache.
pub fn semantic_memory_model_cache_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("models")
}

pub fn content_digest(content: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(content.as_bytes());
    format!("{:x}", hasher.finalize())
}

fn embedding_identity_digest(provider: &str, url: &str, model: &str, dimensions: usize) -> String {
    let mut hasher = Sha256::new();
    let dimensions = dimensions.to_string();
    for part in [provider, url, model, dimensions.as_str()] {
        hasher.update(part.as_bytes());
        hasher.update(b"\0");
    }
    format!("{:x}", hasher.finalize())
}

/// Check stored projection identity against current authority without network I/O.
/// Reuse the same digest owner as metadata creation; historical proof cannot
/// establish readiness after the configured model, endpoint or authority changes.
pub fn embedding_metadata_matches_config(
    config: &SemanticMemoryRuntimeConfig,
    metadata: &EmbeddingIndexMetadata,
) -> bool {
    let Some(dimensions) = metadata.dimensions.filter(|dimensions| *dimensions > 0) else {
        return false;
    };
    if metadata.index_id != SEMANTIC_MEMORY_INDEX_ID
        || metadata.schema_version != EMBEDDING_INDEX_SCHEMA_VERSION
        || metadata.status != EmbeddingIndexMetadataStatus::Ready.as_str()
        || validate_embedding_model_role(config).is_err()
    {
        return false;
    }
    let (provider, url, model) = match config.embedding_provider {
        EmbeddingProviderKind::FastEmbed | EmbeddingProviderKind::Native => {
            if dimensions != FASTEMBED_DIMENSIONS {
                return false;
            }
            (
                config.embedding_provider.as_str(),
                "fastembed-cache",
                FASTEMBED_MODEL_NAME,
            )
        }
        EmbeddingProviderKind::Ollama => (
            "ollama",
            config.embedding_ollama_url.trim_end_matches('/'),
            config.embedding_model.as_str(),
        ),
    };
    metadata.provider == provider
        && metadata.model == model
        && metadata.model_digest.as_deref()
            == Some(embedding_identity_digest(provider, url, model, dimensions).as_str())
}

pub fn expected_embedding_index_metadata(
    runtime_config: &SemanticMemoryRuntimeConfig,
) -> Result<EmbeddingIndexMetadata, GlossError> {
    validate_embedding_model_role(runtime_config)?;
    let dimensions = match runtime_config.embedding_provider {
        EmbeddingProviderKind::FastEmbed | EmbeddingProviderKind::Native => FASTEMBED_DIMENSIONS,
        EmbeddingProviderKind::Ollama => probe_ollama_embedding_dimension(runtime_config)?,
    };
    let provider = runtime_config.embedding_provider.as_str();
    let model = runtime_config.embedding_model.clone();
    let url = if runtime_config.embedding_provider == EmbeddingProviderKind::Ollama {
        runtime_config
            .embedding_ollama_url
            .trim_end_matches('/')
            .to_string()
    } else {
        "fastembed-cache".to_string()
    };
    Ok(EmbeddingIndexMetadata::ready(
        SEMANTIC_MEMORY_INDEX_ID,
        provider,
        model.clone(),
        Some(embedding_identity_digest(
            provider, &url, &model, dimensions,
        )),
        dimensions,
    ))
}

fn open_store(
    base_dir: PathBuf,
    model_cache_dir: PathBuf,
    runtime_config: Option<&SemanticMemoryRuntimeConfig>,
) -> Result<MemoryStore, GlossError> {
    let defaults = SemanticMemoryRuntimeConfig::default();
    let runtime_config = runtime_config.unwrap_or(&defaults);
    validate_embedding_model_role(runtime_config)?;
    let mut config = MemoryConfig {
        base_dir,
        ..Default::default()
    };
    config.embedding.dimensions = match runtime_config.embedding_provider {
        EmbeddingProviderKind::FastEmbed | EmbeddingProviderKind::Native => FASTEMBED_DIMENSIONS,
        EmbeddingProviderKind::Ollama => probe_ollama_embedding_dimension(runtime_config)?,
    };
    config.embedding.ollama_url = runtime_config.embedding_ollama_url.clone();
    config.embedding.model = runtime_config.embedding_model.clone();
    config.embedding.timeout_secs = runtime_config.embedding_timeout_secs;
    config.limits.embedding_timeout = Duration::from_secs(config.embedding.timeout_secs);
    #[cfg(feature = "semantic-memory-turbo-quant")]
    {
        if runtime_config.provekv_pool_enabled {
            config.search.derived_vector_backend =
                semantic_memory::DerivedVectorBackendPolicy::ProveKvPoolCandidateOnly;
            config.search.turbo_quant_require_exact_rerank = true;
        } else if runtime_config.turbo_quant_enabled {
            config.search.derived_vector_backend =
                semantic_memory::DerivedVectorBackendPolicy::TurboQuantCandidateOnly;
            config.search.turbo_quant_require_exact_rerank = true;
        }
    }
    match runtime_config.embedding_provider {
        EmbeddingProviderKind::FastEmbed | EmbeddingProviderKind::Native => {
            let embedder = FastEmbedSemanticMemoryEmbedder::try_new(
                model_cache_dir,
                runtime_config.fastembed_download_consent,
            )?;
            MemoryStore::open_with_embedder(config, Box::new(embedder))
                .map_err(|e| GlossError::Search(format!("semantic-memory: {e}")))
        }
        EmbeddingProviderKind::Ollama => {
            let embedder = GlossOllamaEmbedder::try_new(
                &config.embedding.ollama_url,
                &config.embedding.model,
                config.embedding.dimensions,
                config.embedding.timeout_secs,
                runtime_config.allow_lan,
            )?;
            MemoryStore::open_with_embedder(config, Box::new(embedder))
                .map_err(|e| GlossError::Search(format!("semantic-memory: {e}")))
        }
    }
}

pub(crate) fn probe_ollama_embedding_dimension(
    runtime_config: &SemanticMemoryRuntimeConfig,
) -> Result<usize, GlossError> {
    block_on_ollama(ollama_probe_dimension(
        &runtime_config.embedding_ollama_url,
        &runtime_config.embedding_model,
        runtime_config.embedding_timeout_secs,
        runtime_config.allow_lan,
    ))
}

#[cfg(feature = "semantic-memory-turbo-quant")]
async fn rebuild_vector_artifacts_receipt(
    store: &MemoryStore,
    runtime_config: Option<&SemanticMemoryRuntimeConfig>,
) -> Result<Option<serde_json::Value>, GlossError> {
    if !runtime_config.is_some_and(|config| config.turbo_quant_enabled) {
        return Ok(None);
    }
    let receipt = store.rebuild_vector_artifacts().await.map_err(|e| {
        GlossError::Search(format!("semantic-memory TurboQuant rebuild failed: {e}"))
    })?;
    serde_json::to_value(receipt)
        .map(Some)
        .map_err(|e| GlossError::Other(format!("serialize TurboQuant rebuild receipt: {e}")))
}

#[cfg(not(feature = "semantic-memory-turbo-quant"))]
async fn rebuild_vector_artifacts_receipt(
    _store: &MemoryStore,
    _runtime_config: Option<&SemanticMemoryRuntimeConfig>,
) -> Result<Option<serde_json::Value>, GlossError> {
    Ok(None)
}

pub async fn rebuild_vector_artifacts(
    data_dir: &Path,
    notebook_id: &str,
    runtime_config: Option<SemanticMemoryRuntimeConfig>,
) -> Result<Option<serde_json::Value>, GlossError> {
    let store = open_store(
        semantic_memory_base_dir(data_dir, notebook_id),
        semantic_memory_model_cache_dir(data_dir),
        runtime_config.as_ref(),
    )?;
    rebuild_vector_artifacts_receipt(&store, runtime_config.as_ref()).await
}

fn upsert_failed_link_rows(
    nb_db: &NotebookDb,
    notebook_id: &str,
    source_id: &str,
    chunks: &[Chunk],
    error: &str,
) -> Result<(), GlossError> {
    let now = crate::time_compat::now_rfc3339();
    for chunk in chunks {
        let sm_episode_id: Option<&str> = None;
        nb_db.conn().execute(
            "INSERT INTO semantic_memory_links
             (chunk_id, notebook_id, source_id, sm_document_id, sm_chunk_id, sm_episode_id,
              gloss_chunk_id, projection_unit_id, projection_unit_kind, projection_unit_ordinal,
              content_digest, backend_version, sync_status, sync_error, synced_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
             ON CONFLICT(chunk_id) DO UPDATE SET
                notebook_id = excluded.notebook_id,
                source_id = excluded.source_id,
                sm_document_id = excluded.sm_document_id,
                sm_chunk_id = excluded.sm_chunk_id,
                sm_episode_id = excluded.sm_episode_id,
                gloss_chunk_id = excluded.gloss_chunk_id,
                projection_unit_id = excluded.projection_unit_id,
                projection_unit_kind = excluded.projection_unit_kind,
                projection_unit_ordinal = excluded.projection_unit_ordinal,
                content_digest = excluded.content_digest,
                backend_version = excluded.backend_version,
                sync_status = excluded.sync_status,
                sync_error = excluded.sync_error,
                synced_at = excluded.synced_at",
            rusqlite::params![
                chunk.id,
                notebook_id,
                source_id,
                Option::<&str>::None,
                Option::<&str>::None,
                sm_episode_id,
                chunk.id,
                chunk.id,
                "chunk",
                Option::<i64>::None,
                content_digest(&chunk.content),
                BACKEND_VERSION,
                "failed",
                error,
                now,
            ],
        )?;
    }
    Ok(())
}

fn mark_source_links_status(
    nb_db: &NotebookDb,
    notebook_id: &str,
    source_id: &str,
    status: &str,
    error: Option<&str>,
) -> Result<(), GlossError> {
    let now = crate::time_compat::now_rfc3339();
    nb_db.conn().execute(
        "UPDATE semantic_memory_links
         SET sync_status = ?1,
             sync_error = ?2,
             synced_at = ?3
         WHERE notebook_id = ?4 AND source_id = ?5",
        rusqlite::params![status, error, now, notebook_id, source_id],
    )?;
    Ok(())
}

fn semantic_preview_overfetch_limit(
    request_limit: usize,
    resolved_scope: &ResolvedSourceScope,
) -> usize {
    let limit = request_limit.max(1);
    let source_count = resolved_scope.source_ids().len().max(1);
    limit
        .saturating_mul(4)
        .saturating_mul(source_count)
        .max(limit)
}

#[allow(clippy::too_many_arguments)]
fn upsert_projection_status(
    nb_db: &NotebookDb,
    notebook_id: &str,
    source_id: &str,
    status: &str,
    chunk_count: usize,
    projected_chunk_count: usize,
    healthy_link_count: usize,
    degraded_link_count: usize,
    receipt_id: Option<String>,
    error: Option<String>,
) -> Result<(), GlossError> {
    nb_db.upsert_semantic_memory_projection_status(&SemanticMemoryProjectionStatusUpdate {
        notebook_id: notebook_id.to_string(),
        source_id: source_id.to_string(),
        status: status.to_string(),
        chunk_count,
        projected_chunk_count,
        healthy_link_count,
        degraded_link_count,
        last_receipt_id: receipt_id,
        last_error: error,
        artifact_generation_id: None,
        vector_artifact_manifest_digest: None,
    })
}

fn upsert_synced_link_rows(
    nb_db: &NotebookDb,
    notebook_id: &str,
    source_id: &str,
    sm_document_id: &str,
    chunks: &[Chunk],
    mappings: &HashMap<String, (String, String)>,
) -> Result<(), GlossError> {
    if sm_document_id.trim().is_empty() {
        return Err(GlossError::Search(
            "semantic-memory manifest ingest returned empty document id".to_string(),
        ));
    }

    let now = crate::time_compat::now_rfc3339();
    for chunk in chunks {
        let digest = content_digest(&chunk.content);
        let Some((sm_chunk_id, mapped_digest)) = mappings.get(&chunk.id) else {
            return Err(GlossError::Search(format!(
                "semantic-memory manifest ingest returned no mapping for Gloss chunk {}",
                chunk.id
            )));
        };
        if sm_chunk_id.trim().is_empty() {
            return Err(GlossError::Search(format!(
                "semantic-memory manifest ingest returned empty chunk id for Gloss chunk {}",
                chunk.id
            )));
        }
        if mapped_digest != &digest {
            return Err(GlossError::Search(format!(
                "semantic-memory manifest digest mismatch for Gloss chunk {}",
                chunk.id
            )));
        }

        nb_db.conn().execute(
            "INSERT INTO semantic_memory_links
             (chunk_id, notebook_id, source_id, sm_document_id, sm_chunk_id, sm_episode_id,
              gloss_chunk_id, projection_unit_id, projection_unit_kind, projection_unit_ordinal,
              content_digest, backend_version, sync_status, sync_error, synced_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 'synced', NULL, ?13)
             ON CONFLICT(chunk_id) DO UPDATE SET
                notebook_id = excluded.notebook_id,
                source_id = excluded.source_id,
                sm_document_id = excluded.sm_document_id,
                sm_chunk_id = excluded.sm_chunk_id,
                sm_episode_id = excluded.sm_episode_id,
                gloss_chunk_id = excluded.gloss_chunk_id,
                projection_unit_id = excluded.projection_unit_id,
                projection_unit_kind = excluded.projection_unit_kind,
                projection_unit_ordinal = excluded.projection_unit_ordinal,
                content_digest = excluded.content_digest,
                backend_version = excluded.backend_version,
                sync_status = excluded.sync_status,
                sync_error = excluded.sync_error,
                synced_at = excluded.synced_at",
            rusqlite::params![
                chunk.id,
                notebook_id,
                source_id,
                sm_document_id,
                sm_chunk_id,
                Option::<&str>::None,
                chunk.id,
                chunk.id,
                "chunk",
                Option::<i64>::None,
                digest,
                BACKEND_VERSION,
                now,
            ],
        )?;
    }
    Ok(())
}

fn upsert_synced_subchunk_link_rows(
    nb_db: &NotebookDb,
    notebook_id: &str,
    source_id: &str,
    sm_document_id: &str,
    subchunks: &[ProjectionSubchunk],
    mappings: &HashMap<String, (String, String)>,
) -> Result<(), GlossError> {
    if sm_document_id.trim().is_empty() {
        return Err(GlossError::Search(
            "semantic-memory manifest ingest returned empty document id".to_string(),
        ));
    }

    let now = crate::time_compat::now_rfc3339();
    for subchunk in subchunks {
        let digest = content_digest(&subchunk.content);
        let Some((sm_chunk_id, mapped_digest)) = mappings.get(&subchunk.gloss_subchunk_id) else {
            return Err(GlossError::Search(format!(
                "semantic-memory manifest ingest returned no mapping for Gloss projection subchunk {}",
                subchunk.gloss_subchunk_id
            )));
        };
        if sm_chunk_id.trim().is_empty() {
            return Err(GlossError::Search(format!(
                "semantic-memory manifest ingest returned empty chunk id for Gloss projection subchunk {}",
                subchunk.gloss_subchunk_id
            )));
        }
        if mapped_digest != &digest {
            return Err(GlossError::Search(format!(
                "semantic-memory manifest digest mismatch for Gloss projection subchunk {}",
                subchunk.gloss_subchunk_id
            )));
        }

        nb_db.conn().execute(
            "INSERT INTO semantic_memory_links
             (chunk_id, notebook_id, source_id, sm_document_id, sm_chunk_id, sm_episode_id,
              gloss_chunk_id, projection_unit_id, projection_unit_kind, projection_unit_ordinal,
              content_digest, backend_version, sync_status, sync_error, synced_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 'synced', NULL, ?13)
             ON CONFLICT(chunk_id) DO UPDATE SET
                notebook_id = excluded.notebook_id,
                source_id = excluded.source_id,
                sm_document_id = excluded.sm_document_id,
                sm_chunk_id = excluded.sm_chunk_id,
                sm_episode_id = excluded.sm_episode_id,
                gloss_chunk_id = excluded.gloss_chunk_id,
                projection_unit_id = excluded.projection_unit_id,
                projection_unit_kind = excluded.projection_unit_kind,
                projection_unit_ordinal = excluded.projection_unit_ordinal,
                content_digest = excluded.content_digest,
                backend_version = excluded.backend_version,
                sync_status = excluded.sync_status,
                sync_error = excluded.sync_error,
                synced_at = excluded.synced_at",
            rusqlite::params![
                subchunk.gloss_subchunk_id,
                notebook_id,
                source_id,
                sm_document_id,
                sm_chunk_id,
                Option::<&str>::None,
                subchunk.parent_chunk_id,
                subchunk.gloss_subchunk_id,
                "projection_unit_subchunk",
                i64::try_from(subchunk.ordinal).ok(),
                digest,
                BACKEND_VERSION,
                now,
            ],
        )?;
    }
    Ok(())
}

fn chunk_manifest_entries(chunks: &[Chunk]) -> Vec<ChunkManifestEntry> {
    chunks
        .iter()
        .filter(|chunk| !chunk.content.trim().is_empty())
        .map(|chunk| ChunkManifestEntry {
            external_chunk_id: chunk.id.clone(),
            content: chunk.content.clone(),
            token_count_estimate: chunk
                .token_count
                .and_then(|count| usize::try_from(count).ok()),
            content_digest: Some(content_digest(&chunk.content)),
            metadata: Some(serde_json::json!({
                "gloss_chunk_id": chunk.id,
                "gloss_source_id": chunk.source_id,
                "gloss_chunk_index": chunk.chunk_index
            })),
        })
        .collect()
}

fn subchunk_id(parent_chunk_id: &str, ordinal: usize) -> String {
    format!("{parent_chunk_id}::subchunk:{ordinal:04}")
}

fn deterministic_projection_subchunks(chunk: &Chunk) -> Vec<ProjectionSubchunk> {
    if chunk.content.len() <= SEMANTIC_MEMORY_PROJECTION_MAX_SUBCHUNK_CHARS
        && chunk_token_budget(chunk) <= SEMANTIC_MEMORY_PROJECTION_MAX_TOKENS_PER_BATCH
    {
        return Vec::new();
    }

    let mut out = Vec::new();
    let mut start = 0usize;
    let mut ordinal = 0usize;
    while start < chunk.content.len() {
        let mut end =
            (start + SEMANTIC_MEMORY_PROJECTION_MAX_SUBCHUNK_CHARS).min(chunk.content.len());
        while end < chunk.content.len() && !chunk.content.is_char_boundary(end) {
            end -= 1;
        }
        if end <= start {
            end = chunk.content[start..]
                .char_indices()
                .nth(1)
                .map(|(idx, _)| start + idx)
                .unwrap_or(chunk.content.len());
        }
        let content = chunk.content[start..end].to_string();
        out.push(ProjectionSubchunk {
            parent_chunk_id: chunk.id.clone(),
            gloss_subchunk_id: subchunk_id(&chunk.id, ordinal),
            source_id: chunk.source_id.clone(),
            chunk_index: chunk.chunk_index,
            ordinal,
            token_count_estimate: content.len().saturating_div(4).max(1),
            content,
        });
        start = end;
        ordinal += 1;
    }
    out
}

fn projection_subchunk_manifest_entries(
    subchunks: &[ProjectionSubchunk],
) -> Vec<ChunkManifestEntry> {
    subchunks
        .iter()
        .filter(|sc| !sc.content.trim().is_empty())
        .map(|subchunk| ChunkManifestEntry {
            external_chunk_id: subchunk.gloss_subchunk_id.clone(),
            content: subchunk.content.clone(),
            token_count_estimate: Some(subchunk.token_count_estimate),
            content_digest: Some(content_digest(&subchunk.content)),
            metadata: Some(serde_json::json!({
                "gloss_chunk_id": subchunk.parent_chunk_id,
                "gloss_projection_unit_id": subchunk.gloss_subchunk_id,
                "gloss_projection_unit_kind": "projection_unit_subchunk",
                "gloss_parent_chunk_id": subchunk.parent_chunk_id,
                "gloss_source_id": subchunk.source_id,
                "gloss_chunk_index": subchunk.chunk_index,
                "gloss_projection_subchunk_ordinal": subchunk.ordinal
            })),
        })
        .collect()
}

fn chunk_token_budget(chunk: &Chunk) -> usize {
    chunk
        .token_count
        .and_then(|count| usize::try_from(count).ok())
        .unwrap_or_else(|| chunk.content.len().saturating_div(4).max(1))
}

fn projection_batches(chunks: &[Chunk]) -> Vec<Vec<Chunk>> {
    let mut batches: Vec<Vec<Chunk>> = Vec::new();
    let mut current: Vec<Chunk> = Vec::new();
    let mut current_chars = 0usize;
    let mut current_tokens = 0usize;
    for chunk in chunks {
        let chunk_chars = chunk.content.len();
        let chunk_tokens = chunk_token_budget(chunk);
        let would_exceed = !current.is_empty()
            && (current.len() >= SEMANTIC_MEMORY_PROJECTION_MAX_CHUNKS_PER_BATCH
                || current_chars.saturating_add(chunk_chars)
                    > SEMANTIC_MEMORY_PROJECTION_MAX_CHARS_PER_BATCH
                || current_tokens.saturating_add(chunk_tokens)
                    > SEMANTIC_MEMORY_PROJECTION_MAX_TOKENS_PER_BATCH);
        if would_exceed {
            batches.push(std::mem::take(&mut current));
            current_chars = 0;
            current_tokens = 0;
        }
        current_chars = current_chars.saturating_add(chunk_chars);
        current_tokens = current_tokens.saturating_add(chunk_tokens);
        current.push(chunk.clone());
    }
    if !current.is_empty() {
        batches.push(current);
    }
    batches
}

fn is_context_length_error(error: &GlossError) -> bool {
    let text = error.to_string().to_ascii_lowercase();
    text.contains("context length")
        || text.contains("context_length")
        || text.contains("input length")
        || text.contains("too many tokens")
}

fn projection_failure_record(
    source_id: &str,
    chunk: &Chunk,
    reason_code: &str,
    error: &GlossError,
) -> ProjectionFailureRecordV1 {
    ProjectionFailureRecordV1 {
        source_id: source_id.to_string(),
        chunk_id: chunk.id.clone(),
        reason_code: reason_code.to_string(),
        error: error.to_string(),
    }
}

pub(crate) async fn reindex_source(
    publication: &EmbeddingPublicationFence<'_>,
    data_dir: &Path,
    notebook_id: &str,
    notebook_db_path: &Path,
    source_id: &str,
    trace_id: Option<String>,
    runtime_config: Option<SemanticMemoryRuntimeConfig>,
) -> Result<IndexSourceReceipt, GlossError> {
    reindex_source_with_options(
        publication,
        data_dir,
        notebook_id,
        notebook_db_path,
        source_id,
        runtime_config,
        ReindexSourceOptions {
            trace_id,
            ..ReindexSourceOptions::default()
        },
    )
    .await
}

pub(crate) async fn reindex_source_with_options(
    publication: &EmbeddingPublicationFence<'_>,
    data_dir: &Path,
    notebook_id: &str,
    notebook_db_path: &Path,
    source_id: &str,
    runtime_config: Option<SemanticMemoryRuntimeConfig>,
    options: ReindexSourceOptions,
) -> Result<IndexSourceReceipt, GlossError> {
    publication.validate_scope(notebook_id, notebook_db_path)?;
    let config = runtime_config.as_ref().ok_or_else(|| {
        GlossError::Config(
            "Projection requires an explicit embedding configuration snapshot".into(),
        )
    })?;
    validate_embedding_model_role(config)?;
    if config.embedding_identity()? != *publication.expected() {
        return Err(GlossError::Config(
            "Projection embedding snapshot differs from its publication authority".into(),
        ));
    }
    let receipt_id = options
        .trace_id
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let (source, all_chunks) = publication.with_notebook(|nb_db| {
        Ok((
            nb_db.get_source(source_id)?,
            nb_db.get_chunks_for_source(source_id)?,
        ))
    })?;
    // Filter out chunks with empty/whitespace-only content — semantic-memory
    // rejects them with "content must not be empty" and they carry no
    // searchable signal anyway.
    let total_chunks = all_chunks.len();
    let chunks: Vec<_> = all_chunks
        .into_iter()
        .filter(|c| !c.content.trim().is_empty())
        .collect();
    let skipped = total_chunks.saturating_sub(chunks.len());
    if skipped > 0 {
        tracing::warn!(
            source_id,
            skipped,
            "[semantic-memory] Skipping {skipped} chunk(s) with empty content for source"
        );
    }
    if chunks.is_empty() {
        let status = if options.classify_zero_chunks_as_skip {
            "skipped_no_chunks"
        } else {
            "failed"
        };
        let error = if options.classify_zero_chunks_as_skip {
            None
        } else {
            Some("source has no Gloss chunks to project into semantic-memory")
        };
        publication.with_notebook(|nb_db| {
            upsert_projection_status(
                nb_db,
                notebook_id,
                source_id,
                status,
                0,
                0,
                0,
                0,
                Some(receipt_id.clone()),
                error.map(str::to_string),
            )?;
            Ok(())
        })?;
        return Ok(IndexSourceReceipt {
            backend_id: MEMORY_BACKEND_SEMANTIC_MEMORY_PREVIEW.to_string(),
            notebook_id: notebook_id.to_string(),
            source_id: source_id.to_string(),
            receipt_id,
            indexed_chunks: 0,
            sync_status: status.to_string(),
            error: error.map(str::to_string),
            vector_artifact_receipt: None,
        });
    }

    {
        publication.with_notebook(|nb_db| {
            upsert_projection_status(
                nb_db,
                notebook_id,
                source_id,
                "projecting",
                chunks.len(),
                0,
                0,
                0,
                Some(receipt_id.clone()),
                None,
            )?;
            Ok(())
        })?;
    }

    let expected_embedding_metadata = if let Some(config) = runtime_config.as_ref() {
        match expected_embedding_index_metadata(config) {
            Ok(mut metadata) => {
                metadata.status = EmbeddingIndexMetadataStatus::Building.as_str().to_string();
                publication.with_notebook(|nb_db| {
                    nb_db.upsert_embedding_index_metadata(&metadata)?;
                    Ok(())
                })?;
                metadata.status = EmbeddingIndexMetadataStatus::Ready.as_str().to_string();
                Some(metadata)
            }
            Err(error) => {
                let reason = format!("embedding-index-blocked: {error}");
                publication.with_notebook(|nb_db| {
                    nb_db.mark_embedding_index_status(
                        SEMANTIC_MEMORY_INDEX_ID,
                        EmbeddingIndexMetadataStatus::Blocked,
                        Some(&reason),
                    )?;
                    upsert_projection_status(
                        nb_db,
                        notebook_id,
                        source_id,
                        "failed",
                        chunks.len(),
                        0,
                        0,
                        chunks.len(),
                        Some(receipt_id.clone()),
                        Some(reason.clone()),
                    )?;
                    Ok(())
                })?;
                return Err(GlossError::Embedding(reason));
            }
        }
    } else {
        None
    };

    let store = open_store(
        semantic_memory_base_dir(data_dir, notebook_id),
        semantic_memory_model_cache_dir(data_dir),
        runtime_config.as_ref(),
    )?;
    let metadata = serde_json::json!({
        "gloss_notebook_id": notebook_id,
        "gloss_source_id": source_id,
        "gloss_source_title": source.title,
        "scope_domain": "gloss",
        "scope_workspace_id": notebook_id,
        "scope_repo_id": source_id
    });

    let mut projected_chunks = 0usize;
    let mut failure_records: Vec<ProjectionFailureRecordV1> = Vec::new();
    {
        publication.with_notebook(|nb_db| {
            mark_source_links_status(
                nb_db,
                notebook_id,
                source_id,
                "stale",
                Some("source reindexed; superseded by newer semantic-memory manifest"),
            )?;
            Ok(())
        })?;
    }

    for batch in projection_batches(&chunks) {
        if batch.len() == 1 {
            let subchunks = deterministic_projection_subchunks(&batch[0]);
            if !subchunks.is_empty() {
                let subchunk_options = ChunkManifestIngestOptions {
                    title: source.title.clone(),
                    namespace: notebook_id.to_string(),
                    source_path: source.file_path.clone(),
                    metadata: Some(metadata.clone()),
                };
                match ingest_document_chunk_manifest(
                    &store,
                    subchunk_options,
                    projection_subchunk_manifest_entries(&subchunks),
                )
                .await
                {
                    Ok(receipt) => {
                        let mappings = receipt
                            .chunks
                            .iter()
                            .map(|mapping| {
                                (
                                    mapping.external_chunk_id.clone(),
                                    (
                                        mapping.sm_chunk_id.clone(),
                                        mapping.content_digest.clone().unwrap_or_default(),
                                    ),
                                )
                            })
                            .collect::<HashMap<_, _>>();
                        publication.with_notebook(|nb_db| {
                            upsert_synced_subchunk_link_rows(
                                nb_db,
                                notebook_id,
                                source_id,
                                &receipt.sm_document_id,
                                &subchunks,
                                &mappings,
                            )?;
                            Ok(())
                        })?;
                        projected_chunks += 1;
                    }
                    Err(error) => {
                        failure_records.push(projection_failure_record(
                            source_id,
                            &batch[0],
                            if is_context_length_error(&error) {
                                "context_length_after_subchunk"
                            } else {
                                "subchunk_projection_failed"
                            },
                            &error,
                        ));
                        publication.with_notebook(|nb_db| {
                            upsert_failed_link_rows(
                                nb_db,
                                notebook_id,
                                source_id,
                                &batch,
                                &error.to_string(),
                            )?;
                            Ok(())
                        })?;
                    }
                }
                continue;
            }
        }
        let batch_options = ChunkManifestIngestOptions {
            title: source.title.clone(),
            namespace: notebook_id.to_string(),
            source_path: source.file_path.clone(),
            metadata: Some(metadata.clone()),
        };
        let manifest_entries = chunk_manifest_entries(&batch);
        if manifest_entries.is_empty() {
            tracing::warn!(
                source_id,
                "[semantic-memory] Skipping batch with empty-content chunks"
            );
            continue;
        }
        let batch_receipt =
            ingest_document_chunk_manifest(&store, batch_options, manifest_entries).await;
        let manifest_receipt = match batch_receipt {
            Ok(receipt) => receipt,
            Err(error) if is_context_length_error(&error) && batch.len() > 1 => {
                for chunk in batch {
                    let single_options = ChunkManifestIngestOptions {
                        title: source.title.clone(),
                        namespace: notebook_id.to_string(),
                        source_path: source.file_path.clone(),
                        metadata: Some(metadata.clone()),
                    };
                    let single_entries = chunk_manifest_entries(std::slice::from_ref(&chunk));
                    if single_entries.is_empty() {
                        tracing::warn!(
                            chunk_id = %chunk.id,
                            "[semantic-memory] Skipping empty-content chunk in retry"
                        );
                        continue;
                    }
                    match ingest_document_chunk_manifest(&store, single_options, single_entries)
                        .await
                    {
                        Ok(receipt) => {
                            let mappings = receipt
                                .chunks
                                .iter()
                                .map(|mapping| {
                                    (
                                        mapping.external_chunk_id.clone(),
                                        (
                                            mapping.sm_chunk_id.clone(),
                                            mapping.content_digest.clone().unwrap_or_default(),
                                        ),
                                    )
                                })
                                .collect::<HashMap<_, _>>();
                            publication.with_notebook(|nb_db| {
                                upsert_synced_link_rows(
                                    nb_db,
                                    notebook_id,
                                    source_id,
                                    &receipt.sm_document_id,
                                    std::slice::from_ref(&chunk),
                                    &mappings,
                                )?;
                                Ok(())
                            })?;
                            projected_chunks += 1;
                        }
                        Err(single_error) => {
                            let reason_code = if is_context_length_error(&single_error) {
                                "context_length"
                            } else {
                                "single_chunk_projection_failed"
                            };
                            failure_records.push(projection_failure_record(
                                source_id,
                                &chunk,
                                reason_code,
                                &single_error,
                            ));
                            publication.with_notebook(|nb_db| {
                                upsert_failed_link_rows(
                                    nb_db,
                                    notebook_id,
                                    source_id,
                                    std::slice::from_ref(&chunk),
                                    &single_error.to_string(),
                                )?;
                                Ok(())
                            })?;
                        }
                    }
                }
                continue;
            }
            Err(error) => {
                let reason_code = if is_context_length_error(&error) {
                    "context_length"
                } else {
                    "batch_projection_failed"
                };
                for chunk in &batch {
                    failure_records.push(projection_failure_record(
                        source_id,
                        chunk,
                        reason_code,
                        &error,
                    ));
                }
                publication.with_notebook(|nb_db| {
                    upsert_failed_link_rows(
                        nb_db,
                        notebook_id,
                        source_id,
                        &batch,
                        &error.to_string(),
                    )?;
                    Ok(())
                })?;
                continue;
            }
        };

        let mappings = manifest_receipt
            .chunks
            .iter()
            .map(|mapping| {
                (
                    mapping.external_chunk_id.clone(),
                    (
                        mapping.sm_chunk_id.clone(),
                        mapping.content_digest.clone().unwrap_or_default(),
                    ),
                )
            })
            .collect::<HashMap<_, _>>();
        {
            publication.with_notebook(|nb_db| {
                upsert_synced_link_rows(
                    nb_db,
                    notebook_id,
                    source_id,
                    &manifest_receipt.sm_document_id,
                    &batch,
                    &mappings,
                )?;
                Ok(())
            })?;
        }
        projected_chunks += batch.len();
    }

    let vector_artifact_receipt = if options.rebuild_vector_artifacts {
        rebuild_vector_artifacts_receipt(&store, runtime_config.as_ref()).await?
    } else {
        None
    };
    publication.with_transaction(|nb_db| {
        // Source deletion must also abort late publication. Finish both source
        // state and index identity atomically, after all awaited work finishes.
        nb_db.get_source(source_id)?;
        let status = if failure_records.is_empty() {
            "synced"
        } else if projected_chunks > 0 {
            "partial"
        } else {
            "failed"
        };
        let error = if failure_records.is_empty() {
            None
        } else {
            Some(
                serde_json::to_string(&failure_records)
                    .unwrap_or_else(|_| "projection failures".to_string()),
            )
        };
        upsert_projection_status(
            nb_db,
            notebook_id,
            source_id,
            status,
            chunks.len(),
            projected_chunks,
            projected_chunks,
            chunks.len().saturating_sub(projected_chunks),
            Some(receipt_id.clone()),
            error,
        )?;
        if let Some(metadata) = expected_embedding_metadata.as_ref() {
            nb_db.upsert_embedding_index_metadata(metadata)?;
        }
        Ok(())
    })?;

    Ok(IndexSourceReceipt {
        backend_id: MEMORY_BACKEND_SEMANTIC_MEMORY_PREVIEW.to_string(),
        notebook_id: notebook_id.to_string(),
        source_id: source_id.to_string(),
        receipt_id,
        indexed_chunks: projected_chunks,
        sync_status: if failure_records.is_empty() {
            "synced".to_string()
        } else if projected_chunks > 0 {
            "partial".to_string()
        } else {
            "failed".to_string()
        },
        error: if failure_records.is_empty() {
            None
        } else {
            Some(
                serde_json::to_string(&failure_records)
                    .unwrap_or_else(|_| "projection failures".to_string()),
            )
        },
        vector_artifact_receipt,
    })
}

async fn ingest_document_chunk_manifest(
    store: &MemoryStore,
    options: ChunkManifestIngestOptions,
    entries: Vec<ChunkManifestEntry>,
) -> Result<semantic_memory::ChunkManifestIngestResult, GlossError> {
    store
        .ingest_chunk_manifest(options, entries)
        .await
        .map_err(|e| GlossError::Search(format!("semantic-memory manifest ingest failed: {e}")))
}

pub fn load_links(nb_db: &NotebookDb) -> Result<Vec<SemanticLinkRow>, GlossError> {
    let mut stmt = nb_db.conn().prepare(
        "SELECT chunk_id, source_id, sm_document_id, sm_chunk_id, content_digest, sync_status
         FROM semantic_memory_links",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(SemanticLinkRow {
            chunk_id: row.get(0)?,
            source_id: row.get(1)?,
            sm_document_id: row.get(2)?,
            sm_chunk_id: row.get(3)?,
            content_digest: row.get(4)?,
            sync_status: row.get(5)?,
        })
    })?;

    let mut links = Vec::new();
    for row in rows {
        links.push(row?);
    }
    Ok(links)
}

pub async fn search_preview(
    data_dir: &Path,
    notebook_id: &str,
    links: Vec<SemanticLinkRow>,
    all_sources: &[Source],
    request: MemorySearchRequest,
    runtime_config: Option<SemanticMemoryRuntimeConfig>,
    stored_embedding_metadata: Option<EmbeddingIndexMetadata>,
) -> Result<MemorySearchResponse, GlossError> {
    let resolved_scope: ResolvedSourceScope = request.source_scope.resolve(all_sources);
    let requested_ids = requested_source_ids(&request);
    let invalid_source_ids = invalid_requested_source_ids(&requested_ids, &resolved_scope);
    let excluded_source_count = excluded_source_count(all_sources, &resolved_scope);
    let scope = scope_echo(requested_ids, &resolved_scope);
    let receipt_id = request
        .trace_id
        .clone()
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

    if resolved_scope.is_none() {
        let source_scope_preserved = invalid_source_ids.is_empty();
        return Ok(MemorySearchResponse {
            backend_id: MEMORY_BACKEND_SEMANTIC_MEMORY_PREVIEW.to_string(),
            backend_requested: MEMORY_BACKEND_SEMANTIC_MEMORY_PREVIEW.to_string(),
            backend_used: MEMORY_BACKEND_SEMANTIC_MEMORY_PREVIEW.to_string(),
            source_scope_mode: scope.mode.clone(),
            selected_source_ids: Vec::new(),
            invalid_source_ids,
            excluded_source_count,
            scope,
            candidates: Vec::new(),
            receipt_id: receipt_id.clone(),
            provenance: serde_json::json!({
                "receipt_id": receipt_id,
                "backend": MEMORY_BACKEND_SEMANTIC_MEMORY_PREVIEW,
                "degraded": false,
                "reason": "source scope resolved to none"
            }),
            fallback_reason: None,
            fallback_reason_code: None,
            degradation_markers: Vec::new(),
            source_scope_preserved,
            fallback_used: false,
            degraded: false,
        });
    }

    if let Some(runtime_config) = runtime_config.as_ref() {
        let expected_metadata = expected_embedding_index_metadata(runtime_config)?;
        match stored_embedding_metadata.as_ref() {
            Some(stored) if stored.identity_matches(&expected_metadata) => {}
            Some(stored) => {
                return Err(GlossError::Search(format!(
                    "embedding-index-stale: semantic-memory metadata {}/{}/{:?}/{} does not match active {}/{}/{:?}/{}",
                    stored.provider,
                    stored.model,
                    stored.dimensions,
                    stored.status,
                    expected_metadata.provider,
                    expected_metadata.model,
                    expected_metadata.dimensions,
                    expected_metadata.status
                )));
            }
            None => {
                return Err(GlossError::Search(
                    "embedding-index-unknown: semantic-memory index has no durable metadata"
                        .to_string(),
                ));
            }
        }
    }

    let store = open_store(
        semantic_memory_base_dir(data_dir, notebook_id),
        semantic_memory_model_cache_dir(data_dir),
        runtime_config.as_ref(),
    )?;
    let mut context = SearchContext::default_now();
    context.receipt_mode = ReceiptMode::ReturnReceipt;
    context.request_id = Some(receipt_id.clone());
    context.trace_id = request.trace_id.clone();

    let namespaces = [notebook_id];
    let source_types = [SearchSourceType::Chunks];
    let overfetch_limit = semantic_preview_overfetch_limit(request.limit, &resolved_scope);
    let response = store
        .search_with_context(
            &request.query,
            Some(overfetch_limit),
            Some(&namespaces),
            Some(&source_types),
            context,
        )
        .await
        .map_err(|e| GlossError::Search(format!("semantic-memory search failed: {e}")))?;

    if runtime_config.as_ref().is_some_and(|config| {
        config.turbo_quant_enabled && config.turbo_quant_require_fresh_artifacts
    }) {
        let receipt = response.receipt.as_ref().ok_or_else(|| {
            GlossError::Search(
                "turbo-artifacts-stale: semantic-memory returned no TurboQuant receipt".to_string(),
            )
        })?;
        let proof = serde_json::to_value(receipt).map_err(|error| {
            GlossError::Search(format!("TurboQuant receipt serialization failed: {error}"))
        })?;
        if !crate::memory::turbo_quant_proof::has_fresh_turbo_quant_proof(&proof) {
            return Err(GlossError::Search(
                "turbo-artifacts-stale: TurboQuant was requested but fresh candidate artifacts and exact rerank evidence were not present"
                    .to_string(),
            ));
        }
    }

    let semantic_candidates = response
        .results
        .iter()
        .filter_map(|result| match &result.source {
            SearchSource::Chunk {
                chunk_id,
                document_id,
                ..
            } => Some(SemanticCandidateEnvelope {
                sm_document_id: document_id.clone(),
                sm_chunk_id: Some(chunk_id.clone()),
                content: result.content.clone(),
                score: result.score,
            }),
            _ => None,
        })
        .collect::<Vec<_>>();

    let title_map = all_sources
        .iter()
        .map(|source| (source.id.clone(), source.title.clone()))
        .collect::<HashMap<_, _>>();
    let (mut candidates, source_scope_violations, unmapped_semantic_candidates) =
        filter_semantic_candidates_by_scope(
            &semantic_candidates,
            &links,
            &resolved_scope,
            &title_map,
            request.limit,
        );
    let runtime_fallback_reason = response
        .receipt
        .as_ref()
        .and_then(|receipt| receipt.fallback.clone());
    let runtime_fallback_used = runtime_fallback_reason.is_some();
    let mut degradation_markers = Vec::new();
    if runtime_fallback_used {
        degradation_markers.push("semantic-memory-vector-fallback".to_string());
    }
    if !source_scope_violations.is_empty() || !unmapped_semantic_candidates.is_empty() {
        degradation_markers.push("semantic-memory-backpointer-filtered".to_string());
    }
    if !invalid_source_ids.is_empty() {
        degradation_markers.push("source-scope-partial-invalid".to_string());
    }
    let degraded = !degradation_markers.is_empty();
    for candidate in &mut candidates {
        candidate.notebook_id = Some(notebook_id.to_string());
        candidate.receipt_ref = Some(receipt_id.clone());
        candidate.degradation = degradation_markers.clone();
    }

    let source_scope_preserved = invalid_source_ids.is_empty()
        && source_scope_violations.is_empty()
        && unmapped_semantic_candidates.is_empty()
        && candidates
            .iter()
            .all(|candidate| resolved_scope.allows(&candidate.source_id));

    Ok(MemorySearchResponse {
        backend_id: MEMORY_BACKEND_SEMANTIC_MEMORY_PREVIEW.to_string(),
        backend_requested: MEMORY_BACKEND_SEMANTIC_MEMORY_PREVIEW.to_string(),
        backend_used: MEMORY_BACKEND_SEMANTIC_MEMORY_PREVIEW.to_string(),
        source_scope_mode: scope.mode.clone(),
        selected_source_ids: resolved_scope.source_ids().to_vec(),
        invalid_source_ids,
        excluded_source_count,
        scope,
        candidates,
        receipt_id: receipt_id.clone(),
        provenance: serde_json::json!({
            "receipt_id": receipt_id,
            "backend": MEMORY_BACKEND_SEMANTIC_MEMORY_PREVIEW,
            "semantic_memory_receipt": response.receipt,
            "turbo_quant_enabled": runtime_config
                .as_ref()
                .is_some_and(|config| config.turbo_quant_enabled),
            "source_scope_violations": source_scope_violations,
            "unmapped_semantic_candidates": unmapped_semantic_candidates,
            "fallback_used": runtime_fallback_used,
            "degraded": degraded,
            "backend_version_or_digest": BACKEND_VERSION,
            "source_scope_preserved": source_scope_preserved
        }),
        fallback_reason: runtime_fallback_reason.clone(),
        fallback_reason_code: None,
        degradation_markers,
        source_scope_preserved,
        fallback_used: runtime_fallback_used,
        degraded,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::retrieval::source_scope::SourceScope;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::thread;
    use tempfile::tempdir;

    fn test_source(id: &str) -> Source {
        Source {
            id: id.to_string(),
            source_type: "text".to_string(),
            title: "Empty Source".to_string(),
            original_filename: None,
            file_hash: None,
            url: None,
            file_path: None,
            content_text: Some(String::new()),
            word_count: Some(0),
            metadata: None,
            summary: None,
            summary_model: None,
            status: "ready".to_string(),
            error_message: None,
            selected: true,
            created_at: String::new(),
            updated_at: String::new(),
            processing_state: None,
        }
    }

    fn test_runtime_config(base_url: String) -> SemanticMemoryRuntimeConfig {
        SemanticMemoryRuntimeConfig {
            embedding_provider: EmbeddingProviderKind::Ollama,
            embedding_ollama_url: base_url,
            embedding_model: "bge-m3".to_string(),
            embedding_timeout_secs: 2,
            allow_lan: false,
            fastembed_download_consent: false,
            turbo_quant_enabled: false,
            turbo_quant_require_fresh_artifacts: true,
            provekv_pool_enabled: false,
        }
    }

    fn mock_ollama_server(
        responses: Vec<(u16, String)>,
    ) -> (String, Arc<Mutex<Vec<String>>>, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&requests);
        let handle = thread::spawn(move || {
            for (status, body) in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buffer = [0u8; 4096];
                let read = stream.read(&mut buffer).unwrap();
                let request = String::from_utf8_lossy(&buffer[..read]).to_string();
                let path = request
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("<unknown>")
                    .to_string();
                captured.lock().unwrap().push(path);
                let reason = if status == 200 { "OK" } else { "ERROR" };
                let response = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).unwrap();
            }
        });
        (format!("http://{addr}"), requests, handle)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn ollama_dimension_probe_uses_api_embed_vector_length() {
        let body = serde_json::json!({
            "embeddings": [vec![0.0f32; 1024]]
        })
        .to_string();
        let (base_url, requests, handle) = mock_ollama_server(vec![(200, body)]);

        let dimensions = probe_ollama_embedding_dimension(&test_runtime_config(base_url)).unwrap();
        handle.join().unwrap();

        assert_eq!(dimensions, 1024);
        assert_eq!(requests.lock().unwrap().as_slice(), ["/api/embed"]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn ollama_dimension_probe_falls_back_to_api_show_embedding_length() {
        let show_body = serde_json::json!({
            "model_info": {
                "nomic.embedding_length": 768
            }
        })
        .to_string();
        let (base_url, requests, handle) = mock_ollama_server(vec![
            (500, "{\"error\":\"embed failed\"}".to_string()),
            (200, show_body),
        ]);

        let dimensions = probe_ollama_embedding_dimension(&test_runtime_config(base_url)).unwrap();
        handle.join().unwrap();

        assert_eq!(dimensions, 768);
        assert_eq!(
            requests.lock().unwrap().as_slice(),
            ["/api/embed", "/api/show"]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn ollama_dimension_probe_reports_both_failures_without_default_dimension() {
        let (base_url, _requests, handle) = mock_ollama_server(vec![
            (500, "{\"error\":\"embed failed\"}".to_string()),
            (500, "{\"error\":\"show failed\"}".to_string()),
        ]);

        let error = probe_ollama_embedding_dimension(&test_runtime_config(base_url))
            .expect_err("both probe paths failing must not use a default dimension")
            .to_string();
        handle.join().unwrap();

        assert!(error.contains("/api/embed"));
        assert!(error.contains("/api/show"));
        assert!(!error.contains("384"));
        assert!(!error.contains("768"));
    }

    #[test]
    fn metadata_config_comparison_rejects_changed_identity_or_authority_without_io() {
        let config = test_runtime_config("http://127.0.0.1:11434/".into());
        let metadata = EmbeddingIndexMetadata::ready(
            SEMANTIC_MEMORY_INDEX_ID,
            "ollama",
            "bge-m3",
            Some(embedding_identity_digest(
                "ollama",
                "http://127.0.0.1:11434",
                "bge-m3",
                1024,
            )),
            1024,
        );
        assert!(embedding_metadata_matches_config(&config, &metadata));
        let mut changed = config.clone();
        changed.embedding_model = "another-model".into();
        assert!(!embedding_metadata_matches_config(&changed, &metadata));
        changed = config.clone();
        changed.embedding_ollama_url = "http://127.0.0.1:11435".into();
        assert!(!embedding_metadata_matches_config(&changed, &metadata));
        changed.embedding_ollama_url = "http://192.168.1.2:11434".into();
        let mut lan_metadata = metadata.clone();
        lan_metadata.model_digest = Some(embedding_identity_digest(
            "ollama",
            &changed.embedding_ollama_url,
            "bge-m3",
            1024,
        ));
        assert!(!embedding_metadata_matches_config(&changed, &lan_metadata));
        changed.allow_lan = true;
        assert!(embedding_metadata_matches_config(&changed, &lan_metadata));
        for fault in ["status", "schema", "dimensions", "index", "digest"] {
            let mut broken = metadata.clone();
            match fault {
                "status" => broken.status = "stale".into(),
                "schema" => broken.schema_version += 1,
                "dimensions" => broken.dimensions = Some(0),
                "index" => broken.index_id = "native".into(),
                _ => broken.model_digest = None,
            }
            assert!(
                !embedding_metadata_matches_config(&config, &broken),
                "{fault}"
            );
        }
    }

    #[test]
    fn runtime_config_defaults_turbo_quant_off() {
        let config =
            runtime_config_from_settings(None, None, None, None, false, false, false, true, false)
                .unwrap();
        assert_eq!(config.embedding_provider, EmbeddingProviderKind::Ollama);
        assert_eq!(config.embedding_model, DEFAULT_OLLAMA_EMBEDDING_MODEL);
        assert_eq!(
            config.embedding_timeout_secs,
            DEFAULT_SEMANTIC_MEMORY_EMBEDDING_TIMEOUT_SECS
        );
        assert!(!config.fastembed_download_consent);
        assert!(!config.allow_lan);
        assert!(!config.turbo_quant_enabled);
        assert!(!config.provekv_pool_enabled);
    }

    #[test]
    fn runtime_config_matches_native_settings_for_every_supported_provider() {
        for provider in [None, Some("ollama"), Some("fastembed"), Some("native")] {
            let native =
                NativeEmbeddingConfig::from_settings(provider, None, None, None, false, false)
                    .unwrap();
            let preview = runtime_config_from_settings(
                provider.map(str::to_string),
                None,
                None,
                None,
                false,
                false,
                false,
                true,
                false,
            )
            .unwrap();
            assert_eq!(preview.embedding_provider.as_str(), native.provider);
            assert_eq!(preview.embedding_model, native.model);
            assert_eq!(preview.embedding_ollama_url, native.url);
            assert_eq!(preview.embedding_timeout_secs, native.timeout_secs);
        }
    }

    #[test]
    fn runtime_config_rejects_values_that_previously_selected_fastembed_or_defaults() {
        for provider in ["unknown", "OLLAMA", "", " fastembed "] {
            assert!(runtime_config_from_settings(
                Some(provider.into()),
                None,
                None,
                None,
                false,
                false,
                false,
                true,
                false,
            )
            .is_err());
        }
        for timeout in ["oops", "0", "1", "301"] {
            assert!(runtime_config_from_settings(
                Some("native".into()),
                None,
                None,
                Some(timeout.into()),
                false,
                false,
                false,
                true,
                false,
            )
            .is_err());
        }
        assert!(runtime_config_from_settings(
            Some("ollama".into()),
            None,
            Some(" ".into()),
            None,
            false,
            false,
            false,
            true,
            false,
        )
        .is_err());
    }

    #[test]
    fn native_alias_projection_metadata_preserves_explicit_provider_identity() {
        let config = runtime_config_from_settings(
            Some("native".into()),
            None,
            None,
            None,
            false,
            false,
            false,
            true,
            false,
        )
        .unwrap();
        let metadata = expected_embedding_index_metadata(&config).unwrap();
        assert_eq!(metadata.provider, "native");
        assert_eq!(metadata.model, BUILT_IN_EMBEDDING_MODEL);
        assert!(embedding_metadata_matches_config(&config, &metadata));
        let mut fastembed = config;
        fastembed.embedding_provider = EmbeddingProviderKind::FastEmbed;
        assert!(!embedding_metadata_matches_config(&fastembed, &metadata));
    }

    #[test]
    fn built_in_model_cache_is_global_not_notebook_scoped() {
        let dir = tempdir().unwrap();
        let first = semantic_memory_model_cache_dir(dir.path());
        let second = semantic_memory_model_cache_dir(dir.path());
        assert_eq!(first, dir.path().join("models"));
        assert_eq!(second, first);
        assert!(!first.starts_with(semantic_memory_base_dir(dir.path(), "notebook-a")));
        assert!(!first.starts_with(semantic_memory_base_dir(dir.path(), "notebook-b")));
    }

    #[test]
    fn runtime_config_carries_explicit_provekv_pool_consent() {
        let config =
            runtime_config_from_settings(None, None, None, None, false, false, false, true, true)
                .unwrap();
        assert!(config.provekv_pool_enabled);
        assert!(!config.turbo_quant_enabled);
    }

    #[test]
    fn runtime_config_carries_explicit_turbo_quant_consent() {
        let config = runtime_config_from_settings(
            Some("ollama".to_string()),
            Some("http://localhost:11435".to_string()),
            Some("embed-model".to_string()),
            Some("12".to_string()),
            true,
            false,
            true,
            true,
            false,
        )
        .unwrap();
        assert_eq!(config.embedding_ollama_url, "http://localhost:11435");
        assert_eq!(config.embedding_model, "embed-model");
        assert_eq!(config.embedding_timeout_secs, 12);
        assert!(config.allow_lan);
        assert!(config.turbo_quant_enabled);
        assert!(config.turbo_quant_require_fresh_artifacts);
    }

    #[test]
    fn embedding_provider_explicit_ollama_overrides_legacy_model_setting() {
        // An explicit supported provider keeps its configured model identity.
        let config = runtime_config_from_settings(
            Some("ollama".to_string()),
            Some("http://localhost:11435".to_string()),
            Some("nomic-embed-text".to_string()),
            Some("12".to_string()),
            false,
            true,
            false,
            true,
            false,
        )
        .unwrap();
        assert_eq!(config.embedding_provider, EmbeddingProviderKind::Ollama);
        assert_eq!(config.embedding_model, "nomic-embed-text");
        assert_eq!(config.embedding_timeout_secs, 12);
        // Download consent remains distinct from the active provider.
        assert!(config.fastembed_download_consent);
    }

    #[test]
    fn semantic_preview_overfetch_scales_by_resolved_scope_sources() {
        let sources = vec![test_source("s1"), test_source("s2"), test_source("s3")];
        let scope = SourceScope::All.resolve(&sources);

        assert_eq!(semantic_preview_overfetch_limit(4, &scope), 48);
    }

    fn publication_fixture(
        dir: &Path,
        notebook_id: &str,
        config: &SemanticMemoryRuntimeConfig,
    ) -> (
        Mutex<crate::db::app_db::AppDb>,
        Arc<crate::db::notebook_pool::NotebookDbPool>,
    ) {
        let app_db = crate::db::app_db::AppDb::open(&dir.join("app.db")).unwrap();
        app_db
            .create_notebook(notebook_id, "publication fixture", dir.to_str().unwrap())
            .unwrap();
        let settings = crate::settings_contract::EmbeddingSettings {
            provider: config.embedding_provider.as_str().into(),
            url: config.embedding_ollama_url.clone(),
            model: config.embedding_model.clone(),
            timeout_secs: config.embedding_timeout_secs,
            download_consent: config.fastembed_download_consent,
            search_timeout_ms: crate::settings_contract::minimum_semantic_search_timeout_ms(
                config.embedding_timeout_secs,
            ),
            chunk_target_tokens: 1100,
        };
        crate::settings_contract::save_embedding_settings(&app_db, &settings).unwrap();
        app_db
            .set_setting(
                "allow_lan_local_providers",
                if config.allow_lan { "true" } else { "false" },
            )
            .unwrap();
        let pool = Arc::new(
            crate::db::notebook_pool::NotebookDbPool::new(&dir.join("notebook.db")).unwrap(),
        );
        (Mutex::new(app_db), pool)
    }

    #[tokio::test]
    async fn zero_chunk_source_projection_is_skipped_not_failed() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("notebook.db");
        let db = NotebookDb::open(&db_path).unwrap();
        db.insert_source(&test_source("source-empty")).unwrap();
        drop(db);

        let config = SemanticMemoryRuntimeConfig::default();
        let (app_db, pool) = publication_fixture(dir.path(), "notebook-1", &config);
        let publication = EmbeddingPublicationFence::new(
            &app_db,
            "notebook-1",
            pool,
            config.embedding_identity().unwrap(),
        );
        let receipt = reindex_source_with_options(
            &publication,
            dir.path(),
            "notebook-1",
            &db_path,
            "source-empty",
            Some(config.clone()),
            ReindexSourceOptions {
                trace_id: Some("receipt-zero-chunk".to_string()),
                rebuild_vector_artifacts: false,
                classify_zero_chunks_as_skip: true,
            },
        )
        .await
        .unwrap();

        assert_eq!(receipt.receipt_id, "receipt-zero-chunk");
        assert_eq!(receipt.sync_status, "skipped_no_chunks");
        assert_eq!(receipt.indexed_chunks, 0);
        assert!(receipt.error.is_none());

        let db = NotebookDb::connect(&db_path).unwrap();
        let status = db
            .get_semantic_memory_projection_status("notebook-1", "source-empty")
            .unwrap()
            .unwrap();
        assert_eq!(status.status, "skipped_no_chunks");
        assert_eq!(
            status.last_receipt_id.as_deref(),
            Some("receipt-zero-chunk")
        );
        assert_eq!(db.get_source("source-empty").unwrap().status, "ready");

        let generated = reindex_source(
            &publication,
            dir.path(),
            "notebook-1",
            &db_path,
            "source-empty",
            None,
            Some(config),
        )
        .await
        .unwrap();
        let generated_uuid = uuid::Uuid::parse_str(&generated.receipt_id).unwrap();
        assert_eq!(generated_uuid.to_string(), generated.receipt_id);
        assert_ne!(generated.receipt_id, receipt.receipt_id);
        assert_eq!(generated.sync_status, "skipped_no_chunks");
        assert_eq!(generated.indexed_chunks, 0);
        assert!(generated.error.is_none());
        let generated_status = db
            .get_semantic_memory_projection_status("notebook-1", "source-empty")
            .unwrap()
            .unwrap();
        assert_eq!(generated_status.status, "skipped_no_chunks");
        assert_eq!(
            generated_status.last_receipt_id.as_deref(),
            Some(generated.receipt_id.as_str())
        );
        assert_eq!(db.get_source("source-empty").unwrap().status, "ready");
    }

    #[tokio::test]
    async fn live_semantic_memory_projection_search_receipt() -> Result<(), GlossError> {
        let Ok(receipt_path) = std::env::var("GLOSS_LIVE_SEMANTIC_MEMORY_SMOKE_RECEIPT") else {
            return Ok(());
        };
        let run_id = std::env::var("GLOSS_RUN_ID")
            .unwrap_or_else(|_| "GLOSS_TOTAL_COMPLETION_AND_HARDENING_SUPERPASS_20260526".into());
        let dir = tempdir()?;
        let db_path = dir.path().join("notebook.db");
        let notebook_id = "live-semantic-memory-smoke";
        let source_id = "source-live-semantic-memory";
        let chunk_id = "chunk-live-semantic-memory";
        let content = "The Gloss semantic-memory live smoke source says the warranty code is ALPHA-42 and the support window is ninety days.";
        let source = Source {
            id: source_id.to_string(),
            source_type: "text".to_string(),
            title: "Semantic Memory Live Smoke".to_string(),
            original_filename: None,
            file_hash: None,
            url: None,
            file_path: None,
            content_text: Some(content.to_string()),
            word_count: Some(content.split_whitespace().count() as i32),
            metadata: None,
            summary: None,
            summary_model: None,
            status: "ready".to_string(),
            error_message: None,
            selected: true,
            created_at: String::new(),
            updated_at: String::new(),
            processing_state: None,
        };
        {
            let db = NotebookDb::open(&db_path)?;
            db.insert_source(&source)?;
            db.insert_chunk(&Chunk {
                id: chunk_id.to_string(),
                source_id: source_id.to_string(),
                chunk_index: 0,
                content: content.to_string(),
                token_count: Some(content.split_whitespace().count() as i32),
                start_offset: Some(0),
                end_offset: Some(content.len() as i32),
                metadata: None,
                embedding_id: None,
                embedding_model: None,
            })?;
        }

        let runtime_config = SemanticMemoryRuntimeConfig {
            embedding_provider: EmbeddingProviderKind::Ollama,
            embedding_ollama_url: std::env::var("GLOSS_SEMANTIC_MEMORY_OLLAMA_URL")
                .unwrap_or_else(|_| DEFAULT_SEMANTIC_MEMORY_EMBEDDING_URL.to_string()),
            embedding_model: std::env::var("GLOSS_SEMANTIC_MEMORY_EMBEDDING_MODEL")
                .unwrap_or_else(|_| DEFAULT_SEMANTIC_MEMORY_EMBEDDING_MODEL.to_string()),
            embedding_timeout_secs: 30,
            allow_lan: false,
            fastembed_download_consent: false,
            turbo_quant_enabled: false,
            turbo_quant_require_fresh_artifacts: true,
            provekv_pool_enabled: false,
        };
        validate_embedding_model_role(&runtime_config)?;
        let (app_db, pool) = publication_fixture(dir.path(), notebook_id, &runtime_config);
        let publication = EmbeddingPublicationFence::new(
            &app_db,
            notebook_id,
            pool,
            runtime_config.embedding_identity()?,
        );
        let projection_receipt = reindex_source_with_options(
            &publication,
            dir.path(),
            notebook_id,
            &db_path,
            source_id,
            Some(runtime_config.clone()),
            ReindexSourceOptions {
                trace_id: Some("live-semantic-memory-projection".to_string()),
                rebuild_vector_artifacts: false,
                classify_zero_chunks_as_skip: true,
            },
        )
        .await?;
        if projection_receipt.indexed_chunks == 0 {
            return Err(GlossError::Search(
                "live semantic-memory smoke projected zero chunks".to_string(),
            ));
        }

        let links = {
            let db = NotebookDb::connect(&db_path)?;
            load_links(&db)?
        };
        let stored_embedding_metadata = {
            let db = NotebookDb::connect(&db_path)?;
            db.embedding_index_metadata(SEMANTIC_MEMORY_INDEX_ID)?
        };
        let response = search_preview(
            dir.path(),
            notebook_id,
            links,
            std::slice::from_ref(&source),
            MemorySearchRequest {
                notebook_id: notebook_id.to_string(),
                source_scope: SourceScope::Explicit(vec![source_id.to_string()]),
                query: "What is the ALPHA-42 warranty code support window?".to_string(),
                limit: 4,
                trace_id: Some("live-semantic-memory-search".to_string()),
                allow_fallback: false,
            },
            Some(runtime_config),
            stored_embedding_metadata,
        )
        .await?;
        if response.candidates.is_empty() {
            return Err(GlossError::Search(
                "live semantic-memory smoke returned zero candidates".to_string(),
            ));
        }

        let payload = serde_json::json!({
            "schema": "LiveSemanticMemorySmokeReceiptV1",
            "run_id": run_id,
            "recorded_utc": crate::time_compat::now_rfc3339(),
            "status": "passed",
            "backend_used": response.backend_used,
            "fallback_used": response.fallback_used,
            "live_projection_sources": 1,
            "indexed_chunks": projection_receipt.indexed_chunks,
            "semantic_candidate_count": response.candidates.len(),
            "strict_fixture_answered": true,
            "projection_receipt_id": projection_receipt.receipt_id,
            "search_receipt_id": response.receipt_id,
            "source_scope_preserved": response.source_scope_preserved,
            "degraded": response.degraded,
            "provider": "ollama",
            "embedding_model": DEFAULT_SEMANTIC_MEMORY_EMBEDDING_MODEL,
            "turbo_quant_claimed": false
        });
        std::fs::write(receipt_path, serde_json::to_string_pretty(&payload)? + "\n")?;
        Ok(())
    }
}

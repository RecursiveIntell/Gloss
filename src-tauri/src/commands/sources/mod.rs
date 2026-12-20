mod url_fetch_policy;
use url_fetch_policy::{canonical_url_for_fetch, pinned_url_client};

use crate::db::app_db::ModelRecord;
use crate::db::notebook_db::{Chunk, NotebookStats, SemanticMemoryProjectionSummary, Source};
use crate::error::GlossError;
use crate::features;
use crate::ingestion::chunk::chunk_text_with_title;
use crate::ingestion::extract::extract_text_with_metadata;
use crate::ingestion::import_capability::{
    classify_import_extension, import_capability_matrix, ImportCapability,
};
use crate::jobs::{self, GlossJob};
use crate::memory::backend::MemorySearchBackend;
use crate::memory::gloss_local::GlossLocalMemoryBackend;
#[cfg(feature = "semantic-memory-backend")]
use crate::memory::semantic_memory_adapter;
use crate::memory::{
    compare_memory_backends_for_notebook, EmbeddingIndexStatusView, MemoryBackendComparison,
    MemoryBackendStatus, MemorySearchRequest, RetrievalCoverage, RetrievalReasonCode,
    SemanticMemoryLinkStatus, MEMORY_BACKEND_GLOSS_LOCAL,
};
use crate::redaction::redact_path;
use crate::retrieval::source_scope::SourceScope;
use crate::state::{ActiveCounterGuard, AppState, SUMMARY_MODE_AUTO, SUMMARY_MODE_MANUAL};
use futures::StreamExt;
use regex;
use reqwest::Url;
use rusqlite::OptionalExtension;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::{Emitter, Manager, State};
use tauri_queue::{QueueJob, QueueManager, QueuePriority};

// Profile status is owned by settings.rs through get_semantic_memory_profile_status.

/// Explicit repair of the derived native index. Canonical chunks are retained.
#[tauri::command]
pub async fn native_dense_rebuild(
    notebook_id: String,
    app_handle: tauri::AppHandle,
) -> Result<crate::ingestion::dense::NativeDenseRebuildReceipt, GlossError> {
    native_dense_rebuild_inner(notebook_id, app_handle, None).await
}

async fn native_dense_rebuild_inner(
    notebook_id: String,
    app_handle: tauri::AppHandle,
    retry_source: Option<String>,
) -> Result<crate::ingestion::dense::NativeDenseRebuildReceipt, GlossError> {
    tokio::task::spawn_blocking(move || {
        let state = app_handle.state::<AppState>();
        // The worker owns both permits until it actually finishes, including
        // when a caller drops the IPC future while blocking work is running.
        let _inference =
            crate::ingestion::native_gates::acquire_blocking(&state.gpu_gate, &state.llm_gate)?;
        state.ensure_embedder_guarded(Some(&app_handle), &_inference)?;
        let _ingestion = ActiveCounterGuard::new(&state.ingestion_active, "ingestion_active");
        let service = state
            .embedder
            .read()
            .map_err(|e| GlossError::Other(e.to_string()))?
            .as_ref()
            .cloned()
            .ok_or_else(|| GlossError::Embedding("Embedder not initialized".into()))?;
        let config = service
            .configured_identity
            .as_ref()
            .ok_or_else(|| GlossError::Embedding("Embedding configuration is missing".into()))?;
        let metadata = crate::db::notebook_db::EmbeddingIndexMetadata::ready(
            crate::db::notebook_db::NATIVE_HNSW_INDEX_ID,
            service.provider_id(),
            service.model_id(),
            service.model_digest(),
            service.dims(),
        );
        let db_path = state.notebook_db_path(&notebook_id)?;
        let path = crate::ingestion::dense::native_dense_artifact_path(
            db_path
                .parent()
                .ok_or_else(|| GlossError::Other("Notebook path is missing".into()))?,
        );
        let db = crate::db::notebook_db::NotebookDb::connect(&db_path)?;
        let ensure_current_notebook = |app_db: &crate::db::app_db::AppDb| {
            if PathBuf::from(app_db.get_notebook(&notebook_id)?.directory).join("notebook.db")
                != db_path
            {
                return Err(GlossError::Embedding(
                    "Notebook location changed during rebuild; retry required".into(),
                ));
            }
            Ok(())
        };
        let rebuild = {
            let app_db = state
                .app_db
                .lock()
                .map_err(|e| GlossError::Other(e.to_string()))?;
            ensure_current_notebook(&app_db)?;
            if &crate::ingestion::embedding_contract::NativeEmbeddingConfig::read(&app_db)?
                != config
            {
                return Err(GlossError::Embedding(
                    "Embedding configuration changed; retry required".into(),
                ));
            }
            crate::ingestion::dense::begin_dense_rebuild(&db, &metadata, retry_source.as_deref())?
        };
        let result = (|| {
            let candidate = rebuild.build(|chunks| {
                service.embed_batch(
                    &chunks
                        .iter()
                        .map(|chunk| chunk.content.as_str())
                        .collect::<Vec<_>>(),
                )
            })?;
            let app_db = state
                .app_db
                .lock()
                .map_err(|e| GlossError::Other(e.to_string()))?;
            ensure_current_notebook(&app_db)?;
            if &crate::ingestion::embedding_contract::NativeEmbeddingConfig::read(&app_db)?
                != config
            {
                return Err(GlossError::Embedding(
                    "Embedding configuration changed during rebuild; retry required".into(),
                ));
            }
            rebuild.publish(&db, &path, &candidate)
        })();
        if let Err(error) = &result {
            rebuild.fail(&db, &error.to_string())?;
        }
        state
            .hnsw_indices
            .lock()
            .map_err(|e| GlossError::Other(e.to_string()))?
            .remove(&notebook_id);
        state
            .hnsw_index_dims
            .lock()
            .map_err(|e| GlossError::Other(e.to_string()))?
            .remove(&notebook_id);
        result
    })
    .await
    .map_err(|e| GlossError::Other(format!("Native rebuild task failed: {e}")))?
}

/// Read the configured chunk target tokens from app_db settings.
fn read_chunk_target_tokens(state: &AppState) -> usize {
    state
        .app_db
        .lock()
        .ok()
        .and_then(|db| db.get_setting("chunk_target_tokens").ok().flatten())
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(1100)
}

#[derive(Debug, Serialize)]
pub struct SourceContent {
    pub content_text: Option<String>,
    pub word_count: Option<i32>,
}

#[derive(Debug, Serialize)]
pub struct SemanticMemorySourceProjectionError {
    pub source_id: String,
    pub title: String,
    pub error: String,
}

#[derive(Debug, Serialize)]
pub struct SemanticMemoryBackfillReceipt {
    pub notebook_id: String,
    pub receipt_id: String,
    pub total_sources: usize,
    pub chunk_bearing_sources: usize,
    pub projected_sources: usize,
    pub skipped_no_chunks: usize,
    pub failed_sources: usize,
    pub stale_sources: usize,
    pub total_chunks: usize,
    pub projected_chunks: usize,
    pub errors: Vec<SemanticMemorySourceProjectionError>,
    pub vector_artifact_receipt: Option<serde_json::Value>,
    pub projection_summary: SemanticMemoryProjectionSummary,
}

pub use crate::memory::turbo_quant_proof::VectorArtifactStatus;

#[derive(Debug, Serialize)]
pub struct RetrievalDiagnostics {
    pub query: String,
    pub scope_kind: String,
    pub scoped_sources: usize,
    pub scoped_chunks: usize,
    pub fts_indexed_chunks: usize,
    pub bm25_hit_count: usize,
    pub semantic_links_total: usize,
    pub semantic_links_healthy: usize,
    pub semantic_links_missing: usize,
    pub semantic_links_degraded: usize,
    pub semantic_search_attempted: bool,
    pub semantic_candidate_count: usize,
    pub candidate_backend: Option<String>,
    pub fallback_allowed: bool,
    pub fallback_used: bool,
    pub fallback_reason: Option<String>,
    pub retrieval_mode: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct RetrievalProbeReceipt {
    pub receipt_id: String,
    pub notebook_id: String,
    pub query_digest: String,
    pub source_scope_kind: String,
    pub scoped_sources: usize,
    pub scoped_chunks: usize,
    pub backend_requested: String,
    pub backend_used: String,
    pub bm25_candidates: usize,
    pub vector_candidates: usize,
    pub tq_candidates: usize,
    pub candidate_backend: Option<String>,
    pub artifact_generation_id: Option<String>,
    pub vector_artifact_manifest_digest: Option<String>,
    pub exact_rerank: bool,
    pub exact_rerank_count: usize,
    pub fallback_used: bool,
    pub fallback_reason: Option<String>,
    pub degradation_markers: Vec<String>,
}

/// Classify a file extension into (source_type, optional language) after the
/// strict import capability boundary has accepted it.
fn classify_extension(ext: &str) -> Result<(&'static str, Option<&'static str>), GlossError> {
    let capability = classify_import_extension(ext);
    if !capability.is_importable() {
        return Err(GlossError::Ingestion {
            source_id: String::new(),
            message: format!(
                "Unsupported import format '{}': {}",
                if ext.is_empty() { "(none)" } else { ext },
                capability.reason
            ),
        });
    }
    let source_type = capability
        .source_type
        .ok_or_else(|| GlossError::Ingestion {
            source_id: String::new(),
            message: format!(
                "Unsupported import format '{}': {}",
                if ext.is_empty() { "(none)" } else { ext },
                capability.reason
            ),
        })?;
    Ok((source_type, capability.language))
}

fn merge_source_metadata(
    existing_metadata: Option<&str>,
    key: &str,
    value: serde_json::Value,
) -> serde_json::Value {
    let mut metadata = existing_metadata
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
        .filter(|value| value.is_object())
        .unwrap_or_else(|| serde_json::json!({}));
    metadata[key] = value;
    metadata
}

fn hash_file(path: &Path) -> Result<String, GlossError> {
    let file = File::open(path).map_err(|e| GlossError::Ingestion {
        source_id: String::new(),
        message: format!("Failed to open file: {}", e),
    })?;
    let mut reader = BufReader::new(file);
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];

    loop {
        let read = reader.read(&mut buf).map_err(|e| GlossError::Ingestion {
            source_id: String::new(),
            message: format!("Failed to read file: {}", e),
        })?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }

    Ok(format!("{:x}", hasher.finalize()))
}

/// Create a file source record: copies file to notebook dir, inserts DB row.
/// Returns (source_id, source_type).
///
/// When `import_root` is provided (folder imports), the title uses the relative
/// path including the root folder name (e.g. `agent-graph/src/node.rs`) instead
/// of just the bare filename.
fn create_file_source(
    notebook_id: &str,
    source_path: &Path,
    import_root: Option<&Path>,
    state: &AppState,
) -> Result<(String, String), GlossError> {
    let filename = source_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("unknown")
        .to_string();

    // For folder imports, use relative path as title
    // e.g., "agent-graph/src/node.rs" when importing ~/Coding/Libraries/
    let title = if let Some(root) = import_root {
        source_path
            .strip_prefix(root)
            .unwrap_or(source_path)
            .to_string_lossy()
            .to_string()
    } else {
        filename.clone()
    };

    let extension = source_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();

    let (source_type, language) = classify_extension(&extension)?;

    // Stream the file through the hasher so large media files do not allocate
    // their full contents in memory during folder import.
    let hash = hash_file(source_path)?;

    // Check for existing source with same hash (dedup on re-import)
    let existing = state.with_notebook_db(notebook_id, |db| db.source_exists_by_hash(&hash))?;
    if existing {
        tracing::debug!(file = %redact_path(source_path), "Skipping duplicate (hash match)");
        return Err(GlossError::Ingestion {
            source_id: String::new(),
            message: "duplicate".to_string(),
        });
    }

    // Copy file to notebook sources directory
    let nb_dir = {
        let app_db = state
            .app_db
            .lock()
            .map_err(|e| GlossError::Other(e.to_string()))?;
        let nb = app_db.get_notebook(notebook_id)?;
        PathBuf::from(nb.directory)
    };

    let dest_filename = if extension.is_empty() {
        hash[..16].to_string()
    } else {
        format!("{}.{}", &hash[..16], extension)
    };
    let dest_path = nb_dir.join("sources").join(&dest_filename);

    // Skip copy if destination already exists (dedup)
    if !dest_path.exists() {
        std::fs::copy(source_path, &dest_path)?;
    }

    // Build metadata JSON with language if present
    let metadata = language.map(|lang| serde_json::json!({ "language": lang }).to_string());

    // Create source record
    let source_id = uuid::Uuid::new_v4().to_string();
    let source = Source {
        id: source_id.clone(),
        source_type: source_type.to_string(),
        title,
        original_filename: Some(filename),
        file_hash: Some(hash),
        url: None,
        file_path: Some(dest_filename),
        content_text: None,
        word_count: None,
        metadata,
        summary: None,
        summary_model: None,
        status: "pending".to_string(),
        error_message: None,
        selected: true,
        created_at: String::new(),
        updated_at: String::new(),
        processing_state: None,
    };

    state.with_notebook_db_write(notebook_id, |db| db.insert_source(&source))?;
    sync_notebook_source_count(state, notebook_id)?;

    Ok((source_id, source_type.to_string()))
}

#[tauri::command]
pub async fn list_sources(
    notebook_id: String,
    state: State<'_, AppState>,
) -> Result<Vec<Source>, GlossError> {
    state.with_notebook_db(&notebook_id, |db| db.list_sources())
}

#[tauri::command]
pub async fn set_selected_sources(
    notebook_id: String,
    selected_source_ids: Vec<String>,
    state: State<'_, AppState>,
) -> Result<(), GlossError> {
    state.with_notebook_db_write(&notebook_id, |db| {
        db.set_selected_sources(&selected_source_ids)
    })?;
    invalidate_suggested_questions(&state, &notebook_id);
    Ok(())
}

/// Options for controlling ingestion behavior during batch imports.
struct IngestionOpts {
    /// Run semantic embedding + HNSW indexing for this source.
    embed_chunks: bool,
    /// Queue a background summary job after ingestion
    queue_summary: bool,
    /// Emit intermediate status events (extracting, chunking, embedding).
    emit_progress: bool,
    /// Emit the terminal ready/error event to the frontend.
    /// Batch folder imports suppress these per-source events and rely on the
    /// final list refresh instead to avoid flooding the renderer.
    emit_final_status: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IngestionTerminalState {
    Ready,
    Error,
    DeletedDuringIngestion,
    SkippedUnsupported,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct IngestionTerminalCounts {
    ready: usize,
    failed: usize,
    skipped_unsupported: usize,
    cancelled_superseded: usize,
}

impl IngestionTerminalCounts {
    fn record(&mut self, terminal_state: IngestionTerminalState) {
        match terminal_state {
            IngestionTerminalState::Ready => self.ready += 1,
            IngestionTerminalState::Error => self.failed += 1,
            IngestionTerminalState::DeletedDuringIngestion => self.cancelled_superseded += 1,
            IngestionTerminalState::SkippedUnsupported => self.skipped_unsupported += 1,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct ImportBatchPerformanceReceipt {
    schema: &'static str,
    elapsed_ms: u128,
    scan_ms: u128,
    source_create_ms: u128,
    ingestion_ms: u128,
    index_save_ms: u128,
    found_per_second: f64,
    created_per_second: f64,
    ingested_ready_per_second: f64,
}

struct ImportBatchPerformanceInput {
    elapsed_ms: u128,
    scan_ms: u128,
    source_create_ms: u128,
    ingestion_ms: u128,
    index_save_ms: u128,
    found: usize,
    created: usize,
    ingested_ready: usize,
}

fn import_batch_performance_receipt(
    input: ImportBatchPerformanceInput,
) -> ImportBatchPerformanceReceipt {
    ImportBatchPerformanceReceipt {
        schema: "ImportBatchPerformanceReceiptV1",
        elapsed_ms: input.elapsed_ms,
        scan_ms: input.scan_ms,
        source_create_ms: input.source_create_ms,
        ingestion_ms: input.ingestion_ms,
        index_save_ms: input.index_save_ms,
        found_per_second: per_second(input.found, input.elapsed_ms),
        created_per_second: per_second(input.created, input.elapsed_ms),
        ingested_ready_per_second: per_second(input.ingested_ready, input.elapsed_ms),
    }
}

fn per_second(count: usize, elapsed_ms: u128) -> f64 {
    if elapsed_ms == 0 {
        count as f64
    } else {
        (count as f64 * 1000.0) / elapsed_ms as f64
    }
}

impl Default for IngestionOpts {
    fn default() -> Self {
        Self {
            embed_chunks: crate::state::NATIVE_SEMANTIC_INDEXING_ENABLED,
            queue_summary: true,
            emit_progress: true,
            emit_final_status: true,
        }
    }
}

/// Run the full ingestion pipeline: extract → chunk → embed.
/// After success, queues a background summary job if an LLM model is configured.
fn run_ingestion(
    notebook_id: &str,
    source_id: &str,
    state: &AppState,
    app_handle: &tauri::AppHandle,
    queue: &Arc<QueueManager>,
) {
    let _ = run_ingestion_inner(
        notebook_id,
        source_id,
        state,
        app_handle,
        queue,
        IngestionOpts::default(),
    );
}

fn run_ingestion_inner(
    notebook_id: &str,
    source_id: &str,
    state: &AppState,
    app_handle: &tauri::AppHandle,
    queue: &Arc<QueueManager>,
    opts: IngestionOpts,
) -> IngestionTerminalState {
    // Signal that ingestion is active so the summary loop yields. The guard
    // finalizes the counter on early returns or panic unwind.
    let _ingestion_guard = ActiveCounterGuard::new(&state.ingestion_active, "ingestion_active");

    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<IngestionTerminalState, GlossError> {
        // Get notebook dir + source record
        let nb_dir = {
            // Poison recovery: a one-off panic elsewhere must not brick imports.
            let app_db = state.app_db.lock().unwrap_or_else(|e| e.into_inner());
            let nb = app_db.get_notebook(notebook_id)?;
            PathBuf::from(nb.directory)
        };

        let target_tokens = {
            let app_db = state.app_db.lock().unwrap_or_else(|e| e.into_inner());
            app_db
                .get_setting("chunk_target_tokens")
                .ok()
                .flatten()
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(1100)
        };

        let source = state.with_notebook_db(notebook_id, |db| db.get_source(source_id))?;

        // 1. Extract text
        if opts.emit_progress {
            emit_status(app_handle, notebook_id, source_id, "extracting", None);
        }
        let extracted = extract_text_with_metadata(&source, &nb_dir)?;
        let text = extracted.text;
        let word_count = text.split_whitespace().count() as i32;
        state.with_notebook_db_write(notebook_id, |db| {
            db.update_source_content(source_id, &text, word_count)
        })?;
        if let Some(extraction_metadata) = extracted.metadata {
            let metadata = merge_source_metadata(
                source.metadata.as_deref(),
                "document_extraction",
                extraction_metadata,
            );
            state.with_notebook_db_write(notebook_id, |db| {
                db.update_source_metadata(source_id, Some(&metadata.to_string()))
            })?;
        }

        // Skip chunking/embedding for non-text content (images, videos)
        if matches!(source.source_type.as_str(), "image" | "video") {
            state.with_notebook_db_write(notebook_id, |db| {
                db.update_source_status(source_id, "ready", None)
            })?;
            return Ok(IngestionTerminalState::SkippedUnsupported);
        }

        // 2. Chunk (code-aware splitting for recognized extensions)
        if opts.emit_progress {
            emit_status(app_handle, notebook_id, source_id, "chunking", None);
        }
        let chunks = chunk_text_with_title(&text, source_id, &source.title, Some(target_tokens));
        tracing::debug!(source_id, chunks = chunks.len(), "Chunking complete");

        // 3. Insert chunks into DB
        let db_chunks = chunks
            .iter()
            .map(|chunk_data| Chunk {
                id: chunk_data.id.clone(),
                source_id: source_id.to_string(),
                chunk_index: chunk_data.chunk_index,
                content: chunk_data.content.clone(),
                token_count: chunk_data.token_count,
                start_offset: chunk_data.start_offset,
                end_offset: chunk_data.end_offset,
                metadata: chunk_data.metadata.clone(),
                embedding_id: None,
                embedding_model: None,
            })
            .collect::<Vec<_>>();
        state.with_notebook_db_write(notebook_id, |db| db.insert_chunks(&db_chunks))?;

        if opts.embed_chunks {
            let dense_result = (|| -> Result<(), GlossError> {
                // 4. Embed chunks + add to HNSW
                if opts.emit_progress {
                    emit_status(app_handle, notebook_id, source_id, "embedding", None);
                }
                let _inference = crate::ingestion::native_gates::acquire_blocking(
                    &state.gpu_gate,
                    &state.llm_gate,
                )?;
                state.ensure_embedder_guarded(Some(app_handle), &_inference)?;

                let chunk_texts: Vec<&str> = chunks.iter().map(|c| c.content.as_str()).collect();
                let (embeddings, metadata, embedding_config) = {
                    let embedder = {
                        let embedder = state
                            .embedder
                            .read()
                            .map_err(|e| GlossError::Other(e.to_string()))?;
                        let embedder = embedder.as_ref().ok_or_else(|| {
                            GlossError::Embedding("Embedder not initialized".into())
                        })?;
                        embedder.clone()
                    };
                    let metadata = crate::db::notebook_db::EmbeddingIndexMetadata::ready(
                        crate::db::notebook_db::NATIVE_HNSW_INDEX_ID,
                        embedder.provider_id(),
                        embedder.model_id(),
                        embedder.model_digest(),
                        embedder.dims(),
                    );
                    let config = embedder.configured_identity.clone().ok_or_else(|| {
                        GlossError::Embedding("Embedding configuration is missing".into())
                    })?;
                    (embedder.embed_batch(&chunk_texts)?, metadata, config)
                };

                // Inline and queued work share the same durable commit protocol.
                // Batch imports may not defer bytes past committed chunk mappings.
                let publication_pool = state.notebook_pools.get_or_create(notebook_id, || {
                    let app_db = state
                        .app_db
                        .lock()
                        .map_err(|e| GlossError::Other(e.to_string()))?;
                    let notebook = app_db.get_notebook(notebook_id)?;
                    Ok(PathBuf::from(notebook.directory).join("notebook.db"))
                })?;
                let db_path = publication_pool.db_path();
                let index_path = crate::ingestion::embed::native_dense_artifact_path(
                    db_path
                        .parent()
                        .ok_or_else(|| GlossError::Other("Notebook DB has no parent".into()))?,
                );
                let app_db = state
                    .app_db
                    .lock()
                    .map_err(|e| GlossError::Other(e.to_string()))?;
                if PathBuf::from(app_db.get_notebook(notebook_id)?.directory).join("notebook.db")
                    != db_path
                {
                    return Err(GlossError::Embedding(
                        "Notebook location changed during ingestion; retry required".into(),
                    ));
                }
                if crate::ingestion::embedding_contract::NativeEmbeddingConfig::read(&app_db)?
                    != embedding_config
                {
                    return Err(GlossError::Embedding(
                        "Embedding configuration changed during ingestion; retry required".into(),
                    ));
                }
                publication_pool.write(|db| {
                    crate::ingestion::embed::publish_dense_batch(
                        db,
                        &index_path,
                        &db_chunks,
                        &embeddings,
                        &metadata,
                    )
                    .map(|_| ())
                })?;
                Ok(())
            })();
            if let Err(error) = dense_result {
                state.with_notebook_db_write(notebook_id, |db| {
                    db.update_source_index_status(
                        source_id,
                        None,
                        Some("blocked"),
                        Some(&error.to_string()),
                    )
                })?;
                return Err(error);
            }
        } else if crate::state::NATIVE_SEMANTIC_INDEXING_ENABLED {
            // Deferred indexing is a real queue lane, not a dormant job enum:
            // callers that intentionally skip synchronous embeddings enqueue
            // the same canonical dense artifact work for later execution.
            let job = QueueJob::new(GlossJob::IndexChunks {
                epoch: queue_epoch_for_notebook(state, notebook_id),
                notebook_id: notebook_id.to_string(),
                source_id: source_id.to_string(),
                data_dir: state.data_dir.to_string_lossy().to_string(),
            })
            .with_priority(QueuePriority::Low);
            queue.add(job).map_err(|error| {
                GlossError::Other(format!("Failed to queue deferred chunk indexing: {error}"))
            })?;
        }

        // Mark ready
        state.with_notebook_db_write(notebook_id, |db| {
            db.update_source_status(source_id, "ready", None)
        })?;

        if let Err(error) =
            maybe_auto_project_semantic_memory(notebook_id, source_id, state, app_handle)
        {
            tracing::warn!(
                notebook_id,
                source_id,
                error = %error,
                "semantic-memory projection failed after source import"
            );
            let message = error.to_string();
            emit_status(
                app_handle,
                notebook_id,
                source_id,
                "semantic_memory_error",
                Some(&message),
            );
        }

        // Queue background summary job if a model is configured
        if opts.queue_summary {
            let source_title = source.title.clone();
            if let Err(error) =
                queue_summary_job(queue, state, notebook_id, source_id, &source_title)
            {
                tracing::warn!(source_id, error = %error, "Failed to schedule background summary job");
            }
        }

        tracing::info!(
            source_id,
            word_count,
            chunks = chunks.len(),
            "Ingestion complete"
        );
        Ok(IngestionTerminalState::Ready)
    })).unwrap_or_else(|_| Err(GlossError::Ingestion {
        source_id: source_id.to_string(),
        message: "ingestion_panicked: import was interrupted; retained source data can be retried".into(),
    }));

    if let Err(e) = &result {
        if is_deleted_source_error(e, source_id) {
            tracing::info!(
                notebook_id,
                source_id,
                "Source deleted during ingestion, stopping quietly"
            );
            return IngestionTerminalState::DeletedDuringIngestion;
        }
    }

    let (status, error_msg) = match &result {
        Ok(IngestionTerminalState::Ready) | Ok(IngestionTerminalState::SkippedUnsupported) => {
            ("ready", None)
        }
        Ok(IngestionTerminalState::DeletedDuringIngestion) => ("deleted_during_ingestion", None),
        Ok(IngestionTerminalState::Error) => ("error", None),
        Err(e) => ("error", Some(e.to_string())),
    };

    if let Some(ref msg) = error_msg {
        tracing::warn!(source_id, error = %msg, "Ingestion failed");
        let _ = state.with_notebook_db_write(notebook_id, |db| {
            db.update_source_status(source_id, "error", Some(msg))
        });
    }

    if opts.emit_final_status {
        emit_status(
            app_handle,
            notebook_id,
            source_id,
            status,
            error_msg.as_deref(),
        );
    }
    match result {
        Ok(terminal_state) => terminal_state,
        Err(_) => IngestionTerminalState::Error,
    }
}

#[cfg(feature = "semantic-memory-backend")]
pub(crate) fn semantic_memory_runtime_config_from_state(
    state: &AppState,
) -> Result<semantic_memory_adapter::SemanticMemoryRuntimeConfig, GlossError> {
    let app_db = state
        .app_db
        .lock()
        .map_err(|e| GlossError::Other(e.to_string()))?;
    features::require_semantic_memory_preview_enabled(&app_db)?;
    semantic_memory_runtime_config_from_app_db(&app_db)
}

#[cfg(feature = "semantic-memory-backend")]
fn semantic_memory_runtime_config_from_app_db(
    app_db: &crate::db::app_db::AppDb,
) -> Result<semantic_memory_adapter::SemanticMemoryRuntimeConfig, GlossError> {
    // Match native ingestion's single settings snapshot and strict parser.
    let settings = app_db.get_settings()?;
    let config = semantic_memory_adapter::runtime_config_from_settings(
        settings.get("semantic_memory_embedding_provider").cloned(),
        settings.get("semantic_memory_embedding_url").cloned(),
        settings.get("semantic_memory_embedding_model").cloned(),
        settings
            .get("semantic_memory_embedding_timeout_secs")
            .cloned(),
        settings
            .get("allow_lan_local_providers")
            .map(String::as_str)
            == Some("true"),
        settings
            .get(features::FASTEMBED_DOWNLOAD_CONSENT)
            .map(String::as_str)
            == Some("true"),
        features::turbo_quant_requested(app_db)?,
        crate::commands::chat::setting_is_enabled(
            settings
                .get(features::SEMANTIC_MEMORY_TURBO_QUANT_REQUIRE_FRESH_ARTIFACTS)
                .cloned(),
        ),
        crate::commands::chat::setting_is_enabled(
            settings
                .get(features::SEMANTIC_MEMORY_PROVEKV_POOL_CANDIDATES_ENABLED)
                .cloned(),
        ),
    )?;
    semantic_memory_adapter::validate_embedding_model_role(&config)?;
    Ok(config)
}

#[cfg(feature = "semantic-memory-backend")]
fn semantic_memory_projection_receipt_error(
    receipt: &crate::memory::IndexSourceReceipt,
) -> Option<String> {
    if receipt.error.is_none()
        && matches!(receipt.sync_status.as_str(), "synced" | "skipped_no_chunks")
    {
        None
    } else {
        Some(receipt.error.clone().unwrap_or_else(|| {
            format!(
                "Semantic-memory projection ended with status {} after indexing {} chunks",
                receipt.sync_status, receipt.indexed_chunks,
            )
        }))
    }
}

#[cfg(feature = "semantic-memory-backend")]
#[derive(Default)]
struct SemanticMemoryBackfillProgress {
    projected_sources: usize,
    skipped_no_chunks: usize,
    failed_sources: usize,
    projected_chunks: usize,
    errors: Vec<SemanticMemorySourceProjectionError>,
}

#[cfg(feature = "semantic-memory-backend")]
impl SemanticMemoryBackfillProgress {
    fn record_projection(&mut self, source: &Source, receipt: &crate::memory::IndexSourceReceipt) {
        // Partial projection still wrote these chunks. Count that work without
        // counting the source as fully projected.
        self.projected_chunks += receipt.indexed_chunks;
        if let Some(error) = semantic_memory_projection_receipt_error(receipt) {
            self.record_failure(source, error);
        } else if receipt.sync_status == "skipped_no_chunks" {
            self.skipped_no_chunks += 1;
        } else {
            self.projected_sources += 1;
        }
    }

    fn record_failure(&mut self, source: &Source, error: String) {
        self.failed_sources += 1;
        self.errors.push(SemanticMemorySourceProjectionError {
            source_id: source.id.clone(),
            title: source.title.clone(),
            error,
        });
    }
}

#[cfg(feature = "semantic-memory-backend")]
fn maybe_auto_project_semantic_memory(
    notebook_id: &str,
    source_id: &str,
    state: &AppState,
    app_handle: &tauri::AppHandle,
) -> Result<(), GlossError> {
    let read_runtime_config = || {
        let app_db = state
            .app_db
            .lock()
            .map_err(|e| GlossError::Other(e.to_string()))?;
        if !crate::commands::chat::setting_is_enabled(
            app_db.get_setting(features::SEMANTIC_MEMORY_AUTO_PROJECT)?,
        ) || !features::semantic_memory_preview_active(&app_db)?
        {
            return Ok::<_, GlossError>(None);
        }
        semantic_memory_runtime_config_from_app_db(&app_db).map(Some)
    };
    if read_runtime_config()?.is_none() {
        return Ok(());
    }

    let _inference =
        crate::ingestion::native_gates::acquire_blocking(&state.gpu_gate, &state.llm_gate)?;
    // Inference can wait behind chat; honor configuration and consent changes
    // made while waiting instead of sending source text to the old endpoint.
    let Some(runtime_config) = read_runtime_config()? else {
        return Ok(());
    };
    emit_status(
        app_handle,
        notebook_id,
        source_id,
        "semantic_memory_projecting",
        None,
    );
    let receipt_id = uuid::Uuid::new_v4().to_string();
    let db_path = state.notebook_db_path(notebook_id)?;
    let publication = state
        .semantic_memory_publication_fence(notebook_id, runtime_config.embedding_identity()?)?;
    // Bound the projection so a stuck embed/ingest (or a hung Ollama call)
    // cannot freeze the folder-import loop indefinitely. This ran unbounded
    // and was observed holding a source at "projecting" for minutes with 16
    // cores pegged before the process died.
    const SEMANTIC_MEMORY_PROJECTION_TIMEOUT_SECS: u64 = 120;
    match tauri::async_runtime::block_on(async {
        tokio::time::timeout(
            std::time::Duration::from_secs(SEMANTIC_MEMORY_PROJECTION_TIMEOUT_SECS),
            semantic_memory_adapter::reindex_source(
                &publication,
                &state.data_dir,
                notebook_id,
                &db_path,
                source_id,
                Some(receipt_id),
                Some(runtime_config),
            ),
        )
        .await
        .map_err(|_| {
            GlossError::Other(
                "semantic-memory projection timed out after 120s; source will be retried later"
                    .into(),
            )
        })?
    }) {
        Ok(receipt) => {
            let message = serde_json::to_string(&receipt).ok();
            let failure = semantic_memory_projection_receipt_error(&receipt);
            let event_status = if failure.is_some() {
                "semantic_memory_error"
            } else if receipt.sync_status == "skipped_no_chunks" {
                "semantic_memory_skipped_no_chunks"
            } else {
                "semantic_memory_synced"
            };
            emit_status(
                app_handle,
                notebook_id,
                source_id,
                event_status,
                message.as_deref(),
            );
            match failure {
                Some(error) => Err(GlossError::Search(error)),
                None => Ok(()),
            }
        }
        Err(error) => {
            let message = error.to_string();
            emit_status(
                app_handle,
                notebook_id,
                source_id,
                "semantic_memory_error",
                Some(&message),
            );
            Err(error)
        }
    }
}

#[cfg(not(feature = "semantic-memory-backend"))]
fn maybe_auto_project_semantic_memory(
    _notebook_id: &str,
    _source_id: &str,
    _state: &AppState,
    _app_handle: &tauri::AppHandle,
) -> Result<(), GlossError> {
    Ok(())
}

fn queue_epoch_for_notebook(state: &AppState, notebook_id: &str) -> u64 {
    if state.get_active_notebook_id().as_deref() == Some(notebook_id) {
        state.get_active_epoch()
    } else {
        0
    }
}

fn is_deleted_source_error(err: &GlossError, source_id: &str) -> bool {
    matches!(err, GlossError::NotFound(message) if message.contains(&format!("Source {source_id} not found")))
}

#[derive(Clone, Copy)]
enum BackgroundJobKind {
    Summary,
    Vision,
}

impl BackgroundJobKind {
    fn setting_key(self) -> &'static str {
        match self {
            BackgroundJobKind::Summary => "summary_model",
            BackgroundJobKind::Vision => "vision_model",
        }
    }

    fn label(self) -> &'static str {
        match self {
            BackgroundJobKind::Summary => "summary",
            BackgroundJobKind::Vision => "vision",
        }
    }
}

#[derive(Debug, Clone)]
struct BackgroundJobConfig {
    provider_id: String,
    base_url: String,
    model: String,
}

#[derive(Debug, Serialize)]
pub struct QueueSummariesResponse {
    pub queued: u32,
    pub diagnostics: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct FailedImportQuarantineReceipt {
    pub schema: &'static str,
    pub receipt_id: String,
    pub notebook_id: String,
    pub action: String,
    pub failed_sources_before: usize,
    pub affected_sources: usize,
    pub quarantined_sources: usize,
    pub deleted_sources: usize,
    pub cancelled_queue_jobs: u32,
    pub recorded_utc: String,
}

#[derive(Debug, Serialize)]
pub struct RetryFailedSourceError {
    pub source_id: String,
    pub error: String,
}

#[derive(Debug, Serialize)]
pub struct RetryFailedImportsReceipt {
    pub schema: &'static str,
    pub receipt_id: String,
    pub notebook_id: String,
    pub failed_sources_before: usize,
    pub recovered_by_dense_rebuild: usize,
    pub retried_sources: usize,
    pub already_running_sources: usize,
    pub queued_sources: usize,
    pub completed_sources: usize,
    pub failed_sources: usize,
    pub errors: Vec<RetryFailedSourceError>,
    pub recorded_utc: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RetrySourceDisposition {
    AlreadyRunning,
    Queued,
    Completed,
}

#[derive(Debug, PartialEq, Eq)]
enum RetrySourceClaim {
    AlreadyRunning,
    Completed,
    Claimed {
        source_type: String,
        old_embedding_ids: Vec<u64>,
    },
}

static RETRY_FAILED_IMPORTS_GATE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

fn claim_source_retry(
    state: &AppState,
    notebook_id: &str,
    source_id: &str,
) -> Result<RetrySourceClaim, GlossError> {
    state.with_notebook_db_write(notebook_id, |db| {
        let source = db.get_source(source_id)?;
        if source.status == "ready" {
            return Ok(RetrySourceClaim::Completed);
        }
        if source.status != "error" {
            return Ok(RetrySourceClaim::AlreadyRunning);
        }
        let old_embedding_ids = db.get_embedding_ids_for_source(source_id)?;
        let source_type = db.reset_source_for_reingestion(notebook_id, source_id)?;
        Ok(RetrySourceClaim::Claimed {
            source_type,
            old_embedding_ids,
        })
    })
}

fn retry_source_error(
    state: &AppState,
    app_handle: &tauri::AppHandle,
    notebook_id: &str,
    source_id: &str,
    message: String,
) -> GlossError {
    if let Err(status_error) = state.with_notebook_db_write(notebook_id, |db| {
        db.update_source_status(source_id, "error", Some(&message))
    }) {
        tracing::error!(
            notebook_id,
            source_id,
            error = %status_error,
            "Retry failed and its terminal source error could not be persisted"
        );
    }
    emit_status(app_handle, notebook_id, source_id, "error", Some(&message));
    GlossError::Ingestion {
        source_id: source_id.to_string(),
        message,
    }
}

#[derive(Debug, Serialize)]
pub struct BackgroundBackendStatus {
    pub ready: bool,
    pub provider_id: Option<String>,
    pub model: Option<String>,
    pub diagnostic: Option<String>,
}

fn normalize_setting(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

pub(crate) fn has_vision_capability(model: &ModelRecord) -> bool {
    crate::providers::model_has_vision_capability(model)
}

fn vector_artifact_receipt_fields(
    receipt: &serde_json::Value,
) -> (Option<String>, Option<String>, Option<String>) {
    let receipt_id = receipt
        .get("build_receipt_id")
        .or_else(|| receipt.get("receipt_id"))
        .and_then(|value| value.as_str())
        .map(str::to_string);
    let generation_id = receipt
        .get("generation_id")
        .and_then(|value| value.as_str())
        .map(str::to_string);
    let manifest_digest = receipt
        .get("artifact_manifest_digest")
        .or_else(|| receipt.get("vector_artifact_manifest_digest"))
        .and_then(|value| value.as_str())
        .map(str::to_string);
    (receipt_id, generation_id, manifest_digest)
}

#[cfg(feature = "semantic-memory-backend")]
fn record_vector_artifact_receipt(
    publication: &crate::settings_contract::EmbeddingPublicationFence<'_>,
    notebook_id: &str,
    receipt: &serde_json::Value,
) -> Result<(), GlossError> {
    let (receipt_id, generation_id, manifest_digest) = vector_artifact_receipt_fields(receipt);
    let receipt_id = receipt_id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let status = receipt
        .get("status")
        .and_then(|value| value.as_str())
        .unwrap_or("ok");
    let raw_receipt_json =
        serde_json::to_string(receipt).map_err(|error| GlossError::Other(error.to_string()))?;
    publication.with_transaction(|db| {
        db.conn().execute(
            "INSERT OR REPLACE INTO semantic_memory_vector_artifact_receipts
             (receipt_id, notebook_id, generation_id, artifact_manifest_digest, raw_receipt_json, status, recorded_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, datetime('now'))",
            rusqlite::params![
                receipt_id,
                notebook_id,
                generation_id.as_deref(),
                manifest_digest.as_deref(),
                raw_receipt_json,
                status
            ],
        )?;
        db.update_semantic_memory_projection_artifact(
            notebook_id,
            Some(&receipt_id),
            generation_id.as_deref(),
            manifest_digest.as_deref(),
            None,
        )
    })
}

fn query_digest(query: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(query.as_bytes());
    format!("sha256:{:x}", hasher.finalize())
}

fn receipt_usize(receipt: &serde_json::Value, key: &str) -> usize {
    receipt
        .get(key)
        .and_then(|value| value.as_u64())
        .unwrap_or(0) as usize
}

fn receipt_string(receipt: &serde_json::Value, key: &str) -> Option<String> {
    receipt
        .get(key)
        .and_then(|value| value.as_str())
        .map(str::to_string)
}

fn record_retrieval_probe_receipt(
    state: &AppState,
    receipt: &RetrievalProbeReceipt,
    raw_receipt: &serde_json::Value,
) -> Result<(), GlossError> {
    let degradation_markers = serde_json::to_string(&receipt.degradation_markers)
        .map_err(|error| GlossError::Other(error.to_string()))?;
    let raw_receipt_json =
        serde_json::to_string(raw_receipt).map_err(|error| GlossError::Other(error.to_string()))?;
    state.with_notebook_db_write(&receipt.notebook_id, |db| {
        db.conn().execute(
            "INSERT OR REPLACE INTO semantic_memory_retrieval_probe_receipts
             (receipt_id, notebook_id, query_digest, source_scope_kind, scoped_sources, scoped_chunks,
              backend_requested, backend_used, bm25_candidates, vector_candidates, tq_candidates,
              candidate_backend, artifact_generation_id, vector_artifact_manifest_digest,
              exact_rerank, exact_rerank_count, fallback_used, fallback_reason,
              degradation_markers, raw_receipt_json, recorded_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, datetime('now'))",
            rusqlite::params![
                receipt.receipt_id,
                receipt.notebook_id,
                receipt.query_digest,
                receipt.source_scope_kind,
                receipt.scoped_sources as i64,
                receipt.scoped_chunks as i64,
                receipt.backend_requested,
                receipt.backend_used,
                receipt.bm25_candidates as i64,
                receipt.vector_candidates as i64,
                receipt.tq_candidates as i64,
                receipt.candidate_backend.as_deref(),
                receipt.artifact_generation_id.as_deref(),
                receipt.vector_artifact_manifest_digest.as_deref(),
                if receipt.exact_rerank { 1_i64 } else { 0_i64 },
                receipt.exact_rerank_count as i64,
                if receipt.fallback_used { 1_i64 } else { 0_i64 },
                receipt.fallback_reason.as_deref(),
                degradation_markers,
                raw_receipt_json,
            ],
        )?;
        Ok(())
    })
}

fn latest_retrieval_probe_turbo_proof(
    connection: &rusqlite::Connection,
    notebook_id: &str,
) -> Result<Option<serde_json::Value>, GlossError> {
    let raw = connection
        .query_row(
            "SELECT raw_receipt_json FROM semantic_memory_retrieval_probe_receipts
             WHERE notebook_id = ?1 ORDER BY recorded_at DESC, rowid DESC LIMIT 1",
            [notebook_id],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    raw.map(|value| {
        serde_json::from_str(&value).map_err(|error| {
            GlossError::Other(format!("Invalid stored retrieval receipt: {error}"))
        })
    })
    .transpose()
}

fn resolve_background_job_config(
    state: &AppState,
    kind: BackgroundJobKind,
) -> Result<BackgroundJobConfig, String> {
    // Poison recovery: a one-off panic elsewhere must not brick every import.
    let app_db = state.app_db.lock().unwrap_or_else(|e| e.into_inner());
    resolve_background_job_config_from_db(&app_db, kind)
}

fn resolve_background_job_config_from_db(
    app_db: &crate::db::app_db::AppDb,
    kind: BackgroundJobKind,
) -> Result<BackgroundJobConfig, String> {
    let configured_model = normalize_setting(
        app_db
            .get_setting(kind.setting_key())
            .map_err(|e| e.to_string())?,
    );
    let default_model = normalize_setting(
        app_db
            .get_setting("default_model")
            .map_err(|e| e.to_string())?,
    );
    let selected_model = configured_model
        .clone()
        .or(default_model.clone())
        .ok_or_else(|| {
            format!(
                "No {} model is configured. Choose a compatible Ollama model in Settings.",
                kind.label()
            )
        })?;

    if configured_model.is_none()
        && app_db
            .get_setting("default_provider")
            .map_err(|e| e.to_string())?
            .as_deref()
            != Some("ollama")
    {
        return Err(format!("Background {} requires an Ollama model. Select an available Ollama model in Settings instead of using the chat model.", kind.label()));
    }

    let models = app_db.get_all_models().map_err(|e| e.to_string())?;
    let model_record = models
        .iter()
        .find(|model| model.id == selected_model && model.provider_id == "ollama" && model.available && !model.stale)
        .ok_or_else(|| {
            format!(
                "Background {} model '{}' is not available in the model registry. Refresh models or choose a compatible Ollama model.",
                kind.label(),
                selected_model
            )
        })?;
    let provider_id = model_record.provider_id.clone();

    if provider_id != "ollama" {
        return Err(format!(
            "Background {} requires an Ollama model, but '{}' uses provider '{}'.",
            kind.label(),
            selected_model,
            provider_id
        ));
    }

    if matches!(kind, BackgroundJobKind::Vision) && !has_vision_capability(model_record) {
        return Err(format!(
            "Background vision requires a vision-capable Ollama model, but '{}' is not marked as vision-capable.",
            selected_model
        ));
    }

    let base_url = app_db
        .get_provider_url("ollama")
        .map_err(|e| e.to_string())?
        .unwrap_or_else(|| "http://localhost:11434".to_string());
    crate::providers::validate_background_dispatch(
        app_db,
        kind.setting_key(),
        &base_url,
        &selected_model,
    )
    .map_err(|error| error.to_string())?;

    Ok(BackgroundJobConfig {
        provider_id,
        base_url,
        model: selected_model,
    })
}

fn background_backend_status(state: &AppState, kind: BackgroundJobKind) -> BackgroundBackendStatus {
    match resolve_background_job_config(state, kind) {
        Ok(config) => BackgroundBackendStatus {
            ready: true,
            provider_id: Some(config.provider_id),
            model: Some(config.model),
            diagnostic: None,
        },
        Err(diagnostic) => BackgroundBackendStatus {
            ready: false,
            provider_id: None,
            model: None,
            diagnostic: Some(diagnostic),
        },
    }
}

fn persist_summary_mode(state: &AppState, mode: &str) -> Result<(), GlossError> {
    let app_db = state
        .app_db
        .lock()
        .map_err(|e| GlossError::Other(e.to_string()))?;
    app_db.set_setting("summary_mode", mode)
}

fn push_diagnostic(diagnostics: &mut Vec<String>, diagnostic: String) {
    if diagnostics.iter().all(|existing| existing != &diagnostic) {
        diagnostics.push(diagnostic);
    }
}

/// Queue a low-priority summary job for a source. Errors are surfaced to the
/// caller so queue counts stay truthful.
pub(crate) fn queue_summary_job(
    queue: &Arc<QueueManager>,
    state: &AppState,
    notebook_id: &str,
    source_id: &str,
    source_title: &str,
) -> Result<bool, String> {
    queue_summary_job_with_intent(queue, state, notebook_id, source_id, source_title, false)
}

fn queue_summary_job_with_intent(
    queue: &Arc<QueueManager>,
    state: &AppState,
    notebook_id: &str,
    source_id: &str,
    source_title: &str,
    explicit_requested: bool,
) -> Result<bool, String> {
    // Keep mode admission and queue publication under the same application
    // configuration lock used by Pause, so an old auto job cannot slip in.
    let app_db = state.app_db.lock().map_err(|error| error.to_string())?;
    if !jobs::queue_policy::summary_allowed_by_mode(&app_db, explicit_requested)
        .map_err(|error| error.to_string())?
    {
        return Ok(false);
    }
    if jobs::queue_policy::has_summary_for_source(queue, notebook_id, source_id)
        .map_err(|error| error.to_string())?
    {
        return Ok(false);
    }
    let config = resolve_background_job_config_from_db(&app_db, BackgroundJobKind::Summary)?;

    let job = QueueJob::new(GlossJob::SummarizeSource {
        explicit_requested,
        epoch: queue_epoch_for_notebook(state, notebook_id),
        notebook_id: notebook_id.to_string(),
        source_id: source_id.to_string(),
        source_title: source_title.to_string(),
        data_dir: state.data_dir.to_string_lossy().to_string(),
        ollama_url: config.base_url,
        model: config.model,
    })
    .with_priority(QueuePriority::Low);

    match queue.add(job) {
        Ok(job_id) => {
            tracing::debug!(source_id, job_id, "Queued summary job");
            Ok(true)
        }
        Err(e) => Err(format!("Failed to queue summary job: {e}")),
    }
}

/// Queue a describe-image job for an image source. Looks up the vision model
/// from settings (falls back to default_model if unset).
fn queue_describe_image_job(
    queue: &Arc<QueueManager>,
    state: &AppState,
    notebook_id: &str,
    source_id: &str,
    _source_path: &Path,
) -> Result<(), String> {
    let config = match resolve_background_job_config(state, BackgroundJobKind::Vision) {
        Ok(config) => config,
        Err(msg) => {
            tracing::warn!(source_id, "{msg}");
            let _ = state.with_notebook_db_write(notebook_id, |db| {
                db.update_source_status(source_id, "error", Some(&msg))
            });
            return Err(msg);
        }
    };

    let source_title = state
        .with_notebook_db(notebook_id, |db| db.get_source(source_id).map(|s| s.title))
        .unwrap_or_else(|_| source_id.to_string());

    let job = QueueJob::new(GlossJob::DescribeImage {
        epoch: queue_epoch_for_notebook(state, notebook_id),
        notebook_id: notebook_id.to_string(),
        source_id: source_id.to_string(),
        source_title,
        data_dir: state.data_dir.to_string_lossy().to_string(),
        ollama_url: config.base_url,
        model: config.model,
        chunk_target_tokens: read_chunk_target_tokens(state),
    })
    .with_priority(QueuePriority::Low);

    match queue.add(job) {
        Ok(job_id) => {
            tracing::info!(source_id, job_id, "Queued describe-image job");
            Ok(())
        }
        Err(e) => {
            let msg = format!("Failed to queue image description job: {e}");
            tracing::warn!(source_id, error = %e, "Failed to queue describe-image job");
            let _ = state.with_notebook_db_write(notebook_id, |db| {
                db.update_source_status(source_id, "error", Some(&msg))
            });
            Err(msg)
        }
    }
}

/// Queue a describe-video job for a video source. Uses the vision model to
/// describe extracted frames. Requires ffmpeg to be installed.
fn queue_describe_video_job(
    queue: &Arc<QueueManager>,
    state: &AppState,
    notebook_id: &str,
    source_id: &str,
) -> Result<(), String> {
    let config = match resolve_background_job_config(state, BackgroundJobKind::Vision) {
        Ok(config) => config,
        Err(msg) => {
            tracing::warn!(source_id, "{msg}");
            let _ = state.with_notebook_db_write(notebook_id, |db| {
                db.update_source_status(source_id, "error", Some(&msg))
            });
            return Err(msg);
        }
    };

    let source_title = state
        .with_notebook_db(notebook_id, |db| db.get_source(source_id).map(|s| s.title))
        .unwrap_or_else(|_| source_id.to_string());

    let job = QueueJob::new(GlossJob::DescribeVideo {
        epoch: queue_epoch_for_notebook(state, notebook_id),
        notebook_id: notebook_id.to_string(),
        source_id: source_id.to_string(),
        source_title,
        data_dir: state.data_dir.to_string_lossy().to_string(),
        ollama_url: config.base_url,
        model: config.model,
        chunk_target_tokens: read_chunk_target_tokens(state),
    })
    .with_priority(QueuePriority::Low);

    match queue.add(job) {
        Ok(job_id) => {
            tracing::info!(source_id, job_id, "Queued describe-video job");
            Ok(())
        }
        Err(e) => {
            let msg = format!("Failed to queue video description job: {e}");
            tracing::warn!(source_id, error = %e, "Failed to queue describe-video job");
            let _ = state.with_notebook_db_write(notebook_id, |db| {
                db.update_source_status(source_id, "error", Some(&msg))
            });
            Err(msg)
        }
    }
}

/// Queue an audio metadata extraction job. This uses ffprobe only and does not
/// claim speech transcription.
fn queue_audio_metadata_job(
    queue: &Arc<QueueManager>,
    state: &AppState,
    notebook_id: &str,
    source_id: &str,
) -> Result<(), String> {
    let source_title = state
        .with_notebook_db(notebook_id, |db| db.get_source(source_id).map(|s| s.title))
        .unwrap_or_else(|_| source_id.to_string());

    let job = QueueJob::new(GlossJob::ExtractAudioMetadata {
        epoch: queue_epoch_for_notebook(state, notebook_id),
        notebook_id: notebook_id.to_string(),
        source_id: source_id.to_string(),
        source_title,
        data_dir: state.data_dir.to_string_lossy().to_string(),
        chunk_target_tokens: read_chunk_target_tokens(state),
    })
    .with_priority(QueuePriority::Low);

    match queue.add(job) {
        Ok(job_id) => {
            tracing::info!(source_id, job_id, "Queued audio metadata job");
            Ok(())
        }
        Err(e) => {
            let msg = format!("Failed to queue audio metadata job: {e}");
            tracing::warn!(source_id, error = %e, "Failed to queue audio metadata job");
            let _ = state.with_notebook_db_write(notebook_id, |db| {
                db.update_source_status(source_id, "error", Some(&msg))
            });
            Err(msg)
        }
    }
}

/// Finalize a described media source by marking it ready and queueing summary
/// generation. This does not create semantic embeddings.
pub(crate) fn finalize_described_source(
    state: &AppState,
    notebook_id: &str,
    source_id: &str,
    app_handle: &tauri::AppHandle,
    queue: &Arc<QueueManager>,
) {
    let result = (|| -> Result<(), GlossError> {
        let chunks: Vec<crate::db::notebook_db::Chunk> =
            state.with_notebook_db(notebook_id, |db| db.get_chunks_for_source(source_id))?;
        state.with_notebook_db_write(notebook_id, |db| {
            db.update_source_status(source_id, "ready", None)
        })?;

        // Queue summary job
        let source_title = state
            .with_notebook_db(notebook_id, |db| db.get_source(source_id).map(|s| s.title))
            .unwrap_or_else(|_| source_id.to_string());
        if let Err(error) = queue_summary_job(queue, state, notebook_id, source_id, &source_title) {
            tracing::warn!(source_id, error = %error, "Failed to schedule summary for described source");
        }

        tracing::info!(
            source_id,
            chunks = chunks.len(),
            "Marked described source ready without semantic embeddings"
        );
        Ok(())
    })();

    let finalize_error_msg = if let Err(ref e) = result {
        tracing::warn!(source_id, error = %e, "Finalization failed for described source");
        let msg = e.to_string();
        let _ = state.with_notebook_db_write(notebook_id, |db| {
            db.update_source_status(source_id, "error", Some(&msg))
        });
        Some(msg)
    } else {
        None
    };

    emit_status(
        app_handle,
        notebook_id,
        source_id,
        if result.is_ok() { "ready" } else { "error" },
        finalize_error_msg.as_deref(),
    );
}

/// Emit a source status event to the frontend.
fn emit_status(
    app_handle: &tauri::AppHandle,
    notebook_id: &str,
    source_id: &str,
    status: &str,
    error_message: Option<&str>,
) {
    // `source_processing_state` owns lifecycle/summary/FTS/dense/projection
    // truth; this legacy event remains a compact display/update hint.
    let mut payload = serde_json::json!({
        "notebook_id": notebook_id,
        "source_id": source_id,
        "status": status,
    });
    if let Some(msg) = error_message {
        payload["error_message"] = serde_json::json!(msg);
    }
    let _ = app_handle.emit("source:status", payload);
}

fn emit_folder_scan_event(
    app_handle: &tauri::AppHandle,
    notebook_id: &str,
    status: &str,
    path: &str,
    count: usize,
    message: Option<&str>,
) {
    let _ = app_handle.emit(
        "sources:folder_scan",
        serde_json::json!({
            "notebook_id": notebook_id,
            "status": status,
            "path": path,
            "count": count,
            "message": message,
        }),
    );
}

#[allow(clippy::too_many_arguments)]
fn emit_import_batch_receipt(
    app_handle: &tauri::AppHandle,
    notebook_id: &str,
    import_batch_id: &str,
    notebook_epoch: u64,
    status: &str,
    found: usize,
    created: usize,
    ingested_ready: usize,
    failed: usize,
    skipped_duplicate: usize,
    skipped_unsupported: usize,
    cancelled_superseded: usize,
    message: Option<&str>,
    performance: Option<ImportBatchPerformanceReceipt>,
) {
    let _ = app_handle.emit(
        "sources:batch_ingestion_complete",
        serde_json::json!({
            "schema": "ImportBatchReceiptV1",
            "notebook_id": notebook_id,
            "import_batch_id": import_batch_id,
            "notebook_epoch": notebook_epoch,
            "status": status,
            "found": found,
            "created": created,
            "ingested_ready": ingested_ready,
            "failed": failed,
            "skipped_duplicate": skipped_duplicate,
            "skipped_unsupported": skipped_unsupported,
            "cancelled_superseded": cancelled_superseded,
            "count": ingested_ready,
            "message": message,
            "performance": performance,
        }),
    );
}

fn validate_import_batch_notebook(
    app_handle: &tauri::AppHandle,
    notebook_id: &str,
    notebook_epoch: u64,
) -> Result<(), String> {
    let state = app_handle.state::<AppState>();
    {
        let app_db = state.app_db.lock().map_err(|e| e.to_string())?;
        app_db
            .get_notebook(notebook_id)
            .map_err(|e| e.to_string())?;
    }
    if !state.is_active_notebook_epoch(notebook_id, notebook_epoch) {
        return Err("cancelled_superseded".to_string());
    }
    Ok(())
}

fn invalidate_suggested_questions(state: &AppState, notebook_id: &str) {
    if let Err(e) =
        state.with_notebook_db_write(notebook_id, |db| db.set_config("suggested_questions", ""))
    {
        tracing::warn!(notebook_id, error = %e, "Failed to invalidate suggested questions cache");
    }
}

fn sync_notebook_source_count(state: &AppState, notebook_id: &str) -> Result<(), GlossError> {
    let count = state.with_notebook_db(notebook_id, |db| db.source_count())?;
    // Poison recovery: a one-off panic elsewhere must not brick every import.
    let app_db = state.app_db.lock().unwrap_or_else(|e| e.into_inner());
    app_db.update_source_count(notebook_id, count)?;
    Ok(())
}

fn validate_import_size(source_path: &Path) -> Result<(), GlossError> {
    let ext = source_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    let capability = classify_import_extension(&ext);
    if !capability.is_importable() {
        return Err(GlossError::Ingestion {
            source_id: String::new(),
            message: format!(
                "Unsupported import format '{}': {}",
                if ext.is_empty() { "(none)" } else { &ext },
                capability.reason
            ),
        });
    }
    if let Ok(meta) = source_path.metadata() {
        let limit = match capability.source_type {
            Some("image") => MAX_IMAGE_FILE_SIZE,
            Some("video") => MAX_VIDEO_FILE_SIZE,
            Some("audio") => MAX_AUDIO_FILE_SIZE,
            _ => MAX_IMPORT_FILE_SIZE,
        };
        if meta.len() > limit {
            return Err(GlossError::Ingestion {
                source_id: String::new(),
                message: format!(
                    "File too large ({:.1} MB, max {} MB)",
                    meta.len() as f64 / (1024.0 * 1024.0),
                    limit / (1024 * 1024)
                ),
            });
        }
    }
    Ok(())
}

#[tauri::command]
pub async fn get_import_capability_matrix() -> Result<Vec<ImportCapability>, GlossError> {
    Ok(import_capability_matrix())
}

#[derive(Default)]
struct FolderWalkReport {
    files: Vec<PathBuf>,
    skipped_unsupported: usize,
}

/// Maximum file size (10 MB) for folder imports. Files larger than this are
/// skipped to prevent OOM from reading/hashing/embedding huge files.
const MAX_IMPORT_FILE_SIZE: u64 = 10 * 1024 * 1024;

/// Maximum image file size (10 MB) for vision pipeline.
const MAX_IMAGE_FILE_SIZE: u64 = 10 * 1024 * 1024;

/// Maximum video file size (100 MB) for frame analysis pipeline.
const MAX_VIDEO_FILE_SIZE: u64 = 100 * 1024 * 1024;

/// Maximum audio file size (100 MB) for metadata extraction.
const MAX_AUDIO_FILE_SIZE: u64 = 100 * 1024 * 1024;
const MAX_URL_IMPORT_BYTES: usize = 2 * 1024 * 1024;
const MAX_URL_IMPORT_REDIRECTS: usize = 3;
const URL_IMPORT_TIMEOUT_SECS: u64 = 15;
const MAX_URL_TEXT_CHARS: usize = 1_000_000;
const MAX_YOUTUBE_WATCH_BYTES: usize = 2 * 1024 * 1024;
const MAX_YOUTUBE_TRANSCRIPT_BYTES: usize = 4 * 1024 * 1024;
const MAX_YOUTUBE_TRANSCRIPT_CHARS: usize = 1_000_000;
const MAX_YOUTUBE_TRANSCRIPT_SEGMENTS: usize = 20_000;

/// Directories to skip when walking folders.
const SKIP_DIRS: &[&str] = &[
    "node_modules",
    "target",
    "__pycache__",
    ".git",
    "dist",
    "build",
    "vendor",
    ".venv",
    "venv",
    ".next",
    ".nuxt",
    ".cache",
];

/// Maximum directory depth to traverse.
const MAX_WALK_DEPTH: usize = 20;
/// Maximum number of files to collect from a single folder import.
const MAX_WALK_FILES: usize = 5000;
/// Number of source records to create per batch before emitting a refresh
/// signal during long folder imports.
const SOURCE_CREATION_BATCH_SIZE: usize = 25;

#[derive(Debug, Clone, Serialize)]
struct UrlImportReceipt {
    schema: &'static str,
    receipt_id: String,
    original_url_digest: String,
    final_url_digest: String,
    final_url_host: String,
    status_code: u16,
    content_type: String,
    bytes_read: usize,
    redirects_followed: usize,
    elapsed_ms: u128,
    network_consent: bool,
    extraction_mode: &'static str,
    max_bytes: usize,
    max_redirects: usize,
}

struct UrlFetchResult {
    final_url: String,
    title: String,
    text: String,
    body_sha256: String,
    receipt: UrlImportReceipt,
}

#[derive(Debug, Clone, Serialize)]
struct YouTubeTranscriptSpan {
    start_ms: u64,
    end_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
struct YouTubeTranscriptReceipt {
    schema: &'static str,
    receipt_id: String,
    original_url_digest: String,
    watch_url_digest: String,
    video_id_digest: String,
    language: String,
    transcript_source: &'static str,
    transcript_url_host: String,
    segment_count: usize,
    timestamp_spans: Vec<YouTubeTranscriptSpan>,
    bytes_read: usize,
    elapsed_ms: u128,
    network_consent: bool,
    max_bytes: usize,
    max_segments: usize,
}

struct YouTubeTranscriptResult {
    watch_url: String,
    title: String,
    text: String,
    transcript_sha256: String,
    receipt: YouTubeTranscriptReceipt,
}

#[derive(Debug, Clone)]
struct TranscriptSegment {
    start_ms: u64,
    duration_ms: u64,
    text: String,
}

fn sha256_string(value: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(value.as_bytes());
    format!("sha256:{:x}", hasher.finalize())
}

fn url_import_error(message: impl Into<String>) -> GlossError {
    GlossError::Ingestion {
        source_id: String::new(),
        message: message.into(),
    }
}

fn youtube_import_error(message: impl Into<String>) -> GlossError {
    GlossError::Ingestion {
        source_id: String::new(),
        message: message.into(),
    }
}

fn url_host_for_receipt(url: &Url) -> String {
    url.host_str()
        .unwrap_or("unknown")
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

fn content_type_is_textual(content_type: &str) -> bool {
    let lowered = content_type.to_ascii_lowercase();
    lowered.starts_with("text/")
        || lowered.contains("application/xhtml+xml")
        || lowered.contains("application/xml")
        || lowered.contains("application/json")
        || lowered.contains("application/rss+xml")
        || lowered.contains("application/atom+xml")
}

static HTML_TITLE_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();

fn html_title(raw: &str) -> Option<String> {
    let re = HTML_TITLE_RE
        .get_or_init(|| regex::Regex::new("(?is)<title[^>]*>(.*?)</title>").expect("static regex"));
    let title = re
        .captures(raw)
        .and_then(|captures| captures.get(1))
        .map(|m| html_entity_decode(m.as_str()).trim().to_string())
        .filter(|title| !title.is_empty())?;
    Some(title.chars().take(160).collect())
}

static SCRIPT_STYLE_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
static TAGS_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
static WHITESPACE_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();

fn html_to_readable_text(raw: &str) -> String {
    let script_style = SCRIPT_STYLE_RE.get_or_init(|| {
        regex::Regex::new(
            "(?is)<script[^>]*>.*?</script>|<style[^>]*>.*?</style>|<noscript[^>]*>.*?</noscript>",
        )
        .expect("static regex")
    });
    let tags = TAGS_RE.get_or_init(|| regex::Regex::new("(?is)<[^>]+>").expect("static regex"));
    let whitespace = WHITESPACE_RE.get_or_init(|| regex::Regex::new(r"\s+").expect("static regex"));
    let without_hidden = script_style.replace_all(raw, " ");
    let without_tags = tags.replace_all(&without_hidden, " ");
    whitespace
        .replace_all(&html_entity_decode(&without_tags), " ")
        .trim()
        .chars()
        .take(MAX_URL_TEXT_CHARS)
        .collect()
}

fn html_entity_decode(value: &str) -> String {
    value
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
}

fn canonical_youtube_watch_url(
    raw_url: &str,
    network_consent: bool,
) -> Result<(Url, String), GlossError> {
    let parsed = canonical_url_for_fetch(raw_url, network_consent)?;
    let host = parsed
        .host_str()
        .ok_or_else(|| youtube_import_error("YouTube transcript import requires a host."))?
        .trim_end_matches('.')
        .to_ascii_lowercase();
    let video_id = youtube_video_id(&parsed, &host)?;
    let watch_url = Url::parse(&format!("https://www.youtube.com/watch?v={video_id}"))
        .map_err(|e| youtube_import_error(format!("failed to build YouTube watch URL: {e}")))?;
    Ok((watch_url, video_id))
}

fn youtube_video_id(url: &Url, host: &str) -> Result<String, GlossError> {
    let candidate = if host == "youtu.be" || host.ends_with(".youtu.be") {
        url.path_segments()
            .and_then(|mut segments| segments.next())
            .map(str::to_string)
    } else if matches!(
        host,
        "youtube.com" | "www.youtube.com" | "m.youtube.com" | "music.youtube.com"
    ) || host.ends_with(".youtube-nocookie.com")
    {
        if url.path() == "/watch" {
            url.query_pairs()
                .find(|(key, _)| key == "v")
                .map(|(_, value)| value.into_owned())
        } else {
            let mut segments = url.path_segments().into_iter().flatten();
            match segments.next() {
                Some("shorts" | "embed" | "live") => segments.next().map(str::to_string),
                _ => None,
            }
        }
    } else {
        return Err(youtube_import_error(
            "YouTube transcript import only accepts youtube.com, youtube-nocookie.com, or youtu.be URLs.",
        ));
    };
    let video_id = candidate.ok_or_else(|| {
        youtube_import_error("YouTube transcript import could not find a video id in the URL.")
    })?;
    if video_id.len() != 11
        || !video_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(youtube_import_error(
            "YouTube transcript import rejected an invalid video id.",
        ));
    }
    Ok(video_id)
}

async fn fetch_bounded_textual_url(
    url: Url,
    max_bytes: usize,
    user_agent: &'static str,
) -> Result<(Url, String, String, u16, usize, usize, u128), GlossError> {
    let started = Instant::now();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(URL_IMPORT_TIMEOUT_SECS);
    let mut current = url;
    let mut redirects_followed = 0usize;

    loop {
        // Resolve, validate and pin again for every redirect, under one import deadline.
        let client = pinned_url_client(&current, deadline, user_agent).await?;
        let response = client
            .get(current.clone())
            .send()
            .await
            .map_err(|e| url_import_error(format!("Bounded text fetch failed: {e}")))?;
        let status = response.status();
        if status.is_redirection() {
            if redirects_followed >= MAX_URL_IMPORT_REDIRECTS {
                return Err(url_import_error(
                    "Bounded text fetch exceeded redirect limit.",
                ));
            }
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .ok_or_else(|| {
                    url_import_error("Bounded text fetch redirect did not include Location.")
                })?;
            current = current.join(location).map_err(|e| {
                url_import_error(format!("Bounded text fetch redirect was invalid: {e}"))
            })?;
            current = canonical_url_for_fetch(current.as_str(), true)?;
            redirects_followed += 1;
            continue;
        }
        if !status.is_success() {
            return Err(url_import_error(format!(
                "Bounded text fetch failed with HTTP status {}.",
                status.as_u16()
            )));
        }
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("application/octet-stream")
            .to_string();
        if !content_type_is_textual(&content_type) {
            return Err(url_import_error(format!(
                "Bounded text fetch rejected non-text content type '{content_type}'."
            )));
        }
        if response
            .content_length()
            .is_some_and(|len| len as usize > max_bytes)
        {
            return Err(url_import_error(
                "Bounded text fetch content-length exceeds byte limit.",
            ));
        }
        let mut body = Vec::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk
                .map_err(|e| url_import_error(format!("Bounded text body read failed: {e}")))?;
            if body.len() + chunk.len() > max_bytes {
                return Err(url_import_error("Bounded text body exceeded byte limit."));
            }
            body.extend_from_slice(&chunk);
        }
        let bytes_read = body.len();
        let raw = String::from_utf8_lossy(&body).to_string();
        return Ok((
            current,
            raw,
            content_type,
            status.as_u16(),
            bytes_read,
            redirects_followed,
            started.elapsed().as_millis(),
        ));
    }
}

fn extract_json_array_after_key(raw: &str, key: &str) -> Option<String> {
    let key_index = raw.find(key)?;
    let after_key = &raw[key_index + key.len()..];
    let start_rel = after_key.find('[')?;
    let start = key_index + key.len() + start_rel;
    let bytes = raw.as_bytes();
    let mut depth = 0i32;
    let mut in_string = false;
    let mut escaped = false;
    for index in start..bytes.len() {
        let byte = bytes[index];
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
            continue;
        }
        match byte {
            b'"' => in_string = true,
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(raw[start..=index].to_string());
                }
            }
            _ => {}
        }
    }
    None
}

fn youtube_caption_base_url(
    watch_html: &str,
    preferred_language: &str,
) -> Result<(String, String), GlossError> {
    let array = extract_json_array_after_key(watch_html, "\"captionTracks\"")
        .ok_or_else(|| youtube_import_error("YouTube watch page did not expose caption tracks."))?;
    let tracks: serde_json::Value = serde_json::from_str(&array).map_err(|e| {
        youtube_import_error(format!("failed to parse YouTube caption tracks: {e}"))
    })?;
    let tracks = tracks
        .as_array()
        .ok_or_else(|| youtube_import_error("YouTube captionTracks payload was not an array."))?;
    if tracks.is_empty() {
        return Err(youtube_import_error(
            "YouTube video has no public transcript tracks.",
        ));
    }
    let preferred = preferred_language.trim().to_ascii_lowercase();
    let selected = tracks
        .iter()
        .find(|track| {
            track
                .get("languageCode")
                .and_then(|value| value.as_str())
                .is_some_and(|lang| lang.eq_ignore_ascii_case(&preferred))
        })
        .or_else(|| tracks.iter().find(|track| track.get("baseUrl").is_some()))
        .ok_or_else(|| youtube_import_error("No usable YouTube transcript track was found."))?;
    let base_url = selected
        .get("baseUrl")
        .and_then(|value| value.as_str())
        .ok_or_else(|| youtube_import_error("Selected YouTube transcript track has no baseUrl."))?;
    let language = selected
        .get("languageCode")
        .and_then(|value| value.as_str())
        .unwrap_or(preferred_language)
        .to_string();
    Ok((base_url.to_string(), language))
}

fn json3_transcript_segments(raw: &str) -> Result<Vec<TranscriptSegment>, GlossError> {
    let value: serde_json::Value = serde_json::from_str(raw).map_err(|e| {
        youtube_import_error(format!("failed to parse YouTube transcript JSON: {e}"))
    })?;
    let events = value
        .get("events")
        .and_then(|value| value.as_array())
        .ok_or_else(|| youtube_import_error("YouTube transcript JSON has no events array."))?;
    let mut segments = Vec::new();
    for event in events {
        if segments.len() >= MAX_YOUTUBE_TRANSCRIPT_SEGMENTS {
            return Err(youtube_import_error(
                "YouTube transcript exceeded segment limit.",
            ));
        }
        let start_ms = event
            .get("tStartMs")
            .and_then(|value| value.as_u64())
            .unwrap_or(0);
        let duration_ms = event
            .get("dDurationMs")
            .and_then(|value| value.as_u64())
            .unwrap_or(0);
        let text = event
            .get("segs")
            .and_then(|value| value.as_array())
            .map(|segs| {
                segs.iter()
                    .filter_map(|seg| seg.get("utf8").and_then(|value| value.as_str()))
                    .collect::<String>()
            })
            .unwrap_or_default();
        let text = html_entity_decode(&text).trim().to_string();
        if !text.is_empty() {
            segments.push(TranscriptSegment {
                start_ms,
                duration_ms,
                text,
            });
        }
    }
    if segments.is_empty() {
        return Err(youtube_import_error(
            "YouTube transcript contained no readable text segments.",
        ));
    }
    Ok(segments)
}

fn format_timestamp_ms(ms: u64) -> String {
    let total_seconds = ms / 1000;
    let hours = total_seconds / 3600;
    let minutes = (total_seconds % 3600) / 60;
    let seconds = total_seconds % 60;
    if hours > 0 {
        format!("{hours:02}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes:02}:{seconds:02}")
    }
}

fn transcript_text_and_spans(
    title: &str,
    language: &str,
    segments: &[TranscriptSegment],
) -> Result<(String, Vec<YouTubeTranscriptSpan>), GlossError> {
    let mut out = format!("YouTube transcript: {title}\nLanguage: {language}\n\n");
    let mut spans = Vec::with_capacity(segments.len());
    for segment in segments {
        if out.len() > MAX_YOUTUBE_TRANSCRIPT_CHARS {
            return Err(youtube_import_error(
                "YouTube transcript exceeded text output limit.",
            ));
        }
        let end_ms = segment.start_ms.saturating_add(segment.duration_ms);
        spans.push(YouTubeTranscriptSpan {
            start_ms: segment.start_ms,
            end_ms,
        });
        out.push_str(&format!(
            "[{}] {}\n",
            format_timestamp_ms(segment.start_ms),
            segment.text
        ));
    }
    Ok((out, spans))
}

async fn fetch_youtube_transcript_source(
    raw_url: &str,
    language: Option<&str>,
    network_consent: bool,
) -> Result<YouTubeTranscriptResult, GlossError> {
    let preferred_language = language
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("en");
    let (watch_url, video_id) = canonical_youtube_watch_url(raw_url, network_consent)?;
    let started = Instant::now();
    let (final_watch_url, watch_html, _, _, _, _, _) = fetch_bounded_textual_url(
        watch_url.clone(),
        MAX_YOUTUBE_WATCH_BYTES,
        "GlossYouTubeTranscriptImport/1.0",
    )
    .await?;
    let title = html_title(&watch_html).unwrap_or_else(|| "YouTube transcript".to_string());
    let (caption_base_url, resolved_language) =
        youtube_caption_base_url(&watch_html, preferred_language)?;
    let mut transcript_url = Url::parse(&caption_base_url)
        .map_err(|e| youtube_import_error(format!("invalid YouTube transcript URL: {e}")))?;
    if transcript_url
        .query_pairs()
        .all(|(key, _)| key.as_ref() != "fmt")
    {
        transcript_url.query_pairs_mut().append_pair("fmt", "json3");
    }
    let (final_transcript_url, transcript_raw, _, _, bytes_read, _, _) = fetch_bounded_textual_url(
        transcript_url,
        MAX_YOUTUBE_TRANSCRIPT_BYTES,
        "GlossYouTubeTranscriptImport/1.0",
    )
    .await?;
    let segments = json3_transcript_segments(&transcript_raw)?;
    let (text, spans) = transcript_text_and_spans(&title, &resolved_language, &segments)?;
    let transcript_sha256 = sha256_string(&text);
    let receipt = YouTubeTranscriptReceipt {
        schema: "YouTubeTranscriptReceiptV1",
        receipt_id: uuid::Uuid::new_v4().to_string(),
        original_url_digest: sha256_string(raw_url.trim()),
        watch_url_digest: sha256_string(final_watch_url.as_str()),
        video_id_digest: sha256_string(&video_id),
        language: resolved_language,
        transcript_source: "youtube_caption_track_json3",
        transcript_url_host: url_host_for_receipt(&final_transcript_url),
        segment_count: spans.len(),
        timestamp_spans: spans,
        bytes_read,
        elapsed_ms: started.elapsed().as_millis(),
        network_consent,
        max_bytes: MAX_YOUTUBE_TRANSCRIPT_BYTES,
        max_segments: MAX_YOUTUBE_TRANSCRIPT_SEGMENTS,
    };
    Ok(YouTubeTranscriptResult {
        watch_url: final_watch_url.to_string(),
        title,
        text,
        transcript_sha256,
        receipt,
    })
}

async fn fetch_url_source(
    raw_url: &str,
    network_consent: bool,
) -> Result<UrlFetchResult, GlossError> {
    let original_url = canonical_url_for_fetch(raw_url, network_consent)?;
    let started = Instant::now();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(URL_IMPORT_TIMEOUT_SECS);
    let mut current = original_url.clone();
    let mut redirects_followed = 0usize;

    loop {
        // Resolve, validate and pin again for every redirect, under one import deadline.
        let client = pinned_url_client(&current, deadline, "GlossUrlImport/1.0").await?;
        let response = client
            .get(current.clone())
            .send()
            .await
            .map_err(|e| url_import_error(format!("URL import fetch failed: {e}")))?;
        let status = response.status();
        if status.is_redirection() {
            if redirects_followed >= MAX_URL_IMPORT_REDIRECTS {
                return Err(url_import_error("URL import exceeded redirect limit."));
            }
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .ok_or_else(|| {
                    url_import_error("URL import redirect response did not include Location.")
                })?;
            current = current
                .join(location)
                .map_err(|e| url_import_error(format!("URL import redirect was invalid: {e}")))?;
            current = canonical_url_for_fetch(current.as_str(), true)?;
            redirects_followed += 1;
            continue;
        }
        if !status.is_success() {
            return Err(url_import_error(format!(
                "URL import failed with HTTP status {}.",
                status.as_u16()
            )));
        }

        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("application/octet-stream")
            .to_string();
        if !content_type_is_textual(&content_type) {
            return Err(url_import_error(format!(
                "URL import rejected non-text content type '{content_type}'."
            )));
        }
        if response
            .content_length()
            .is_some_and(|len| len as usize > MAX_URL_IMPORT_BYTES)
        {
            return Err(url_import_error(
                "URL import content-length exceeds byte limit.",
            ));
        }

        let mut body = Vec::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk =
                chunk.map_err(|e| url_import_error(format!("URL import body read failed: {e}")))?;
            if body.len() + chunk.len() > MAX_URL_IMPORT_BYTES {
                return Err(url_import_error("URL import body exceeded byte limit."));
            }
            body.extend_from_slice(&chunk);
        }
        let body_sha256 = format!("sha256:{:x}", Sha256::digest(&body));
        let raw = String::from_utf8_lossy(&body).to_string();
        let extraction_mode = if content_type.to_ascii_lowercase().contains("html")
            || raw.trim_start().starts_with("<!DOCTYPE")
            || raw.trim_start().starts_with("<html")
        {
            "bounded_html_text"
        } else {
            "bounded_plain_text"
        };
        let text = if extraction_mode == "bounded_html_text" {
            html_to_readable_text(&raw)
        } else {
            raw.chars().take(MAX_URL_TEXT_CHARS).collect::<String>()
        };
        if text.split_whitespace().next().is_none() {
            return Err(url_import_error("URL import produced no readable text."));
        }
        let title = html_title(&raw).unwrap_or_else(|| url_host_for_receipt(&current));
        let receipt = UrlImportReceipt {
            schema: "UrlImportReceiptV1",
            receipt_id: uuid::Uuid::new_v4().to_string(),
            original_url_digest: sha256_string(original_url.as_str()),
            final_url_digest: sha256_string(current.as_str()),
            final_url_host: url_host_for_receipt(&current),
            status_code: status.as_u16(),
            content_type,
            bytes_read: body.len(),
            redirects_followed,
            elapsed_ms: started.elapsed().as_millis(),
            network_consent,
            extraction_mode,
            max_bytes: MAX_URL_IMPORT_BYTES,
            max_redirects: MAX_URL_IMPORT_REDIRECTS,
        };
        return Ok(UrlFetchResult {
            final_url: current.to_string(),
            title,
            text,
            body_sha256,
            receipt,
        });
    }
}

/// Recursively walk a directory and collect importable file paths.
/// Skips symlinks, hidden files, and known junk directories.
/// Stops early if depth or file count limits are reached.
fn walk_directory(dir: &Path) -> FolderWalkReport {
    let mut report = FolderWalkReport::default();
    walk_directory_inner(dir, &mut report, 0);
    report
}

fn walk_directory_inner(dir: &Path, report: &mut FolderWalkReport, depth: usize) {
    if depth > MAX_WALK_DEPTH || report.files.len() >= MAX_WALK_FILES {
        return;
    }

    let mut entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries.filter_map(Result::ok).collect::<Vec<_>>(),
        Err(e) => {
            tracing::warn!(dir = %redact_path(dir), error = %e, "Cannot read directory, skipping");
            return;
        }
    };
    entries.sort_by_key(|a| a.path());

    for entry in entries {
        if report.files.len() >= MAX_WALK_FILES {
            tracing::warn!("File limit ({}) reached during folder walk", MAX_WALK_FILES);
            return;
        }

        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();

        // Skip hidden files/dirs
        if name_str.starts_with('.') {
            continue;
        }

        // Use symlink_metadata to detect symlinks without following them
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(_) => continue,
        };

        // Skip symlinks entirely to avoid loops
        if meta.file_type().is_symlink() {
            tracing::debug!(path = %redact_path(&path), "Skipping symlink");
            continue;
        }

        if meta.is_dir() {
            if SKIP_DIRS.contains(&name_str.as_ref()) {
                tracing::debug!(dir = %name_str, "Skipping excluded directory");
                continue;
            }
            walk_directory_inner(&path, report, depth + 1);
        } else if meta.is_file() {
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_lowercase();
            let capability = classify_import_extension(&ext);
            if capability.is_importable() {
                report.files.push(path);
            } else {
                report.skipped_unsupported += 1;
                tracing::debug!(
                    file = %redact_path(&path),
                    ext = %ext,
                    support = ?capability.support,
                    reason = %capability.reason,
                    "Skipping unsupported/deferred import format"
                );
            }
        }
    }
}

fn import_size_limit_for_source_type(source_type: Option<&str>) -> u64 {
    match source_type {
        Some("image") => MAX_IMAGE_FILE_SIZE,
        Some("video") => MAX_VIDEO_FILE_SIZE,
        Some("audio") => MAX_AUDIO_FILE_SIZE,
        _ => MAX_IMPORT_FILE_SIZE,
    }
}

#[tauri::command]
pub async fn add_source_file(
    notebook_id: String,
    path: String,
    state: State<'_, AppState>,
    queue: State<'_, Arc<QueueManager>>,
    app_handle: tauri::AppHandle,
) -> Result<String, GlossError> {
    let source_path = PathBuf::from(&path);

    validate_import_size(&source_path)?;

    let (source_id, source_type) = create_file_source(&notebook_id, &source_path, None, &state)?;
    invalidate_suggested_questions(&state, &notebook_id);

    match source_type.as_str() {
        "image" => {
            match queue_describe_image_job(&queue, &state, &notebook_id, &source_id, &source_path) {
                Ok(()) => emit_status(&app_handle, &notebook_id, &source_id, "pending", None),
                Err(msg) => emit_status(&app_handle, &notebook_id, &source_id, "error", Some(&msg)),
            }
        }
        "video" => match queue_describe_video_job(&queue, &state, &notebook_id, &source_id) {
            Ok(()) => emit_status(&app_handle, &notebook_id, &source_id, "pending", None),
            Err(msg) => emit_status(&app_handle, &notebook_id, &source_id, "error", Some(&msg)),
        },
        "audio" => match queue_audio_metadata_job(&queue, &state, &notebook_id, &source_id) {
            Ok(()) => emit_status(&app_handle, &notebook_id, &source_id, "pending", None),
            Err(msg) => emit_status(&app_handle, &notebook_id, &source_id, "error", Some(&msg)),
        },
        _ => {
            // Spawn ingestion in background so the IPC thread isn't blocked
            let nb = notebook_id.clone();
            let src = source_id.clone();
            let q = Arc::clone(&queue);
            let handle = app_handle.clone();
            tauri::async_runtime::spawn(async move {
                let _ = tokio::task::spawn_blocking(move || {
                    let state = handle.state::<AppState>();
                    run_ingestion(&nb, &src, &state, &handle, &q);
                })
                .await;
            });
        }
    }

    Ok(source_id)
}

#[tauri::command]
pub async fn add_source_files(
    notebook_id: String,
    paths: Vec<String>,
    state: State<'_, AppState>,
    queue: State<'_, Arc<QueueManager>>,
    app_handle: tauri::AppHandle,
) -> Result<Vec<String>, GlossError> {
    let mut created = Vec::new();
    let mut ingestion_sources = Vec::new();
    for path in paths {
        let source_path = PathBuf::from(&path);
        validate_import_size(&source_path)?;
        let (source_id, source_type) =
            create_file_source(&notebook_id, &source_path, None, &state)?;

        match source_type.as_str() {
            "image" => {
                match queue_describe_image_job(
                    &queue,
                    &state,
                    &notebook_id,
                    &source_id,
                    &source_path,
                ) {
                    Ok(()) => emit_status(&app_handle, &notebook_id, &source_id, "pending", None),
                    Err(msg) => {
                        emit_status(&app_handle, &notebook_id, &source_id, "error", Some(&msg))
                    }
                }
            }
            "video" => match queue_describe_video_job(&queue, &state, &notebook_id, &source_id) {
                Ok(()) => emit_status(&app_handle, &notebook_id, &source_id, "pending", None),
                Err(msg) => emit_status(&app_handle, &notebook_id, &source_id, "error", Some(&msg)),
            },
            "audio" => match queue_audio_metadata_job(&queue, &state, &notebook_id, &source_id) {
                Ok(()) => emit_status(&app_handle, &notebook_id, &source_id, "pending", None),
                Err(msg) => emit_status(&app_handle, &notebook_id, &source_id, "error", Some(&msg)),
            },
            _ => {
                ingestion_sources.push(source_id.clone());
            }
        }
        created.push(source_id);
    }

    if !ingestion_sources.is_empty() {
        let nb = notebook_id.clone();
        let q = Arc::clone(&queue);
        let handle = app_handle.clone();
        tauri::async_runtime::spawn(async move {
            for src in ingestion_sources {
                let nb = nb.clone();
                let q = Arc::clone(&q);
                let handle = handle.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    let state = handle.state::<AppState>();
                    run_ingestion(&nb, &src, &state, &handle, &q);
                })
                .await;
            }
        });
    }

    if !created.is_empty() {
        sync_notebook_source_count(&state, &notebook_id)?;
        invalidate_suggested_questions(&state, &notebook_id);
        let _ = app_handle.emit(
            "sources:batch_created",
            serde_json::json!({
                "notebook_id": &notebook_id,
                "count": created.len(),
            }),
        );
    }

    Ok(created)
}

#[tauri::command]
pub async fn add_source_folder(
    notebook_id: String,
    path: String,
    state: State<'_, AppState>,
    queue: State<'_, Arc<QueueManager>>,
    app_handle: tauri::AppHandle,
) -> Result<(), GlossError> {
    {
        let app_db = state
            .app_db
            .lock()
            .map_err(|e| GlossError::Other(e.to_string()))?;
        let _notebook = app_db.get_notebook(&notebook_id)?;
    }
    let notebook_epoch = state.get_active_epoch();
    if !state.is_active_notebook_epoch(&notebook_id, notebook_epoch) {
        return Err(GlossError::Ingestion {
            source_id: String::new(),
            message: "cancelled_superseded".to_string(),
        });
    }
    invalidate_suggested_questions(&state, &notebook_id);
    let folder = PathBuf::from(&path);
    if !folder.is_dir() {
        emit_folder_scan_event(
            &app_handle,
            &notebook_id,
            "scan_failed",
            &path,
            0,
            Some("Not a directory"),
        );
        return Err(GlossError::Ingestion {
            source_id: String::new(),
            message: format!("Not a directory: {}", path),
        });
    }

    let nb_id = notebook_id.clone();
    let q = Arc::clone(&queue);
    let handle = app_handle.clone();
    let folder_walk = folder.clone();
    let folder_create = folder.clone();
    let import_path = path.clone();
    let import_batch_id = uuid::Uuid::new_v4().to_string();
    tauri::async_runtime::spawn(async move {
        let import_started = Instant::now();
        emit_folder_scan_event(&handle, &nb_id, "scan_started", &import_path, 0, None);
        let batch_ingestion_guard = {
            let state = handle.state::<AppState>();
            ActiveCounterGuard::new(&state.ingestion_active, "batch_ingestion_active")
        };
        if let Err(reason) = validate_import_batch_notebook(&handle, &nb_id, notebook_epoch) {
            emit_import_batch_receipt(
                &handle,
                &nb_id,
                &import_batch_id,
                notebook_epoch,
                "cancelled_superseded",
                0,
                0,
                0,
                0,
                0,
                0,
                1,
                Some(&reason),
                None,
            );
            emit_folder_scan_event(
                &handle,
                &nb_id,
                "cancelled_superseded",
                &import_path,
                0,
                Some(&reason),
            );
            return;
        }

        // Keep the IPC command fast: scan the folder entirely in the background.
        let scan_started = Instant::now();
        let walk_report =
            match tokio::task::spawn_blocking(move || walk_directory(&folder_walk)).await {
                Ok(report) => report,
                Err(e) => {
                    tracing::error!(
                        folder = %import_path,
                        error = %e,
                        "Directory walk failed during background folder import"
                    );
                    emit_folder_scan_event(
                        &handle,
                        &nb_id,
                        "scan_failed",
                        &import_path,
                        0,
                        Some(&e.to_string()),
                    );
                    emit_import_batch_receipt(
                        &handle,
                        &nb_id,
                        &import_batch_id,
                        notebook_epoch,
                        "failed",
                        0,
                        0,
                        0,
                        1,
                        0,
                        0,
                        0,
                        Some(&e.to_string()),
                        None,
                    );
                    return;
                }
            };
        let scan_ms = scan_started.elapsed().as_millis();

        let files = walk_report.files;
        let skipped_unsupported_scan = walk_report.skipped_unsupported;
        if files.len() >= MAX_WALK_FILES {
            tracing::warn!(
                folder = %import_path,
                "Folder contains more than {} supported files; only importing first {}",
                MAX_WALK_FILES, MAX_WALK_FILES
            );
            emit_folder_scan_event(
                &handle,
                &nb_id,
                "scan_truncated",
                &import_path,
                files.len(),
                Some("Folder scan reached the supported file cap"),
            );
        }

        let file_count = files.len();
        let found = file_count + skipped_unsupported_scan;
        tracing::info!(
            folder = %import_path,
            files_found = file_count,
            skipped_unsupported = skipped_unsupported_scan,
            "Directory walk complete"
        );
        if let Err(reason) = validate_import_batch_notebook(&handle, &nb_id, notebook_epoch) {
            emit_import_batch_receipt(
                &handle,
                &nb_id,
                &import_batch_id,
                notebook_epoch,
                "cancelled_superseded",
                found,
                0,
                0,
                0,
                0,
                skipped_unsupported_scan,
                found,
                Some(&reason),
                None,
            );
            emit_folder_scan_event(
                &handle,
                &nb_id,
                "cancelled_superseded",
                &import_path,
                found,
                Some(&reason),
            );
            return;
        }

        if file_count == 0 {
            emit_folder_scan_event(
                &handle,
                &nb_id,
                "scan_empty",
                &import_path,
                0,
                Some("No importable files found"),
            );
            emit_import_batch_receipt(
                &handle,
                &nb_id,
                &import_batch_id,
                notebook_epoch,
                "empty",
                found,
                0,
                0,
                0,
                0,
                skipped_unsupported_scan,
                0,
                Some("No importable files found"),
                Some(import_batch_performance_receipt(
                    ImportBatchPerformanceInput {
                        elapsed_ms: import_started.elapsed().as_millis(),
                        scan_ms,
                        source_create_ms: 0,
                        ingestion_ms: 0,
                        index_save_ms: 0,
                        found,
                        created: 0,
                        ingested_ready: 0,
                    },
                )),
            );
            return;
        }

        // Phase 1: Create source records (blocking I/O — file reads + copies)
        let mut sources: Vec<(String, String)> = Vec::new();
        let mut failed = 0usize;
        let mut skipped_duplicate = 0usize;
        let source_create_started = Instant::now();
        for batch in files.chunks(SOURCE_CREATION_BATCH_SIZE) {
            if let Err(reason) = validate_import_batch_notebook(&handle, &nb_id, notebook_epoch) {
                emit_import_batch_receipt(
                    &handle,
                    &nb_id,
                    &import_batch_id,
                    notebook_epoch,
                    "cancelled_superseded",
                    found,
                    sources.len(),
                    0,
                    failed,
                    skipped_duplicate,
                    skipped_unsupported_scan,
                    file_count.saturating_sub(sources.len() + skipped_duplicate + failed),
                    Some(&reason),
                    None,
                );
                emit_folder_scan_event(
                    &handle,
                    &nb_id,
                    "cancelled_superseded",
                    &import_path,
                    sources.len(),
                    Some(&reason),
                );
                return;
            }
            let batch_files = batch.to_vec();
            let handle_p1 = handle.clone();
            let nb_id_p1 = nb_id.clone();
            let folder_p1 = folder_create.clone();
            let import_batch_id_p1 = import_batch_id.clone();
            let created = tokio::task::spawn_blocking(move || {
                let state = handle_p1.state::<AppState>();
                let mut created: Vec<(String, String)> = Vec::new();
                let mut failed = 0usize;
                let mut skipped_duplicate = 0usize;
                for file_path in batch_files {
                    if !state.is_active_notebook_epoch(&nb_id_p1, notebook_epoch) {
                        tracing::info!(
                            notebook_id = %nb_id_p1,
                            import_batch_id = %import_batch_id_p1,
                            "Folder import cancelled_superseded before source creation"
                        );
                        break;
                    }
                    if let Ok(meta) = file_path.metadata() {
                        let ext = file_path
                            .extension()
                            .and_then(|e| e.to_str())
                            .unwrap_or("")
                            .to_lowercase();
                        let capability = classify_import_extension(&ext);
                        let limit = import_size_limit_for_source_type(capability.source_type);
                        if meta.len() > limit {
                            tracing::warn!(
                                file = %redact_path(&file_path),
                                size_mb = meta.len() / (1024 * 1024),
                                "Skipping oversized file (>{} MB)",
                                limit / (1024 * 1024)
                            );
                            failed += 1;
                            continue;
                        }
                    }

                    match create_file_source(&nb_id_p1, &file_path, Some(&folder_p1), &state) {
                        Ok((source_id, source_type)) => created.push((source_id, source_type)),
                        Err(GlossError::Ingestion { message, .. }) if message == "duplicate" => {
                            skipped_duplicate += 1;
                        }
                        Err(e) => {
                            failed += 1;
                            tracing::warn!(
                                file = %redact_path(&file_path),
                                error = %e,
                                "Skipping file during folder import"
                            );
                        }
                    }
                }
                (created, skipped_duplicate, failed)
            })
            .await
            .unwrap_or_default();

            let (created_batch, skipped_duplicate_batch, failed_batch) = created;
            skipped_duplicate += skipped_duplicate_batch;
            failed += failed_batch;
            if created_batch.is_empty() {
                continue;
            }

            sources.extend(created_batch);
            let _ = handle.emit(
                "sources:batch_created",
                serde_json::json!({
                    "notebook_id": &nb_id,
                    "import_batch_id": &import_batch_id,
                    "notebook_epoch": notebook_epoch,
                    "count": sources.len(),
                    "created": sources.len(),
                    "found": found,
                }),
            );

            tokio::task::yield_now().await;
        }
        let source_create_ms = source_create_started.elapsed().as_millis();

        let total = sources.len();
        if total == 0 {
            emit_folder_scan_event(
                &handle,
                &nb_id,
                "import_completed",
                &import_path,
                0,
                Some("No new sources created"),
            );
            emit_import_batch_receipt(
                &handle,
                &nb_id,
                &import_batch_id,
                notebook_epoch,
                "completed_empty",
                found,
                0,
                0,
                failed,
                skipped_duplicate,
                skipped_unsupported_scan,
                0,
                Some("No new sources created"),
                Some(import_batch_performance_receipt(
                    ImportBatchPerformanceInput {
                        elapsed_ms: import_started.elapsed().as_millis(),
                        scan_ms,
                        source_create_ms,
                        ingestion_ms: 0,
                        index_save_ms: 0,
                        found,
                        created: 0,
                        ingested_ready: 0,
                    },
                )),
            );
            return;
        }

        // Phase 2: Ingest one at a time on the blocking thread pool. Dense
        // indexing and summary jobs remain enabled so folder imports produce
        // the same release evidence as individual file imports.
        // Images are routed to the vision pipeline (queued jobs) instead.
        let mut terminal_counts = IngestionTerminalCounts::default();
        let ingestion_started = Instant::now();
        for (i, (source_id, source_type)) in sources.into_iter().enumerate() {
            if let Err(reason) = validate_import_batch_notebook(&handle, &nb_id, notebook_epoch) {
                terminal_counts.cancelled_superseded += total.saturating_sub(i);
                emit_import_batch_receipt(
                    &handle,
                    &nb_id,
                    &import_batch_id,
                    notebook_epoch,
                    "cancelled_superseded",
                    found,
                    total,
                    i,
                    failed + terminal_counts.failed,
                    skipped_duplicate,
                    skipped_unsupported_scan + terminal_counts.skipped_unsupported,
                    terminal_counts.cancelled_superseded,
                    Some(&reason),
                    None,
                );
                emit_folder_scan_event(
                    &handle,
                    &nb_id,
                    "cancelled_superseded",
                    &import_path,
                    i,
                    Some(&reason),
                );
                return;
            }
            let nb_id = nb_id.clone();
            let q = q.clone();
            let handle = handle.clone();
            let result = tokio::task::spawn_blocking(move || {
                let state = handle.state::<AppState>();
                match source_type.as_str() {
                    "image" => {
                        let _ =
                            queue_describe_image_job(&q, &state, &nb_id, &source_id, Path::new(""));
                        IngestionTerminalState::SkippedUnsupported
                    }
                    "video" => {
                        let _ = queue_describe_video_job(&q, &state, &nb_id, &source_id);
                        IngestionTerminalState::SkippedUnsupported
                    }
                    "audio" => {
                        let _ = queue_audio_metadata_job(&q, &state, &nb_id, &source_id);
                        IngestionTerminalState::SkippedUnsupported
                    }
                    _ => run_ingestion_inner(
                        &nb_id,
                        &source_id,
                        &state,
                        &handle,
                        &q,
                        IngestionOpts {
                            embed_chunks: crate::state::NATIVE_SEMANTIC_INDEXING_ENABLED,
                            queue_summary: true,
                            emit_progress: false,
                            emit_final_status: false,
                        },
                    ),
                }
            })
            .await;

            match result {
                Ok(terminal_state) => terminal_counts.record(terminal_state),
                Err(e) => {
                    failed += 1;
                    tracing::error!(
                        index = i,
                        total,
                        error = %e,
                        "Ingestion task panicked, continuing with remaining files"
                    );
                }
            }

            // (Removed: 50ms "let GPU memory settle" sleep — that was a
            //  periodic-reset band-aid around in-process FastEmbed. With
            //  the v3 migration defaulting to Ollama, the embedder is
            //  out-of-process and there is nothing to settle. Real
            //  backpressure is provided by the queue / GPU gate.)
        }
        let ingestion_ms = ingestion_started.elapsed().as_millis();

        // Release the batch-level ingestion hold before post-processing.
        drop(batch_ingestion_guard);

        // Save HNSW index once after all sources are ingested
        let index_save_started = Instant::now();
        {
            let handle_save = handle.clone();
            let nb_save = nb_id.clone();
            let _ = tokio::task::spawn_blocking(move || {
                let state = handle_save.state::<AppState>();
                if let Err(e) = state.save_hnsw_index(&nb_save) {
                    tracing::error!(error = %e, "Failed to save HNSW index after batch import");
                }
            })
            .await;
        }
        let index_save_ms = index_save_started.elapsed().as_millis();

        // Notify frontend that batch ingestion is complete
        let ingested_ready = total
            .saturating_sub(failed + terminal_counts.failed)
            .saturating_sub(terminal_counts.skipped_unsupported)
            .saturating_sub(terminal_counts.cancelled_superseded);
        emit_import_batch_receipt(
            &handle,
            &nb_id,
            &import_batch_id,
            notebook_epoch,
            "completed",
            found,
            total,
            ingested_ready,
            failed + terminal_counts.failed,
            skipped_duplicate,
            skipped_unsupported_scan + terminal_counts.skipped_unsupported,
            terminal_counts.cancelled_superseded,
            None,
            Some(import_batch_performance_receipt(
                ImportBatchPerformanceInput {
                    elapsed_ms: import_started.elapsed().as_millis(),
                    scan_ms,
                    source_create_ms,
                    ingestion_ms,
                    index_save_ms,
                    found,
                    created: total,
                    ingested_ready,
                },
            )),
        );
        emit_folder_scan_event(
            &handle,
            &nb_id,
            "import_completed",
            &import_path,
            total,
            None,
        );

        tracing::info!(
            folder = %import_path,
            count = total,
            "Background folder ingestion complete"
        );
    });

    tracing::info!(folder = %path, "Folder import scheduled in background");
    Ok(())
}

#[tauri::command]
pub async fn add_source_paste(
    notebook_id: String,
    title: String,
    text: String,
    state: State<'_, AppState>,
    queue: State<'_, Arc<QueueManager>>,
    app_handle: tauri::AppHandle,
) -> Result<String, GlossError> {
    let source_id = uuid::Uuid::new_v4().to_string();
    let word_count = text.split_whitespace().count() as i32;

    let source = Source {
        id: source_id.clone(),
        source_type: "paste".to_string(),
        title,
        original_filename: None,
        file_hash: None,
        url: None,
        file_path: None,
        content_text: Some(text),
        word_count: Some(word_count),
        metadata: None,
        summary: None,
        summary_model: None,
        status: "pending".to_string(),
        error_message: None,
        selected: true,
        created_at: String::new(),
        updated_at: String::new(),
        processing_state: None,
    };

    state.with_notebook_db_write(&notebook_id, |db| db.insert_source(&source))?;
    sync_notebook_source_count(&state, &notebook_id)?;
    invalidate_suggested_questions(&state, &notebook_id);

    // Spawn chunking + embedding + summary in background
    let nb = notebook_id.clone();
    let src = source_id.clone();
    let q = Arc::clone(&queue);
    let handle = app_handle.clone();
    tauri::async_runtime::spawn(async move {
        let _ = tokio::task::spawn_blocking(move || {
            let state = handle.state::<AppState>();
            run_ingestion(&nb, &src, &state, &handle, &q);
        })
        .await;
    });

    Ok(source_id)
}

#[tauri::command]
pub async fn add_source_url(
    notebook_id: String,
    url: String,
    network_consent: bool,
    state: State<'_, AppState>,
    queue: State<'_, Arc<QueueManager>>,
    app_handle: tauri::AppHandle,
) -> Result<String, GlossError> {
    {
        let app_db = state
            .app_db
            .lock()
            .map_err(|e| GlossError::Other(e.to_string()))?;
        let _ = app_db.get_notebook(&notebook_id)?;
    }

    let fetched = fetch_url_source(&url, network_consent).await?;
    let word_count = fetched.text.split_whitespace().count() as i32;
    let source_id = uuid::Uuid::new_v4().to_string();
    let metadata = serde_json::json!({
        "schema": "UrlImportMetadataV1",
        "receipt": fetched.receipt,
    })
    .to_string();

    let existing = state.with_notebook_db(&notebook_id, |db| {
        db.source_exists_by_hash(&fetched.body_sha256)
    })?;
    if existing {
        return Err(GlossError::Ingestion {
            source_id: String::new(),
            message: "duplicate".to_string(),
        });
    }

    let source = Source {
        id: source_id.clone(),
        source_type: "url".to_string(),
        title: fetched.title,
        original_filename: None,
        file_hash: Some(fetched.body_sha256),
        url: Some(fetched.final_url),
        file_path: None,
        content_text: Some(fetched.text),
        word_count: Some(word_count),
        metadata: Some(metadata),
        summary: None,
        summary_model: None,
        status: "pending".to_string(),
        error_message: None,
        selected: true,
        created_at: String::new(),
        updated_at: String::new(),
        processing_state: None,
    };

    state.with_notebook_db_write(&notebook_id, |db| db.insert_source(&source))?;
    sync_notebook_source_count(&state, &notebook_id)?;
    invalidate_suggested_questions(&state, &notebook_id);

    let nb = notebook_id.clone();
    let src = source_id.clone();
    let q = Arc::clone(&queue);
    let handle = app_handle.clone();
    tauri::async_runtime::spawn(async move {
        let _ = tokio::task::spawn_blocking(move || {
            let state = handle.state::<AppState>();
            run_ingestion(&nb, &src, &state, &handle, &q);
        })
        .await;
    });

    Ok(source_id)
}

#[tauri::command]
pub async fn add_source_youtube_transcript(
    notebook_id: String,
    url: String,
    language: Option<String>,
    network_consent: bool,
    state: State<'_, AppState>,
    queue: State<'_, Arc<QueueManager>>,
    app_handle: tauri::AppHandle,
) -> Result<String, GlossError> {
    {
        let app_db = state
            .app_db
            .lock()
            .map_err(|e| GlossError::Other(e.to_string()))?;
        let _ = app_db.get_notebook(&notebook_id)?;
    }

    let fetched =
        fetch_youtube_transcript_source(&url, language.as_deref(), network_consent).await?;
    let word_count = fetched.text.split_whitespace().count() as i32;
    let source_id = uuid::Uuid::new_v4().to_string();
    let metadata = serde_json::json!({
        "schema": "YouTubeTranscriptMetadataV1",
        "receipt": fetched.receipt,
    })
    .to_string();

    let existing = state.with_notebook_db(&notebook_id, |db| {
        db.source_exists_by_hash(&fetched.transcript_sha256)
    })?;
    if existing {
        return Err(GlossError::Ingestion {
            source_id: String::new(),
            message: "duplicate".to_string(),
        });
    }

    let source = Source {
        id: source_id.clone(),
        source_type: "youtube".to_string(),
        title: fetched.title,
        original_filename: None,
        file_hash: Some(fetched.transcript_sha256),
        url: Some(fetched.watch_url),
        file_path: None,
        content_text: Some(fetched.text),
        word_count: Some(word_count),
        metadata: Some(metadata),
        summary: None,
        summary_model: None,
        status: "pending".to_string(),
        error_message: None,
        selected: true,
        created_at: String::new(),
        updated_at: String::new(),
        processing_state: None,
    };

    state.with_notebook_db_write(&notebook_id, |db| db.insert_source(&source))?;
    sync_notebook_source_count(&state, &notebook_id)?;
    invalidate_suggested_questions(&state, &notebook_id);

    let nb = notebook_id.clone();
    let src = source_id.clone();
    let q = Arc::clone(&queue);
    let handle = app_handle.clone();
    tauri::async_runtime::spawn(async move {
        let _ = tokio::task::spawn_blocking(move || {
            let state = handle.state::<AppState>();
            run_ingestion(&nb, &src, &state, &handle, &q);
        })
        .await;
    });

    Ok(source_id)
}

#[tauri::command]
pub async fn delete_source(
    notebook_id: String,
    source_id: String,
    state: State<'_, AppState>,
    queue: State<'_, Arc<QueueManager>>,
) -> Result<(), GlossError> {
    let source = state.with_notebook_db(&notebook_id, |db| db.get_source(&source_id))?;
    let old_embedding_ids = state.with_notebook_db(&notebook_id, |db| {
        db.get_embedding_ids_for_source(&source_id)
    })?;
    let notebook_dir = {
        let app_db = state
            .app_db
            .lock()
            .map_err(|e| GlossError::Other(e.to_string()))?;
        let notebook = app_db.get_notebook(&notebook_id)?;
        PathBuf::from(notebook.directory)
    };

    let cancelled = jobs::cancel_jobs_matching(&queue, |job, _status| {
        job.notebook_id() == notebook_id && job.source_id() == source_id
    });
    if cancelled > 0 {
        tracing::info!(
            notebook_id,
            source_id,
            cancelled,
            "Cancelled queued background jobs for deleted source"
        );
    }

    state.with_notebook_db_write(&notebook_id, |db| {
        db.delete_source_with_projection_invalidation(&notebook_id, &source_id)
    })?;

    if !old_embedding_ids.is_empty() {
        let removed_count = {
            // Recover from a poisoned lock instead of failing every retry with
            // "poisoned lock: another task failed inside".
            let mut indices = state.hnsw_indices.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(index) = indices.get_mut(&notebook_id) {
                let mut removed = 0usize;
                for embedding_id in &old_embedding_ids {
                    match index.remove(*embedding_id) {
                        Ok(_) => removed += 1,
                        Err(e) => tracing::warn!(
                            notebook_id,
                            source_id,
                            embedding_id,
                            error = %e,
                            "Failed to remove source vector from HNSW index"
                        ),
                    }
                }
                removed
            } else {
                0
            }
        };

        if removed_count > 0 {
            if let Err(e) = state.save_hnsw_index(&notebook_id) {
                tracing::warn!(
                    notebook_id,
                    source_id,
                    error = %e,
                    "Failed to persist HNSW index after source deletion"
                );
            }
        }
    }

    sync_notebook_source_count(&state, &notebook_id)?;
    invalidate_suggested_questions(&state, &notebook_id);

    if let Some(file_path) = source.file_path.as_deref() {
        let sources_dir = notebook_dir.join("sources");
        match crate::redaction::safe_join_under(&sources_dir, file_path) {
            Ok(source_file) if source_file.exists() => {
                if let Err(e) = std::fs::remove_file(&source_file) {
                    tracing::warn!(
                        notebook_id,
                        source_id,
                        path = %redact_path(&source_file),
                        error = %e,
                        "Failed to remove deleted source file from disk"
                    );
                }
            }
            // Path is malicious (escapes sources dir) — log and skip.
            Err(e) => {
                tracing::warn!(
                    notebook_id,
                    source_id,
                    file_path = %file_path,
                    error = %e,
                    "Skipping unlink: file_path fails sources-dir safety check"
                );
            }
            // File not present on disk — nothing to clean up.
            Ok(_) => {}
        }
    }

    Ok(())
}

fn failed_import_source_ids(
    state: &AppState,
    notebook_id: &str,
) -> Result<Vec<String>, GlossError> {
    state.with_notebook_db(notebook_id, |db| {
        let mut stmt = db.conn().prepare(
            "SELECT id FROM sources WHERE status = 'error' ORDER BY updated_at DESC, id",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(GlossError::Database)
    })
}

fn quarantine_failed_import_source_rows(
    state: &AppState,
    notebook_id: &str,
) -> Result<usize, GlossError> {
    state.with_notebook_db_write(notebook_id, |db| {
        let updated = db.conn().execute(
            "UPDATE sources
             SET selected = 0,
                 updated_at = datetime('now')
             WHERE status = 'error' AND selected = 1",
            [],
        )?;
        db.conn().execute(
            "INSERT INTO source_processing_state (
                source_id, lifecycle_status, last_error, updated_at
             )
             SELECT id, 'quarantined_failed_import', error_message, datetime('now')
             FROM sources
             WHERE status = 'error'
             ON CONFLICT(source_id) DO UPDATE SET
                lifecycle_status = excluded.lifecycle_status,
                last_error = excluded.last_error,
                updated_at = excluded.updated_at",
            [],
        )?;
        Ok(updated)
    })
}

fn delete_source_ids_for_notebook(
    notebook_id: &str,
    source_ids: &[String],
    state: &AppState,
    queue: &Arc<QueueManager>,
) -> Result<u32, GlossError> {
    let notebook_dir = {
        let app_db = state
            .app_db
            .lock()
            .map_err(|e| GlossError::Other(e.to_string()))?;
        let notebook = app_db.get_notebook(notebook_id)?;
        PathBuf::from(notebook.directory)
    };

    let mut cancelled_jobs = 0u32;
    for source_id in source_ids {
        let source = state.with_notebook_db(notebook_id, |db| db.get_source(source_id))?;
        let old_embedding_ids =
            state.with_notebook_db(notebook_id, |db| db.get_embedding_ids_for_source(source_id))?;

        let cancelled = jobs::cancel_jobs_matching(queue, |job, _status| {
            job.notebook_id() == notebook_id && job.source_id() == source_id
        });
        cancelled_jobs += cancelled;
        if cancelled > 0 {
            tracing::info!(
                notebook_id,
                source_id,
                cancelled,
                "Cancelled queued background jobs for deleted source"
            );
        }

        state.with_notebook_db_write(notebook_id, |db| {
            db.delete_source_with_projection_invalidation(notebook_id, source_id)
        })?;

        if !old_embedding_ids.is_empty() {
            let mut indices = state
                .hnsw_indices
                .lock()
                .map_err(|e| GlossError::Other(e.to_string()))?;
            if let Some(index) = indices.get_mut(notebook_id) {
                for embedding_id in &old_embedding_ids {
                    if let Err(e) = index.remove(*embedding_id) {
                        tracing::warn!(
                            notebook_id,
                            source_id,
                            embedding_id,
                            error = %e,
                            "Failed to remove source vector from HNSW index"
                        );
                    }
                }
            }
        }

        if let Some(file_path) = source.file_path.as_deref() {
            let sources_dir = notebook_dir.join("sources");
            match crate::redaction::safe_join_under(&sources_dir, file_path) {
                Ok(source_file) if source_file.exists() => {
                    if let Err(e) = std::fs::remove_file(&source_file) {
                        tracing::warn!(
                            notebook_id,
                            source_id,
                            path = %redact_path(&source_file),
                            error = %e,
                            "Failed to remove deleted source file from disk"
                        );
                    }
                }
                // Path is malicious (escapes sources dir) — log and skip.
                Err(e) => {
                    tracing::warn!(
                        notebook_id,
                        source_id,
                        file_path = %file_path,
                        error = %e,
                        "Skipping unlink: file_path fails sources-dir safety check"
                    );
                }
                // File not present on disk — nothing to clean up.
                Ok(_) => {}
            }
        }
    }

    if !source_ids.is_empty() {
        if let Err(e) = state.save_hnsw_index(notebook_id) {
            tracing::warn!(
                notebook_id,
                error = %e,
                "Failed to persist HNSW index after bulk source deletion"
            );
        }
        sync_notebook_source_count(state, notebook_id)?;
        invalidate_suggested_questions(state, notebook_id);
    }

    Ok(cancelled_jobs)
}

#[tauri::command]
pub async fn delete_sources(
    notebook_id: String,
    source_ids: Vec<String>,
    state: State<'_, AppState>,
    queue: State<'_, Arc<QueueManager>>,
) -> Result<(), GlossError> {
    delete_source_ids_for_notebook(&notebook_id, &source_ids, &state, &queue)?;
    Ok(())
}

#[tauri::command]
pub async fn quarantine_failed_imports(
    notebook_id: String,
    state: State<'_, AppState>,
    queue: State<'_, Arc<QueueManager>>,
) -> Result<FailedImportQuarantineReceipt, GlossError> {
    let failed_ids = failed_import_source_ids(&state, &notebook_id)?;
    let cancelled = jobs::cancel_jobs_matching(&queue, |job, _status| {
        job.notebook_id() == notebook_id && failed_ids.iter().any(|id| id == job.source_id())
    });
    let quarantined = quarantine_failed_import_source_rows(&state, &notebook_id)?;
    invalidate_suggested_questions(&state, &notebook_id);
    Ok(FailedImportQuarantineReceipt {
        schema: "FailedImportQuarantineReceiptV1",
        receipt_id: uuid::Uuid::new_v4().to_string(),
        notebook_id,
        action: "quarantine".to_string(),
        failed_sources_before: failed_ids.len(),
        affected_sources: failed_ids.len(),
        quarantined_sources: quarantined,
        deleted_sources: 0,
        cancelled_queue_jobs: cancelled,
        recorded_utc: crate::time_compat::now_rfc3339(),
    })
}

#[tauri::command]
pub async fn delete_failed_imports(
    notebook_id: String,
    state: State<'_, AppState>,
    queue: State<'_, Arc<QueueManager>>,
) -> Result<FailedImportQuarantineReceipt, GlossError> {
    let failed_ids = failed_import_source_ids(&state, &notebook_id)?;
    let cancelled = delete_source_ids_for_notebook(&notebook_id, &failed_ids, &state, &queue)?;
    Ok(FailedImportQuarantineReceipt {
        schema: "FailedImportQuarantineReceiptV1",
        receipt_id: uuid::Uuid::new_v4().to_string(),
        notebook_id,
        action: "delete".to_string(),
        failed_sources_before: failed_ids.len(),
        affected_sources: failed_ids.len(),
        quarantined_sources: 0,
        deleted_sources: failed_ids.len(),
        cancelled_queue_jobs: cancelled,
        recorded_utc: crate::time_compat::now_rfc3339(),
    })
}

#[tauri::command]
pub async fn get_source_content(
    notebook_id: String,
    source_id: String,
    state: State<'_, AppState>,
) -> Result<SourceContent, GlossError> {
    state.with_notebook_db(&notebook_id, |db| {
        let source = db.get_source(&source_id)?;
        Ok(SourceContent {
            content_text: source.content_text,
            word_count: source.word_count,
        })
    })
}

/// Retry one source with an observed terminal or queued disposition. The caller
/// owns batching; this function never detaches unobserved text ingestion work.
fn source_retry_needs_native_dense_rebuild(
    state: &AppState,
    notebook_id: &str,
    source_id: &str,
) -> Result<bool, GlossError> {
    state.with_notebook_db(notebook_id, |db| {
        let embedding_failure = db
            .native_embedding_failures()?
            .iter()
            .any(|(failed_source_id, _)| failed_source_id == source_id);
        if !embedding_failure {
            return Ok(false);
        }
        Ok(db
            .embedding_index_metadata(crate::db::notebook_db::NATIVE_HNSW_INDEX_ID)?
            .is_some_and(|metadata| metadata.status != "ready"))
    })
}

async fn retry_source_ingestion_inner(
    notebook_id: &str,
    source_id: &str,
    state: &AppState,
    queue: &Arc<QueueManager>,
    app_handle: &tauri::AppHandle,
) -> Result<RetrySourceDisposition, GlossError> {
    invalidate_suggested_questions(state, notebook_id);

    // Persisted queue work is the idempotency owner for media/index retries.
    // Repeated clicks observe the existing job instead of resetting the source
    // underneath it or appending a duplicate.
    for (_job_id, status, data_json) in queue
        .list_jobs_with_data()
        .map_err(|error| GlossError::Other(error.to_string()))?
    {
        if !matches!(status.as_str(), "pending" | "processing") {
            continue;
        }
        if let Ok(job) = serde_json::from_str::<GlossJob>(&data_json) {
            if job.notebook_id() == notebook_id && job.source_id() == source_id {
                return Ok(RetrySourceDisposition::AlreadyRunning);
            }
        }
    }

    // Restoring an embedding configuration deliberately marks the notebook's
    // derived dense index stale. A per-source Retry must repair that owner
    // boundary before it can republish any chunk labels; otherwise every retry
    // repeats the same typed "explicit rebuild required" failure.
    if source_retry_needs_native_dense_rebuild(state, notebook_id, source_id)? {
        let rebuild = native_dense_rebuild(notebook_id.to_string(), app_handle.clone()).await;
        let rebuild = match rebuild {
            // Full rebuild tried to embed legacy chunks before Retry could
            // replace them. Publish only the other sources first, leaving
            // this source failed until the normal import path embeds it.
            Err(GlossError::EmbeddingInputTooLong) => {
                native_dense_rebuild_inner(
                    notebook_id.to_string(),
                    app_handle.clone(),
                    Some(source_id.to_string()),
                )
                .await
            }
            result => result,
        };
        let receipt = rebuild.map_err(|error| {
            retry_source_error(
                state,
                app_handle,
                notebook_id,
                source_id,
                format!("Native dense repair before source retry failed: {error}"),
            )
        })?;
        tracing::info!(
            notebook_id,
            source_id,
            rebuild_id = %receipt.rebuild_id,
            chunks_indexed = receipt.chunks_indexed,
            sources_recovered = receipt.sources_recovered,
            "Repaired stale native dense projection before source retry"
        );
    }

    // Capture labels and claim the retry under the notebook writer. A second
    // request sees pending/ready rather than replaying the destructive reset.
    let (source_type, old_embedding_ids) = match claim_source_retry(state, notebook_id, source_id)?
    {
        RetrySourceClaim::AlreadyRunning => return Ok(RetrySourceDisposition::AlreadyRunning),
        RetrySourceClaim::Completed => return Ok(RetrySourceDisposition::Completed),
        RetrySourceClaim::Claimed {
            source_type,
            old_embedding_ids,
        } => (source_type, old_embedding_ids),
    };

    if !old_embedding_ids.is_empty() {
        let removed_count = {
            let mut indices = state.hnsw_indices.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(index) = indices.get_mut(notebook_id) {
                let mut removed = 0usize;
                for eid in &old_embedding_ids {
                    match index.remove(*eid) {
                        Ok(_) => removed += 1,
                        Err(error) => tracing::warn!(
                            notebook_id,
                            source_id,
                            embedding_id = eid,
                            error = %error,
                            "Failed to remove old HNSW vector during retry"
                        ),
                    }
                }
                removed
            } else {
                0
            }
        };
        tracing::debug!(count = removed_count, source_id, "Removed old HNSW vectors");
        if removed_count > 0 {
            if let Err(error) = state.save_hnsw_index(notebook_id) {
                tracing::warn!(
                    notebook_id,
                    source_id,
                    error = %error,
                    "Failed to persist HNSW index after retry cleanup"
                );
            }
        }
    }

    match source_type.as_str() {
        "image" => {
            queue_describe_image_job(queue, state, notebook_id, source_id, Path::new("")).map_err(
                |message| retry_source_error(state, app_handle, notebook_id, source_id, message),
            )?;
            emit_status(app_handle, notebook_id, source_id, "pending", None);
            Ok(RetrySourceDisposition::Queued)
        }
        "video" => {
            queue_describe_video_job(queue, state, notebook_id, source_id).map_err(|message| {
                retry_source_error(state, app_handle, notebook_id, source_id, message)
            })?;
            emit_status(app_handle, notebook_id, source_id, "pending", None);
            Ok(RetrySourceDisposition::Queued)
        }
        "audio" => {
            queue_audio_metadata_job(queue, state, notebook_id, source_id).map_err(|message| {
                retry_source_error(state, app_handle, notebook_id, source_id, message)
            })?;
            emit_status(app_handle, notebook_id, source_id, "pending", None);
            Ok(RetrySourceDisposition::Queued)
        }
        _ => {
            let notebook = notebook_id.to_string();
            let source = source_id.to_string();
            let queue = Arc::clone(queue);
            let handle = app_handle.clone();
            let terminal = tokio::task::spawn_blocking(move || {
                let state = handle.state::<AppState>();
                run_ingestion_inner(
                    &notebook,
                    &source,
                    &state,
                    &handle,
                    &queue,
                    IngestionOpts::default(),
                )
            })
            .await;
            let terminal = match terminal {
                Ok(terminal) => terminal,
                Err(error) => {
                    return Err(retry_source_error(
                        state,
                        app_handle,
                        notebook_id,
                        source_id,
                        format!("Retry ingestion task failed: {error}"),
                    ));
                }
            };
            match terminal {
                IngestionTerminalState::Ready | IngestionTerminalState::SkippedUnsupported => {
                    Ok(RetrySourceDisposition::Completed)
                }
                IngestionTerminalState::DeletedDuringIngestion => Err(GlossError::NotFound(
                    format!("Source {source_id} was deleted during retry"),
                )),
                IngestionTerminalState::Error => {
                    let message = state
                        .with_notebook_db(notebook_id, |db| db.get_source(source_id))?
                        .error_message
                        .unwrap_or_else(|| "Retry ingestion failed".to_string());
                    Err(retry_source_error(
                        state,
                        app_handle,
                        notebook_id,
                        source_id,
                        message,
                    ))
                }
            }
        }
    }
}

#[tauri::command]
pub async fn retry_source_ingestion(
    notebook_id: String,
    source_id: String,
    state: State<'_, AppState>,
    queue: State<'_, Arc<QueueManager>>,
    app_handle: tauri::AppHandle,
) -> Result<(), GlossError> {
    retry_source_ingestion_inner(&notebook_id, &source_id, &state, &queue, &app_handle)
        .await
        .map(|_| ())
}

/// Retry every failed source through one bounded backend operation. Native
/// embedding-only failures are repaired once for the notebook; remaining
/// sources are handled sequentially with per-source observed outcomes.
#[tauri::command]
pub async fn retry_failed_imports(
    notebook_id: String,
    state: State<'_, AppState>,
    queue: State<'_, Arc<QueueManager>>,
    app_handle: tauri::AppHandle,
) -> Result<RetryFailedImportsReceipt, GlossError> {
    let _batch_guard = RETRY_FAILED_IMPORTS_GATE
        .acquire()
        .await
        .map_err(|error| GlossError::Other(format!("Retry batch gate closed: {error}")))?;
    let failed_before = failed_import_source_ids(&state, &notebook_id)?;
    let embedding_failures_before = state.with_notebook_db(&notebook_id, |db| {
        db.native_embedding_failures().map(|rows| rows.len())
    })?;
    let mut recovered_by_dense_rebuild = 0usize;
    let mut errors = Vec::new();

    if embedding_failures_before > 0 {
        match native_dense_rebuild(notebook_id.clone(), app_handle.clone()).await {
            Ok(receipt) => recovered_by_dense_rebuild = receipt.sources_recovered,
            Err(GlossError::EmbeddingInputTooLong) => {
                // Per-source Retry below can replace the old chunking. Its
                // outcomes are authoritative, not this intermediate error.
                tracing::info!(
                    notebook_id,
                    "Retrying sources after a legacy chunk exceeded the embedding context"
                );
            }
            Err(error) => errors.push(RetryFailedSourceError {
                source_id: "<native-dense-rebuild>".to_string(),
                error: error.to_string(),
            }),
        }
    }

    let remaining = failed_import_source_ids(&state, &notebook_id)?;
    let remaining_sources = state.with_notebook_db(&notebook_id, |db| {
        remaining
            .iter()
            .map(|source_id| db.get_source(source_id))
            .collect::<Result<Vec<_>, _>>()
    })?;
    let vision_preflight = remaining_sources
        .iter()
        .any(|source| matches!(source.source_type.as_str(), "image" | "video"))
        .then(|| resolve_background_job_config(&state, BackgroundJobKind::Vision))
        .transpose();

    let mut retried_sources = 0usize;
    let mut already_running_sources = 0usize;
    let mut queued_sources = 0usize;
    let mut completed_sources = 0usize;
    for source in remaining_sources {
        if matches!(source.source_type.as_str(), "image" | "video") {
            if let Err(error) = &vision_preflight {
                errors.push(RetryFailedSourceError {
                    source_id: source.id,
                    error: error.clone(),
                });
                continue;
            }
        }
        retried_sources += 1;
        match retry_source_ingestion_inner(&notebook_id, &source.id, &state, &queue, &app_handle)
            .await
        {
            Ok(RetrySourceDisposition::AlreadyRunning) => already_running_sources += 1,
            Ok(RetrySourceDisposition::Queued) => queued_sources += 1,
            Ok(RetrySourceDisposition::Completed) => completed_sources += 1,
            Err(error) => errors.push(RetryFailedSourceError {
                source_id: source.id,
                error: error.to_string(),
            }),
        }
    }

    let failed_sources = failed_import_source_ids(&state, &notebook_id)?.len();
    Ok(RetryFailedImportsReceipt {
        schema: "RetryFailedImportsReceiptV1",
        receipt_id: uuid::Uuid::new_v4().to_string(),
        notebook_id,
        failed_sources_before: failed_before.len(),
        recovered_by_dense_rebuild,
        retried_sources,
        already_running_sources,
        queued_sources,
        completed_sources,
        failed_sources,
        errors,
        recorded_utc: crate::time_compat::now_rfc3339(),
    })
}

/// Get notebook-level statistics (Fix 10).
#[tauri::command]
pub async fn get_notebook_stats(
    notebook_id: String,
    state: State<'_, AppState>,
) -> Result<NotebookStats, GlossError> {
    state.with_notebook_db(&notebook_id, |db| db.get_stats())
}

#[tauri::command]
pub async fn diagnose_retrieval_coverage(
    notebook_id: String,
    source_scope: Option<SourceScope>,
    state: State<'_, AppState>,
) -> Result<RetrievalCoverage, GlossError> {
    state.with_notebook_db(&notebook_id, |db| {
        let sources = db.list_sources()?;
        let resolved = source_scope.unwrap_or(SourceScope::All).resolve(&sources);
        db.retrieval_coverage(&resolved)
    })
}

#[tauri::command]
pub async fn diagnose_retrieval_query(
    notebook_id: String,
    query: String,
    source_scope: SourceScope,
    limit: Option<usize>,
    state: State<'_, AppState>,
) -> Result<RetrievalDiagnostics, GlossError> {
    let probe = run_retrieval_probe(
        notebook_id.clone(),
        query.clone(),
        source_scope.clone(),
        limit,
        state.clone(),
    )
    .await?;
    let coverage = state.with_notebook_db(&notebook_id, |db| {
        let sources = db.list_sources()?;
        let resolved = source_scope.resolve(&sources);
        db.retrieval_coverage(&resolved)
    })?;
    let fallback_allowed = {
        let app_db = state
            .app_db
            .lock()
            .map_err(|e| GlossError::Other(e.to_string()))?;
        crate::commands::chat::setting_is_enabled(app_db.get_setting("memory_backend_fallback")?)
    };
    let vector_status =
        semantic_memory_vector_artifact_status(notebook_id.clone(), state.clone()).await?;
    let semantic_links_missing = coverage
        .total_chunks
        .saturating_sub(coverage.semantic_links_healthy);
    let semantic_ready = coverage.total_chunks > 0 && semantic_links_missing == 0;
    let fallback_used = !semantic_ready && fallback_allowed;
    let fallback_reason = if !semantic_ready {
        Some("semantic-memory projection required for selected scope".to_string())
    } else {
        None
    };

    Ok(RetrievalDiagnostics {
        query,
        scope_kind: probe.source_scope_kind,
        scoped_sources: probe.scoped_sources,
        scoped_chunks: coverage.total_chunks,
        fts_indexed_chunks: coverage.fts_indexed_chunks,
        bm25_hit_count: probe.bm25_candidates,
        semantic_links_total: coverage.semantic_links_total,
        semantic_links_healthy: coverage.semantic_links_healthy,
        semantic_links_missing,
        semantic_links_degraded: coverage.semantic_links_degraded,
        semantic_search_attempted: semantic_ready,
        semantic_candidate_count: probe.vector_candidates,
        candidate_backend: vector_status.candidate_backend,
        fallback_allowed,
        fallback_used,
        fallback_reason,
        retrieval_mode: if semantic_ready {
            "semantic_memory".to_string()
        } else if probe.bm25_candidates > 0 {
            "bm25_only".to_string()
        } else {
            "unavailable".to_string()
        },
    })
}

#[tauri::command]
pub async fn run_retrieval_probe(
    notebook_id: String,
    query: String,
    source_scope: SourceScope,
    limit: Option<usize>,
    state: State<'_, AppState>,
) -> Result<RetrievalProbeReceipt, GlossError> {
    let comparison = compare_memory_backends(
        notebook_id.clone(),
        query.clone(),
        source_scope.clone(),
        limit,
        state.clone(),
    )
    .await?;
    let (scope_kind, scoped_sources, scoped_chunks) =
        state.with_notebook_db(&notebook_id, |db| {
            let sources = db.list_sources()?;
            let resolved = source_scope.resolve(&sources);
            let coverage = db.retrieval_coverage(&resolved)?;
            Ok((
                format!("{:?}", resolved.kind()).to_ascii_lowercase(),
                resolved.source_count(),
                coverage.total_chunks,
            ))
        })?;
    let semantic = comparison.semantic_memory_result.as_ref();
    let raw_receipt = semantic
        .and_then(|result| result.provenance.get("semantic_memory_receipt"))
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}));
    let candidate_backend = receipt_string(&raw_receipt, "candidate_backend");
    let vector_candidates = semantic.map(|result| result.candidates.len()).unwrap_or(0);
    let tq_candidates =
        if crate::memory::turbo_quant_proof::has_fresh_turbo_quant_proof(&raw_receipt) {
            vector_candidates
        } else {
            0
        };
    let mut degradation_markers = semantic
        .map(|result| result.degradation_markers.clone())
        .unwrap_or_default();
    degradation_markers.extend(comparison.unmapped_semantic_candidates.clone());
    degradation_markers.sort();
    degradation_markers.dedup();

    let receipt = RetrievalProbeReceipt {
        receipt_id: uuid::Uuid::new_v4().to_string(),
        notebook_id: notebook_id.clone(),
        query_digest: query_digest(&query),
        source_scope_kind: scope_kind,
        scoped_sources,
        scoped_chunks,
        backend_requested: semantic
            .map(|result| result.backend_requested.clone())
            .unwrap_or_else(|| MEMORY_BACKEND_GLOSS_LOCAL.to_string()),
        backend_used: semantic
            .map(|result| result.backend_used.clone())
            .unwrap_or_else(|| MEMORY_BACKEND_GLOSS_LOCAL.to_string()),
        bm25_candidates: comparison.local_backend_result.candidates.len(),
        vector_candidates,
        tq_candidates,
        candidate_backend,
        artifact_generation_id: receipt_string(&raw_receipt, "artifact_generation_id"),
        vector_artifact_manifest_digest: receipt_string(
            &raw_receipt,
            "vector_artifact_manifest_digest",
        ),
        exact_rerank: raw_receipt
            .get("exact_rerank")
            .and_then(|value| value.as_bool())
            .unwrap_or(false),
        exact_rerank_count: receipt_usize(&raw_receipt, "exact_rerank_count"),
        fallback_used: semantic.map(|result| result.fallback_used).unwrap_or(true),
        fallback_reason: semantic.and_then(|result| result.fallback_reason.clone()),
        degradation_markers,
    };
    record_retrieval_probe_receipt(&state, &receipt, &raw_receipt)?;
    Ok(receipt)
}

/// Queue summary jobs for all sources that are ready but have no summary.
#[tauri::command]
pub async fn regenerate_missing_summaries(
    notebook_id: String,
    state: State<'_, AppState>,
    queue: State<'_, Arc<QueueManager>>,
) -> Result<QueueSummariesResponse, GlossError> {
    Ok(queue_notebook_summaries(&state, &queue, &notebook_id, true))
}

/// Auto-queue missing summaries for a notebook. Used by both the
/// `regenerate_missing_summaries` command and the summary_job_loop idle logic.
/// Returns the number of jobs queued.
///
/// Deduplication: if there are already pending or processing jobs in the queue,
/// skip queueing to prevent duplicate accumulation. The next call (after the
/// queue drains) will pick up any remaining unsummarized sources.
pub(crate) fn auto_queue_notebook_summaries(
    state: &AppState,
    queue: &Arc<QueueManager>,
    notebook_id: &str,
) -> QueueSummariesResponse {
    queue_notebook_summaries(state, queue, notebook_id, false)
}

fn queue_notebook_summaries(
    state: &AppState,
    queue: &Arc<QueueManager>,
    notebook_id: &str,
    explicit_requested: bool,
) -> QueueSummariesResponse {
    let sources =
        match state.with_notebook_db(notebook_id, |db| db.list_source_headers_needing_summary()) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(notebook_id, error = %e, "Failed to list sources for auto-queue");
                return QueueSummariesResponse {
                    queued: 0,
                    diagnostics: vec![e.to_string()],
                };
            }
        };

    let mut queued = 0u32;
    let mut diagnostics = Vec::new();
    for source in &sources {
        match queue_summary_job_with_intent(
            queue,
            state,
            notebook_id,
            &source.id,
            &source.title,
            explicit_requested,
        ) {
            Ok(true) => queued += 1,
            Ok(false) => {}
            Err(diagnostic) => push_diagnostic(&mut diagnostics, diagnostic),
        }
    }

    if queued > 0 {
        tracing::info!(notebook_id, queued, "Auto-queued missing summary jobs");
    }
    QueueSummariesResponse {
        queued,
        diagnostics,
    }
}

#[derive(Debug, Serialize)]
pub struct QueueStatusResponse {
    pub paused: bool,
    pub mode: String,
    pub pending: u32,
    pub processing: u32,
    pub completed: u32,
    pub failed: u32,
    pub gate_owners: Vec<crate::state::RuntimeGateOwner>,
    pub summary_backend: BackgroundBackendStatus,
    pub vision_backend: BackgroundBackendStatus,
}

/// Pause background summary generation.
#[tauri::command]
pub async fn pause_summaries(
    state: State<'_, AppState>,
    queue: State<'_, Arc<QueueManager>>,
) -> Result<(), GlossError> {
    let app_db = state
        .app_db
        .lock()
        .map_err(|error| GlossError::Other(error.to_string()))?;
    app_db.set_setting("summary_mode", SUMMARY_MODE_MANUAL)?;
    state.summary_paused.store(true, Ordering::SeqCst);
    let cancelled =
        jobs::cancel_summary_jobs(&queue).map_err(|error| GlossError::Other(error.to_string()))?;
    tracing::info!("Summary generation paused by user");
    if cancelled > 0 {
        tracing::info!(cancelled, "Cancelled in-flight background jobs for pause");
    }
    Ok(())
}

/// Resume background summary generation.
#[tauri::command]
pub async fn resume_summaries(
    state: State<'_, AppState>,
    queue: State<'_, Arc<QueueManager>>,
) -> Result<(), GlossError> {
    persist_summary_mode(&state, SUMMARY_MODE_AUTO)?;
    state.summary_paused.store(false, Ordering::SeqCst);
    let cancelled = jobs::cancel_jobs_not_matching_active_notebook(
        &queue,
        state.get_active_notebook_id().as_deref(),
        state.get_active_epoch(),
    );
    tracing::info!("Summary generation resumed by user");
    if cancelled > 0 {
        tracing::info!(cancelled, "Cancelled stale jobs on summary resume");
    }
    Ok(())
}

/// Get the current queue status (paused state + job counts).
#[tauri::command]
pub async fn get_queue_status(
    state: State<'_, AppState>,
    queue: State<'_, Arc<QueueManager>>,
) -> Result<QueueStatusResponse, GlossError> {
    let paused = state.summary_paused.load(Ordering::SeqCst);
    let stats = queue
        .count_by_status()
        .map_err(|e| GlossError::Other(e.to_string()))?;
    Ok(QueueStatusResponse {
        paused,
        mode: if paused {
            SUMMARY_MODE_MANUAL.to_string()
        } else {
            SUMMARY_MODE_AUTO.to_string()
        },
        pending: stats.pending,
        processing: stats.processing,
        completed: stats.completed,
        failed: stats.failed,
        gate_owners: state.gate_owners_snapshot(),
        summary_backend: background_backend_status(&state, BackgroundJobKind::Summary),
        vision_backend: background_backend_status(&state, BackgroundJobKind::Vision),
    })
}

fn active_memory_backend(state: &AppState) -> Result<String, GlossError> {
    let app_db = state
        .app_db
        .lock()
        .map_err(|e| GlossError::Other(e.to_string()))?;
    let backend = app_db
        .get_setting("memory_backend")?
        .unwrap_or_else(|| MEMORY_BACKEND_GLOSS_LOCAL.to_string());
    if backend == crate::memory::MEMORY_BACKEND_SEMANTIC_MEMORY_PREVIEW
        && !features::semantic_memory_preview_active(&app_db)?
    {
        return Ok(MEMORY_BACKEND_GLOSS_LOCAL.to_string());
    }
    Ok(backend)
}

fn link_status_for_notebook(
    state: &AppState,
    notebook_id: &str,
) -> Result<SemanticMemoryLinkStatus, GlossError> {
    state.with_notebook_db(notebook_id, |db| {
        // Guard: if the semantic_memory_links table doesn't exist (fresh DB, no SM config),
        // return a safe empty status instead of crashing on the query.
        if !db.table_exists("semantic_memory_links")? {
            return Ok(SemanticMemoryLinkStatus {
                notebook_id: notebook_id.to_string(),
                total_links: 0,
                synced_links: 0,
                stale_links: 0,
                failed_links: 0,
                missing_document_links: 0,
                degraded_links: 0,
                reason_codes: vec!["semantic_memory_links_table_missing".to_string()],
                last_sync_error: None,
            });
        }
        let (total, synced, stale, failed, missing_docs, last_error): (
            i64,
            i64,
            i64,
            i64,
            i64,
            Option<String>,
        ) = db.conn().query_row(
            "SELECT
                COUNT(*),
                COALESCE(SUM(CASE WHEN sync_status = 'synced' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN sync_status = 'stale' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN sync_status = 'failed' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN sm_document_id IS NULL THEN 1 ELSE 0 END), 0),
                (SELECT sync_error FROM semantic_memory_links
                 WHERE sync_error IS NOT NULL AND sync_error != ''
                 ORDER BY synced_at DESC LIMIT 1)
             FROM semantic_memory_links",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )?;

        let degraded_links =
            stale.max(0) as usize + failed.max(0) as usize + missing_docs.max(0) as usize;
        let mut reason_codes = Vec::new();
        if total == 0 {
            reason_codes.push("semantic_memory_links_missing".to_string());
        }
        if stale > 0 || failed > 0 || missing_docs > 0 {
            reason_codes.push("semantic_memory_links_degraded".to_string());
        }

        Ok(SemanticMemoryLinkStatus {
            notebook_id: notebook_id.to_string(),
            total_links: total.max(0) as usize,
            synced_links: synced.max(0) as usize,
            stale_links: stale.max(0) as usize,
            failed_links: failed.max(0) as usize,
            missing_document_links: missing_docs.max(0) as usize,
            degraded_links,
            reason_codes,
            last_sync_error: last_error,
        })
    })
}

fn semantic_projection_required_for_status(
    state: &AppState,
    notebook_id: &str,
) -> Result<bool, GlossError> {
    state.with_notebook_db(notebook_id, |db| {
        let sources = db.list_sources()?;
        let resolved = SourceScope::All.resolve(&sources);
        let coverage = db.retrieval_coverage(&resolved)?;
        if coverage.total_chunks == 0 {
            return Ok(false);
        }
        let summary = db.semantic_memory_projection_summary(notebook_id, &resolved)?;
        Ok(summary.projection_required || summary.healthy_links < coverage.total_chunks)
    })
}

#[derive(Debug)]
struct SelectedBackendHealth {
    index_sync_status: String,
    last_sync_error: Option<String>,
    fallback_reason: Option<String>,
    fallback_reason_code: Option<RetrievalReasonCode>,
    degradation_markers: Vec<String>,
    degraded: bool,
    diagnostic: Option<String>,
}

fn selected_backend_health(
    requested_backend: &str,
    link_status: Option<&SemanticMemoryLinkStatus>,
    embedding_index_metadata: &[EmbeddingIndexStatusView],
    semantic_memory_available: bool,
    semantic_projection_required: bool,
) -> SelectedBackendHealth {
    let semantic_selected =
        requested_backend == crate::memory::MEMORY_BACKEND_SEMANTIC_MEMORY_PREVIEW;
    let relevant_index = if semantic_selected {
        crate::db::notebook_db::SEMANTIC_MEMORY_INDEX_ID
    } else {
        crate::db::notebook_db::NATIVE_HNSW_INDEX_ID
    };
    let relevant_metadata = embedding_index_metadata
        .iter()
        .find(|metadata| metadata.index_id == relevant_index);
    let mut degradation_markers = Vec::new();
    let mut fallback_reason = None;
    let mut fallback_reason_code = None;
    let mut diagnostic = None;
    let mut last_sync_error = None;

    let mut index_sync_status = if semantic_selected {
        link_status
            .map(|status| {
                last_sync_error = status.last_sync_error.clone();
                if status.failed_links > 0 {
                    "failed"
                } else if status.stale_links > 0 || status.missing_document_links > 0 {
                    "degraded"
                } else if status.synced_links > 0 {
                    "synced"
                } else {
                    "empty"
                }
            })
            .unwrap_or("unknown")
            .to_string()
    } else {
        match relevant_metadata.map(|metadata| metadata.status.as_str()) {
            Some("ready") => "synced",
            Some("stale") => "degraded",
            Some("blocked") => "failed",
            Some(_) => "unknown",
            None => "empty",
        }
        .to_string()
    };

    if semantic_selected && !semantic_memory_available {
        fallback_reason = Some("semantic-memory-flag-off".to_string());
        fallback_reason_code = Some(RetrievalReasonCode::SemanticMemoryFeatureDisabled);
        degradation_markers.push("semantic_memory_feature_disabled".to_string());
        index_sync_status = "failed".to_string();
    }
    if semantic_selected && index_sync_status == "empty" && semantic_projection_required {
        degradation_markers.push("semantic-memory-sync-empty".to_string());
        fallback_reason = Some("semantic-memory projection is required but empty".to_string());
        fallback_reason_code = Some(RetrievalReasonCode::SemanticMemoryLinksMissing);
    } else if semantic_selected
        && semantic_memory_available
        && matches!(index_sync_status.as_str(), "failed" | "degraded")
    {
        degradation_markers.push(format!("semantic-memory-sync-{index_sync_status}"));
        fallback_reason = Some(
            last_sync_error
                .clone()
                .unwrap_or_else(|| format!("semantic-memory projection is {index_sync_status}")),
        );
        fallback_reason_code = Some(RetrievalReasonCode::SemanticMemoryLinksDegraded);
    }

    if let Some(metadata) = relevant_metadata {
        if matches!(metadata.status.as_str(), "stale" | "blocked" | "unknown") {
            degradation_markers.push(format!(
                "embedding-index-{}-{}",
                metadata.index_id, metadata.status
            ));
            let reason = metadata.status_reason.clone().unwrap_or_else(|| {
                format!(
                    "embedding index {} is {}",
                    metadata.index_id, metadata.status
                )
            });
            diagnostic.get_or_insert_with(|| reason.clone());
            if semantic_selected {
                fallback_reason.get_or_insert(reason);
                fallback_reason_code.get_or_insert(match metadata.status.as_str() {
                    "stale" => RetrievalReasonCode::EmbeddingIndexMetadataStale,
                    _ => RetrievalReasonCode::EmbeddingIndexMetadataUnknown,
                });
            }
        }
    }

    let degraded = !degradation_markers.is_empty();
    if diagnostic.is_none() {
        diagnostic = fallback_reason.clone();
    }
    SelectedBackendHealth {
        index_sync_status,
        last_sync_error,
        fallback_reason,
        fallback_reason_code,
        degradation_markers,
        degraded,
        diagnostic,
    }
}

#[tauri::command]
pub async fn memory_backend_status(
    notebook_id: Option<String>,
    state: State<'_, AppState>,
) -> Result<MemoryBackendStatus, GlossError> {
    let active_backend = active_memory_backend(&state)?;
    let (
        requested_backend,
        semantic_memory_feature_enabled,
        semantic_memory_available,
        fallback_allowed,
    ) = {
        let app_db = state
            .app_db
            .lock()
            .map_err(|e| GlossError::Other(e.to_string()))?;
        (
            app_db
                .get_setting("memory_backend")?
                .unwrap_or_else(|| MEMORY_BACKEND_GLOSS_LOCAL.to_string()),
            cfg!(feature = "semantic-memory-backend"),
            features::semantic_memory_preview_active(&app_db)?,
            crate::commands::chat::setting_is_enabled(
                app_db.get_setting("memory_backend_fallback")?,
            ),
        )
    };
    let link_status = if requested_backend == crate::memory::MEMORY_BACKEND_SEMANTIC_MEMORY_PREVIEW
    {
        notebook_id
            .as_deref()
            .map(|id| link_status_for_notebook(&state, id))
            .transpose()?
    } else {
        None
    };
    let embedding_index_metadata = notebook_id
        .as_deref()
        .map(|id| {
            state.with_notebook_db(id, |db| {
                db.list_embedding_index_metadata().map(|rows| {
                    rows.into_iter()
                        .map(|row| EmbeddingIndexStatusView {
                            index_id: row.index_id,
                            provider: row.provider,
                            model: row.model,
                            model_digest: row.model_digest,
                            dimensions: row.dimensions,
                            schema_version: row.schema_version,
                            status: row.status,
                            status_reason: row.status_reason,
                            validated_at: row.validated_at,
                        })
                        .collect::<Vec<_>>()
                })
            })
        })
        .transpose()?
        .unwrap_or_default();
    let semantic_projection_required =
        if requested_backend == crate::memory::MEMORY_BACKEND_SEMANTIC_MEMORY_PREVIEW {
            notebook_id
                .as_deref()
                .map(|id| semantic_projection_required_for_status(&state, id))
                .transpose()?
                .unwrap_or(false)
        } else {
            false
        };

    let health = selected_backend_health(
        &requested_backend,
        link_status.as_ref(),
        &embedding_index_metadata,
        semantic_memory_available,
        semantic_projection_required,
    );

    Ok(MemoryBackendStatus {
        backend_id: requested_backend.clone(),
        default_backend: MEMORY_BACKEND_GLOSS_LOCAL.to_string(),
        active_backend: requested_backend.clone(),
        backend_used: if fallback_allowed
            && requested_backend == crate::memory::MEMORY_BACKEND_SEMANTIC_MEMORY_PREVIEW
            && health.fallback_reason.is_some()
        {
            MEMORY_BACKEND_GLOSS_LOCAL.to_string()
        } else {
            active_backend
        },
        available: true,
        semantic_memory_feature_enabled,
        semantic_memory_available,
        semantic_memory_path: None,
        index_sync_status: health.index_sync_status.clone(),
        sync_status: health.index_sync_status,
        last_sync_at: None,
        last_sync_error: health.last_sync_error,
        last_retrieval_receipt_id: None,
        last_receipt_ref: None,
        fallback_reason: health.fallback_reason.clone(),
        fallback_reason_code: health.fallback_reason_code,
        degradation_markers: health.degradation_markers,
        backend_version_or_digest: None,
        embedding_index_metadata,
        degraded: health.degraded,
        diagnostic: health.diagnostic,
    })
}

#[tauri::command]
pub async fn semantic_memory_link_status(
    notebook_id: String,
    state: State<'_, AppState>,
) -> Result<SemanticMemoryLinkStatus, GlossError> {
    link_status_for_notebook(&state, &notebook_id)
}

#[tauri::command]
pub async fn semantic_memory_reindex_source(
    notebook_id: String,
    source_id: String,
    trace_id: Option<String>,
    state: State<'_, AppState>,
) -> Result<crate::memory::IndexSourceReceipt, GlossError> {
    #[cfg(feature = "semantic-memory-backend")]
    {
        let _inference =
            crate::ingestion::native_gates::acquire(&state.gpu_gate, &state.llm_gate).await?;
        let db_path = state.notebook_db_path(&notebook_id)?;
        let runtime_config = semantic_memory_runtime_config_from_state(&state)?;
        let publication = state.semantic_memory_publication_fence(
            &notebook_id,
            runtime_config.embedding_identity()?,
        )?;
        semantic_memory_adapter::reindex_source(
            &publication,
            &state.data_dir,
            &notebook_id,
            &db_path,
            &source_id,
            trace_id,
            Some(runtime_config),
        )
        .await
    }

    #[cfg(not(feature = "semantic-memory-backend"))]
    {
        let _ = (notebook_id, source_id, trace_id, state);
        Err(GlossError::Config(
            "semantic-memory-backend feature is not enabled".to_string(),
        ))
    }
}

#[tauri::command]
pub async fn semantic_memory_reindex_notebook(
    notebook_id: String,
    state: State<'_, AppState>,
) -> Result<SemanticMemoryBackfillReceipt, GlossError> {
    semantic_memory_backfill_notebook(notebook_id, state).await
}

#[tauri::command]
pub async fn semantic_memory_backfill_notebook(
    notebook_id: String,
    state: State<'_, AppState>,
) -> Result<SemanticMemoryBackfillReceipt, GlossError> {
    #[cfg(not(feature = "semantic-memory-backend"))]
    {
        let _ = (notebook_id, state);
        Err(GlossError::Config(
            "semantic-memory-backend feature is not enabled".to_string(),
        ))
    }

    #[cfg(feature = "semantic-memory-backend")]
    {
        let _inference =
            crate::ingestion::native_gates::acquire(&state.gpu_gate, &state.llm_gate).await?;
        let sources = state.with_notebook_db(&notebook_id, |db| db.list_sources())?;
        let runtime_config = semantic_memory_runtime_config_from_state(&state)?;
        let publication = state.semantic_memory_publication_fence(
            &notebook_id,
            runtime_config.embedding_identity()?,
        )?;
        let db_path = state.notebook_db_path(&notebook_id)?;
        let receipt_id = uuid::Uuid::new_v4().to_string();
        let mut progress = SemanticMemoryBackfillProgress::default();
        let mut chunk_bearing_sources = 0usize;
        let mut total_chunks = 0usize;

        for source in &sources {
            let chunk_count = state.with_notebook_db(&notebook_id, |db| {
                db.get_chunks_for_source(&source.id)
                    .map(|chunks| chunks.len())
            })?;
            total_chunks += chunk_count;
            if chunk_count > 0 {
                chunk_bearing_sources += 1;
            }

            match semantic_memory_adapter::reindex_source_with_options(
                &publication,
                &state.data_dir,
                &notebook_id,
                &db_path,
                &source.id,
                Some(runtime_config.clone()),
                semantic_memory_adapter::ReindexSourceOptions {
                    trace_id: Some(uuid::Uuid::new_v4().to_string()),
                    rebuild_vector_artifacts: false,
                    classify_zero_chunks_as_skip: true,
                },
            )
            .await
            {
                Ok(receipt) => {
                    progress.record_projection(source, &receipt);
                }
                Err(error) => {
                    progress.record_failure(source, error.to_string());
                }
            }
        }

        let vector_artifact_receipt = if runtime_config.turbo_quant_enabled {
            publication.with_notebook(|_| Ok(()))?;
            semantic_memory_adapter::rebuild_vector_artifacts(
                &state.data_dir,
                &notebook_id,
                Some(runtime_config),
            )
            .await?
        } else {
            None
        };
        if let Some(receipt) = vector_artifact_receipt.as_ref() {
            record_vector_artifact_receipt(&publication, &notebook_id, receipt)?;
        }
        let projection_summary = state.with_notebook_db(&notebook_id, |db| {
            let resolved = SourceScope::All.resolve(&sources);
            db.semantic_memory_projection_summary(&notebook_id, &resolved)
        })?;

        Ok(SemanticMemoryBackfillReceipt {
            notebook_id,
            receipt_id,
            total_sources: sources.len(),
            chunk_bearing_sources,
            projected_sources: progress.projected_sources,
            skipped_no_chunks: progress.skipped_no_chunks,
            failed_sources: progress.failed_sources,
            stale_sources: projection_summary.stale_sources,
            total_chunks,
            projected_chunks: progress.projected_chunks,
            errors: progress.errors,
            vector_artifact_receipt,
            projection_summary,
        })
    }
}

#[tauri::command]
pub async fn semantic_memory_rebuild_vector_artifacts(
    notebook_id: String,
    state: State<'_, AppState>,
) -> Result<Option<serde_json::Value>, GlossError> {
    #[cfg(feature = "semantic-memory-turbo-quant")]
    {
        let _inference =
            crate::ingestion::native_gates::acquire(&state.gpu_gate, &state.llm_gate).await?;
        let mut runtime_config = semantic_memory_runtime_config_from_state(&state)?;
        let publication = state.semantic_memory_publication_fence(
            &notebook_id,
            runtime_config.embedding_identity()?,
        )?;
        publication.with_notebook(|_| Ok(()))?;
        runtime_config.turbo_quant_enabled = true;
        let receipt = semantic_memory_adapter::rebuild_vector_artifacts(
            &state.data_dir,
            &notebook_id,
            Some(runtime_config),
        )
        .await?;
        if let Some(receipt_value) = receipt.as_ref() {
            record_vector_artifact_receipt(&publication, &notebook_id, receipt_value)?;
        }
        Ok(receipt)
    }

    #[cfg(not(feature = "semantic-memory-turbo-quant"))]
    {
        let _ = (notebook_id, state);
        Err(GlossError::Config(
            "semantic-memory-turbo-quant feature is not enabled".to_string(),
        ))
    }
}

#[tauri::command]
pub async fn semantic_memory_vector_artifact_status(
    notebook_id: String,
    state: State<'_, AppState>,
) -> Result<VectorArtifactStatus, GlossError> {
    #[cfg(feature = "semantic-memory-backend")]
    let runtime_config = semantic_memory_runtime_config_from_state(&state)?;
    let runtime_turbo_quant_enabled = {
        let app_db = state
            .app_db
            .lock()
            .map_err(|e| GlossError::Other(e.to_string()))?;
        features::turbo_quant_requested(&app_db)?
    };
    let (statuses, source_chunk_counts, latest_probe, embedding_metadata) = state.with_notebook_db(&notebook_id, |db| {
        // One read snapshot binds source counts, projection identity and proof.
        let snapshot = db.conn().unchecked_transaction()?;
        let statuses = db.list_semantic_memory_projection_statuses(&notebook_id)?;
        let mut statement = db.conn().prepare(
            "SELECT c.source_id, COUNT(*) FROM chunks c JOIN sources s ON s.id = c.source_id GROUP BY c.source_id ORDER BY c.source_id"
        )?;
        let source_ids = statement.query_map([], |row| {
            // COUNT(*) is a non-negative i64; rusqlite 0.41 has no usize FromSql.
            let count = usize::try_from(row.get::<_, i64>(1)?).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(1, rusqlite::types::Type::Integer, Box::new(error))
            })?;
            Ok((row.get::<_, String>(0)?, count))
        })?
            .collect::<Result<Vec<_>, _>>()?;
        let latest_probe = latest_retrieval_probe_turbo_proof(db.conn(), &notebook_id)?;
        let metadata = db.embedding_index_metadata(crate::db::notebook_db::SEMANTIC_MEMORY_INDEX_ID)?;
        snapshot.commit()?;
        Ok((statuses, source_ids, latest_probe, metadata))
    })?;
    #[cfg(feature = "semantic-memory-backend")]
    let embedding_current = embedding_metadata.as_ref().is_some_and(|metadata| {
        semantic_memory_adapter::embedding_metadata_matches_config(&runtime_config, metadata)
    });
    #[cfg(not(feature = "semantic-memory-backend"))]
    let embedding_current = {
        let _ = embedding_metadata;
        false
    };
    let mut proof = crate::memory::turbo_quant_proof::projection_artifact_proof(
        &source_chunk_counts,
        &statuses,
        latest_probe.as_ref(),
    );
    if !embedding_current {
        proof.probe_matches = false;
        proof.generation_id = None;
        proof.manifest_digest = None;
        proof.stale_sources = proof.stale_sources.max(source_chunk_counts.len());
    }
    let proven_probe = latest_probe.as_ref().filter(|_| proof.probe_matches);
    Ok(VectorArtifactStatus {
        compiled_turbo_quant: cfg!(feature = "semantic-memory-turbo-quant"),
        runtime_turbo_quant_enabled,
        candidate_backend: proven_probe
            .and_then(|receipt| receipt_string(receipt, "candidate_backend")),
        artifact_generation_id: proof.generation_id,
        vector_artifact_manifest_digest: proof.manifest_digest,
        vector_artifact_missing_count: proof.missing_sources,
        vector_artifact_stale_count: proof.stale_sources,
        exact_rerank: proof.probe_matches,
        exact_rerank_count: proven_probe
            .map(|receipt| receipt_usize(receipt, "exact_rerank_count"))
            .unwrap_or(0),
        last_receipt_id: proven_probe.and_then(|receipt| receipt_string(receipt, "receipt_id")),
        last_error: (!embedding_current)
            .then(|| "Embedding settings or index identity changed; reindex and run a new retrieval probe".to_string())
            .or_else(|| statuses
            .iter()
            .find_map(|status| status.last_error.clone()))
            .or_else(|| {
                (!proof.probe_matches).then(|| {
                    "Current artifacts need a successful retrieval probe for this generation"
                        .to_string()
                })
            }),
    })
}

async fn compare_memory_backends(
    notebook_id: String,
    query: String,
    source_scope: SourceScope,
    limit: Option<usize>,
    state: State<'_, AppState>,
) -> Result<MemoryBackendComparison, GlossError> {
    #[cfg(feature = "semantic-memory-backend")]
    let _inference =
        crate::ingestion::native_gates::acquire(&state.gpu_gate, &state.llm_gate).await?;

    let request = MemorySearchRequest {
        notebook_id: notebook_id.clone(),
        source_scope,
        query,
        limit: limit.unwrap_or(8),
        trace_id: Some(uuid::Uuid::new_v4().to_string()),
        allow_fallback: false,
    };

    let db_path = state.notebook_db_path(&notebook_id)?;
    #[cfg(feature = "semantic-memory-backend")]
    let semantic_runtime_config = semantic_memory_runtime_config_from_state(&state)?;
    let (
        all_sources,
        local_backend_result,
        local_latency_ms,
        semantic_links,
        stored_embedding_metadata,
    ) = {
        let db = crate::db::notebook_db::NotebookDb::connect(&db_path)?;
        let all_sources = db.list_sources()?;
        let local = GlossLocalMemoryBackend::new(notebook_id.clone(), &db, &all_sources);
        let local_started = Instant::now();
        let local_backend_result = local.search(request.clone())?;
        let local_latency_ms = local_started.elapsed().as_millis();
        #[cfg(feature = "semantic-memory-backend")]
        let semantic_links = semantic_memory_adapter::load_links(&db)?;
        #[cfg(not(feature = "semantic-memory-backend"))]
        let semantic_links = Vec::new();
        let stored_embedding_metadata =
            db.embedding_index_metadata(crate::db::notebook_db::SEMANTIC_MEMORY_INDEX_ID)?;
        (
            all_sources,
            local_backend_result,
            local_latency_ms,
            semantic_links,
            stored_embedding_metadata,
        )
    };

    compare_memory_backends_for_notebook(
        &state.data_dir,
        &notebook_id,
        &all_sources,
        request,
        local_backend_result,
        local_latency_ms,
        semantic_links,
        stored_embedding_metadata,
        #[cfg(feature = "semantic-memory-backend")]
        Some(semantic_runtime_config),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::app_db::AppDb;
    use crate::db::notebook_db::NotebookDb;
    use crate::provider_config_store::SecretStore;
    use crate::providers::ModelRegistry;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, AtomicU64};
    use std::sync::Mutex;
    use std::time::Duration;
    use tauri_queue::{QueueConfig, QueueManager};
    use tempfile::TempDir;

    #[cfg(feature = "semantic-memory-backend")]
    #[test]
    fn incomplete_projection_receipts_are_not_successful_completion() {
        let mut receipt = crate::memory::IndexSourceReceipt {
            backend_id: "semantic-memory-preview".into(),
            notebook_id: "notebook-fixture".into(),
            source_id: "source-fixture".into(),
            receipt_id: "receipt-fixture".into(),
            indexed_chunks: 2,
            sync_status: "synced".into(),
            error: None,
            vector_artifact_receipt: None,
        };
        assert!(semantic_memory_projection_receipt_error(&receipt).is_none());
        receipt.sync_status = "skipped_no_chunks".into();
        assert!(semantic_memory_projection_receipt_error(&receipt).is_none());
        for status in ["partial", "failed", "projecting", "unknown"] {
            receipt.sync_status = status.into();
            assert!(
                semantic_memory_projection_receipt_error(&receipt).is_some(),
                "{status}"
            );
        }
        receipt.sync_status = "synced".into();
        receipt.error = Some("fixture projection error".into());
        assert_eq!(
            semantic_memory_projection_receipt_error(&receipt).as_deref(),
            Some("fixture projection error")
        );
    }

    #[cfg(feature = "semantic-memory-backend")]
    #[test]
    fn backfill_accounts_for_partial_failed_and_skipped_receipts() {
        let source = ready_source("source-fixture");
        let mut progress = SemanticMemoryBackfillProgress::default();
        let mut receipt = crate::memory::IndexSourceReceipt {
            backend_id: "semantic-memory-preview".into(),
            notebook_id: "notebook-fixture".into(),
            source_id: source.id.clone(),
            receipt_id: "receipt-fixture".into(),
            indexed_chunks: 2,
            sync_status: "synced".into(),
            error: None,
            vector_artifact_receipt: None,
        };
        progress.record_projection(&source, &receipt);
        receipt.sync_status = "partial".into();
        receipt.indexed_chunks = 1;
        receipt.error = Some("one fixture chunk failed".into());
        progress.record_projection(&source, &receipt);
        receipt.sync_status = "failed".into();
        receipt.indexed_chunks = 0;
        progress.record_projection(&source, &receipt);
        receipt.sync_status = "skipped_no_chunks".into();
        receipt.error = None;
        progress.record_projection(&source, &receipt);
        progress.record_failure(&source, "fixture transport failed".into());

        assert_eq!(progress.projected_sources, 1);
        assert_eq!(progress.skipped_no_chunks, 1);
        assert_eq!(progress.failed_sources, 3);
        assert_eq!(progress.projected_chunks, 3);
        assert_eq!(progress.errors.len(), 3);
        assert!(progress
            .errors
            .iter()
            .all(|error| error.source_id == source.id));
        assert_eq!(progress.errors[0].error, "one fixture chunk failed");
    }

    #[cfg(feature = "semantic-memory-backend")]
    #[test]
    fn source_projection_download_consent_matches_native_exact_authority() {
        let dir = tempfile::tempdir().unwrap();
        let db = AppDb::open(&dir.path().join("app.db")).unwrap();
        db.set_setting("semantic_memory_embedding_provider", "native")
            .unwrap();
        for value in ["true", "false", "yes", "1", "TRUE"] {
            db.set_setting(features::FASTEMBED_DOWNLOAD_CONSENT, value)
                .unwrap();
            let native =
                crate::ingestion::embedding_contract::NativeEmbeddingConfig::read(&db).unwrap();
            let projection = semantic_memory_runtime_config_from_app_db(&db).unwrap();
            assert_eq!(native.download_consent, value == "true");
            assert_eq!(
                projection.fastembed_download_consent,
                native.download_consent
            );
        }
    }

    fn build_state() -> (TempDir, AppState, String) {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("data");
        std::fs::create_dir_all(data_dir.join("notebooks")).unwrap();

        let app_db = AppDb::open(&data_dir.join("gloss.db")).unwrap();
        let secret_store = SecretStore::new(&data_dir).unwrap();
        let model_registry = ModelRegistry::new(&app_db, &secret_store).unwrap();

        let notebook_id = "nb1".to_string();
        let notebook_dir = data_dir.join("notebooks").join(&notebook_id);
        std::fs::create_dir_all(notebook_dir.join("sources")).unwrap();
        std::fs::create_dir_all(notebook_dir.join("embeddings")).unwrap();
        std::fs::create_dir_all(notebook_dir.join("audio")).unwrap();
        std::fs::create_dir_all(notebook_dir.join("exports")).unwrap();

        app_db
            .create_notebook(&notebook_id, "Notebook", &notebook_dir.to_string_lossy())
            .unwrap();
        NotebookDb::open(&notebook_dir.join("notebook.db")).unwrap();

        let state = AppState {
            app_db: Mutex::new(app_db),
            secret_store,
            notebook_pools: crate::db::notebook_pool::NotebookDbPools::new(&data_dir),
            model_registry: Mutex::new(model_registry),
            data_dir,
            embedder: std::sync::RwLock::new(None),
            query_embed_cache: Mutex::new(crate::state::QueryEmbedCache::default()),
            query_embed_cache_model: Mutex::new(None),
            hnsw_indices: Mutex::new(HashMap::new()),
            hnsw_index_dims: Mutex::new(HashMap::new()),
            summary_paused: AtomicBool::new(true),
            ingestion_active: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            llm_gate: tokio::sync::Semaphore::new(1),
            gpu_gate: tokio::sync::Semaphore::new(1),
            gate_owners: Mutex::new(HashMap::new()),
            active_chat_attempts: Mutex::new(HashMap::new()),
            active_studio_attempts: Mutex::new(HashMap::new()),
            active_notebook_id: Mutex::new(Some(notebook_id.clone())),
            active_epoch: AtomicU64::new(1),
            chat_grace_until: Mutex::new(0),
            last_user_activity: Mutex::new(0),
            chat_stream_events: Mutex::new(crate::chat_limits::ReplayBuffer::default()),
            chat_stream_next_seq: AtomicU64::new(1),
        };

        (dir, state, notebook_id)
    }

    #[test]
    fn link_status_handles_an_empty_notebook_without_null_counts() {
        let (_dir, state, notebook_id) = build_state();
        let status = link_status_for_notebook(&state, &notebook_id).unwrap();
        assert_eq!(status.notebook_id, notebook_id);
        assert_eq!(status.total_links, 0);
        assert_eq!(status.synced_links, 0);
        assert_eq!(status.stale_links, 0);
        assert_eq!(status.failed_links, 0);
        assert_eq!(status.missing_document_links, 0);
        assert_eq!(status.degraded_links, 0);
        assert_eq!(status.reason_codes, vec!["semantic_memory_links_missing"]);
        assert!(status.last_sync_error.is_none());
    }

    #[test]
    fn link_status_preserves_populated_counts_and_failure_evidence() {
        let (_dir, state, notebook_id) = build_state();
        state
            .with_notebook_db_write(&notebook_id, |db| {
                db.conn().execute(
                    "INSERT INTO semantic_memory_links
                     (chunk_id, notebook_id, source_id, content_digest, backend_version,
                      sm_document_id, sync_status, sync_error, synced_at) VALUES
                     ('healthy', ?1, 'source', 'digest1', 'test', 'doc1', 'synced', NULL, '2026-09-05T00:00:00Z'),
                     ('stale', ?1, 'source', 'digest2', 'test', 'doc2', 'stale', NULL, '2026-09-05T00:00:00Z'),
                     ('failed', ?1, 'source', 'digest3', 'test', 'doc3', 'failed', 'retained error', '2026-09-05T00:00:01Z'),
                     ('missing', ?1, 'source', 'digest4', 'test', NULL, 'pending', NULL, '2026-09-05T00:00:00Z');",
                    rusqlite::params![notebook_id],
                )?;
                Ok(())
            })
            .unwrap();
        let status = link_status_for_notebook(&state, &notebook_id).unwrap();
        assert_eq!(status.total_links, 4);
        assert_eq!(status.synced_links, 1);
        assert_eq!(status.stale_links, 1);
        assert_eq!(status.failed_links, 1);
        assert_eq!(status.missing_document_links, 1);
        assert_eq!(status.degraded_links, 3);
        assert_eq!(status.reason_codes, vec!["semantic_memory_links_degraded"]);
        assert_eq!(status.last_sync_error.as_deref(), Some("retained error"));
    }

    #[test]
    fn selected_local_backend_ignores_inactive_semantic_failures() {
        let link_status = SemanticMemoryLinkStatus {
            notebook_id: "nb1".into(),
            total_links: 4,
            synced_links: 1,
            stale_links: 1,
            failed_links: 1,
            missing_document_links: 1,
            degraded_links: 3,
            reason_codes: vec!["semantic_memory_links_degraded".into()],
            last_sync_error: Some("inactive semantic failure".into()),
        };
        let metadata = vec![
            EmbeddingIndexStatusView {
                index_id: crate::db::notebook_db::NATIVE_HNSW_INDEX_ID.into(),
                provider: "ollama".into(),
                model: "nomic-embed-text:latest".into(),
                model_digest: Some("native-ready".into()),
                dimensions: Some(768),
                schema_version: 1,
                status: "ready".into(),
                status_reason: None,
                validated_at: None,
            },
            EmbeddingIndexStatusView {
                index_id: crate::db::notebook_db::SEMANTIC_MEMORY_INDEX_ID.into(),
                provider: "ollama".into(),
                model: "nomic-embed-text:latest".into(),
                model_digest: Some("semantic-stale".into()),
                dimensions: Some(768),
                schema_version: 1,
                status: "stale".into(),
                status_reason: Some("inactive semantic projection is stale".into()),
                validated_at: None,
            },
        ];

        let health = selected_backend_health(
            MEMORY_BACKEND_GLOSS_LOCAL,
            Some(&link_status),
            &metadata,
            true,
            false,
        );
        assert_eq!(health.index_sync_status, "synced");
        assert!(!health.degraded);
        assert!(health.fallback_reason.is_none());
        assert!(health.degradation_markers.is_empty());
    }

    #[test]
    fn selected_semantic_backend_reports_required_empty_projection_as_degraded() {
        let link_status = SemanticMemoryLinkStatus {
            notebook_id: "nb1".into(),
            total_links: 0,
            synced_links: 0,
            stale_links: 0,
            failed_links: 0,
            missing_document_links: 0,
            degraded_links: 0,
            reason_codes: vec!["semantic_memory_links_missing".into()],
            last_sync_error: None,
        };

        let health = selected_backend_health(
            crate::memory::MEMORY_BACKEND_SEMANTIC_MEMORY_PREVIEW,
            Some(&link_status),
            &[],
            true,
            true,
        );

        assert_eq!(health.index_sync_status, "empty");
        assert!(health.degraded);
        assert_eq!(
            health.fallback_reason_code,
            Some(RetrievalReasonCode::SemanticMemoryLinksMissing)
        );
        assert_eq!(
            health.degradation_markers,
            vec!["semantic-memory-sync-empty"]
        );
    }

    #[test]
    fn source_bearing_notebook_requires_projection_when_links_are_missing() {
        let (_dir, state, notebook_id) = build_state();
        let source = ready_source("semantic-missing");
        state
            .with_notebook_db_write(&notebook_id, |db| {
                db.insert_source(&source)?;
                db.insert_chunks(&[Chunk {
                    id: "semantic-missing-c0".into(),
                    source_id: source.id.clone(),
                    chunk_index: 0,
                    content: "projection required".into(),
                    token_count: Some(2),
                    start_offset: Some(0),
                    end_offset: Some(19),
                    metadata: None,
                    embedding_id: None,
                    embedding_model: None,
                }])
            })
            .unwrap();

        assert!(semantic_projection_required_for_status(&state, &notebook_id).unwrap());
    }

    #[cfg(feature = "semantic-memory-turbo-quant")]
    #[test]
    fn turbo_quant_effective_requires_selection_artifacts_and_exact_rerank_proof() {
        let proven = VectorArtifactStatus {
            compiled_turbo_quant: true,
            runtime_turbo_quant_enabled: true,
            candidate_backend: Some(crate::memory::turbo_quant_proof::TURBO_QUANT_BACKEND.into()),
            artifact_generation_id: Some("generation".into()),
            vector_artifact_manifest_digest: Some("manifest".into()),
            vector_artifact_missing_count: 0,
            vector_artifact_stale_count: 0,
            exact_rerank: true,
            exact_rerank_count: 3,
            last_receipt_id: Some("receipt".into()),
            last_error: None,
        };
        assert!(proven.turbo_quant_effective());

        let mut legacy_backend = proven.clone();
        legacy_backend.candidate_backend = Some("turbo_quant_sidecar".into());
        assert!(!legacy_backend.turbo_quant_effective());

        let mut only_compiled = proven.clone();
        only_compiled.runtime_turbo_quant_enabled = false;
        assert!(!only_compiled.turbo_quant_effective());

        let mut stale = proven.clone();
        stale.vector_artifact_stale_count = 1;
        assert!(!stale.turbo_quant_effective());

        let mut no_rerank = proven;
        no_rerank.exact_rerank_count = 0;
        assert!(!no_rerank.turbo_quant_effective());
    }

    fn build_queue(dir: &TempDir) -> Arc<QueueManager> {
        Arc::new(
            QueueManager::new(
                QueueConfig::builder()
                    .with_db_path(dir.path().join("queue.db"))
                    .with_poll_interval(Duration::from_secs(1))
                    .build(),
            )
            .unwrap(),
        )
    }

    fn ready_source(id: &str) -> Source {
        Source {
            id: id.to_string(),
            source_type: "text".to_string(),
            title: format!("Source {id}"),
            original_filename: None,
            file_hash: None,
            url: None,
            file_path: None,
            content_text: Some("content".to_string()),
            word_count: Some(1),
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

    #[test]
    fn retry_claim_is_atomic_and_duplicate_requests_observe_in_flight_state() {
        let (_dir, state, notebook_id) = build_state();
        let mut source = ready_source("retry-source");
        source.status = "error".into();
        source.error_message = Some("failed import".into());
        state
            .with_notebook_db_write(&notebook_id, |db| db.insert_source(&source))
            .unwrap();

        let first = claim_source_retry(&state, &notebook_id, &source.id).unwrap();
        assert!(matches!(
            first,
            RetrySourceClaim::Claimed {
                ref source_type,
                ..
            } if source_type == "text"
        ));
        let second = claim_source_retry(&state, &notebook_id, &source.id).unwrap();
        assert_eq!(second, RetrySourceClaim::AlreadyRunning);
        let persisted = state
            .with_notebook_db(&notebook_id, |db| db.get_source(&source.id))
            .unwrap();
        assert_eq!(persisted.status, "pending");
        assert!(persisted.error_message.is_none());
    }

    #[test]
    fn source_retry_repairs_stale_native_projection_for_embedding_failure() {
        let (_dir, state, notebook_id) = build_state();
        let mut source = ready_source("retry-stale-dense");
        source.status = "error".into();
        source.error_message = Some("Embedding error: model changed".into());
        state
            .with_notebook_db_write(&notebook_id, |db| {
                db.insert_source(&source)?;
                db.insert_chunks(&[Chunk {
                    id: "retry-stale-dense-c0".into(),
                    source_id: source.id.clone(),
                    chunk_index: 0,
                    content: "recover this chunk".into(),
                    token_count: Some(3),
                    start_offset: Some(0),
                    end_offset: Some(18),
                    metadata: None,
                    embedding_id: None,
                    embedding_model: None,
                }])?;
                db.update_source_index_status(
                    &source.id,
                    Some("indexed"),
                    Some("blocked"),
                    source.error_message.as_deref(),
                )?;
                let mut metadata = crate::db::notebook_db::EmbeddingIndexMetadata::ready(
                    crate::db::notebook_db::NATIVE_HNSW_INDEX_ID,
                    "ollama",
                    "nomic-embed-text:latest",
                    Some("fixture-digest".into()),
                    768,
                );
                metadata.status = "stale".into();
                db.upsert_embedding_index_metadata(&metadata)
            })
            .unwrap();

        assert!(source_retry_needs_native_dense_rebuild(&state, &notebook_id, &source.id).unwrap());

        state
            .with_notebook_db_write(&notebook_id, |db| {
                db.mark_embedding_index_status(
                    crate::db::notebook_db::NATIVE_HNSW_INDEX_ID,
                    crate::db::notebook_db::EmbeddingIndexMetadataStatus::Ready,
                    Some("fixture ready"),
                )
            })
            .unwrap();
        assert!(
            !source_retry_needs_native_dense_rebuild(&state, &notebook_id, &source.id).unwrap()
        );
    }

    #[test]
    fn summary_config_rejects_non_ollama_default_model() {
        let (_dir, state, _notebook_id) = build_state();
        let app_db = state.app_db.lock().unwrap();
        app_db.set_setting("default_model", "gpt-4o-mini").unwrap();
        app_db.set_setting("default_provider", "openai").unwrap();
        app_db
            .update_provider("openai", true, Some("https://api.openai.com/v1"))
            .unwrap();
        app_db
            .replace_models(
                "openai",
                &[ModelRecord {
                    id: "gpt-4o-mini".to_string(),
                    provider_id: "openai".to_string(),
                    display_name: "GPT-4o mini".to_string(),
                    parameter_size: None,
                    context_window: None,
                    capabilities: Some("chat".to_string()),
                    available: true,
                    stale: false,
                    last_error: None,
                }],
            )
            .unwrap();

        let error =
            resolve_background_job_config_from_db(&app_db, BackgroundJobKind::Summary).unwrap_err();
        assert!(error.contains("requires an Ollama model"));
    }

    #[test]
    fn vision_config_rejects_non_vision_model() {
        let (_dir, state, _notebook_id) = build_state();
        let app_db = state.app_db.lock().unwrap();
        app_db.set_setting("default_model", "llama3:8b").unwrap();
        app_db.set_setting("default_provider", "ollama").unwrap();
        app_db
            .replace_models(
                "ollama",
                &[ModelRecord {
                    id: "llama3:8b".to_string(),
                    provider_id: "ollama".to_string(),
                    display_name: "Llama 3 8B".to_string(),
                    parameter_size: None,
                    context_window: None,
                    capabilities: Some("chat".to_string()),
                    available: true,
                    stale: false,
                    last_error: None,
                }],
            )
            .unwrap();

        let error =
            resolve_background_job_config_from_db(&app_db, BackgroundJobKind::Vision).unwrap_err();
        assert!(error.contains("vision-capable"));
    }

    #[test]
    fn explicit_summary_request_preserves_manual_mode_and_payload_authority() {
        let (dir, state, notebook_id) = build_state();
        state
            .with_notebook_db_write(&notebook_id, |db| {
                db.insert_source(&ready_source("manual-source"))
            })
            .unwrap();
        {
            let db = state.app_db.lock().unwrap();
            db.set_settings_atomically(&[
                ("summary_mode", SUMMARY_MODE_MANUAL),
                ("default_provider", "ollama"),
                ("default_model", "fixture"),
            ])
            .unwrap();
            db.replace_models(
                "ollama",
                &[ModelRecord {
                    id: "fixture".into(),
                    provider_id: "ollama".into(),
                    display_name: "Fixture".into(),
                    parameter_size: None,
                    context_window: None,
                    capabilities: Some("chat".into()),
                    available: true,
                    stale: false,
                    last_error: None,
                }],
            )
            .unwrap();
        }
        let queue = build_queue(&dir);
        assert_eq!(
            auto_queue_notebook_summaries(&state, &queue, &notebook_id).queued,
            0
        );
        assert!(queue.list_jobs().unwrap().is_empty());
        assert_eq!(
            queue_notebook_summaries(&state, &queue, &notebook_id, true).queued,
            1
        );
        let rows = queue.list_jobs_with_data().unwrap();
        let job: GlossJob = serde_json::from_str(&rows[0].2).unwrap();
        assert!(matches!(
            job,
            GlossJob::SummarizeSource {
                explicit_requested: true,
                ..
            }
        ));
        assert_eq!(
            state
                .app_db
                .lock()
                .unwrap()
                .get_setting("summary_mode")
                .unwrap()
                .as_deref(),
            Some(SUMMARY_MODE_MANUAL)
        );
        assert!(state.summary_paused.load(Ordering::SeqCst));
    }

    #[test]
    fn auto_queue_reports_zero_when_background_config_is_invalid() {
        let (dir, state, notebook_id) = build_state();
        state
            .with_notebook_db_write(&notebook_id, |db| db.insert_source(&ready_source("s1")))
            .unwrap();

        {
            let app_db = state.app_db.lock().unwrap();
            app_db
                .set_setting("summary_mode", SUMMARY_MODE_AUTO)
                .unwrap();
            app_db.set_setting("default_model", "gpt-4o-mini").unwrap();
            app_db.set_setting("default_provider", "openai").unwrap();
            app_db
                .update_provider("openai", true, Some("https://api.openai.com/v1"))
                .unwrap();
            app_db
                .replace_models(
                    "openai",
                    &[ModelRecord {
                        id: "gpt-4o-mini".to_string(),
                        provider_id: "openai".to_string(),
                        display_name: "GPT-4o mini".to_string(),
                        parameter_size: None,
                        context_window: None,
                        capabilities: Some("chat".to_string()),
                        available: true,
                        stale: false,
                        last_error: None,
                    }],
                )
                .unwrap();
        }

        let queue = build_queue(&dir);
        let result = auto_queue_notebook_summaries(&state, &queue, &notebook_id);
        let stats = queue.count_by_status().unwrap();

        assert_eq!(result.queued, 0);
        assert!(!result.diagnostics.is_empty());
        assert_eq!(stats.pending, 0);
        assert_eq!(stats.processing, 0);
    }

    #[test]
    fn folder_import_counts_ingestion_errors() {
        let mut counts = IngestionTerminalCounts::default();
        counts.record(IngestionTerminalState::Error);
        counts.record(IngestionTerminalState::Error);
        counts.record(IngestionTerminalState::Ready);

        assert_eq!(counts.ready, 1);
        assert_eq!(counts.failed, 2);
    }

    #[test]
    fn batch_receipt_matches_source_terminal_state() {
        let mut counts = IngestionTerminalCounts::default();
        for state in [
            IngestionTerminalState::Ready,
            IngestionTerminalState::Error,
            IngestionTerminalState::SkippedUnsupported,
            IngestionTerminalState::DeletedDuringIngestion,
        ] {
            counts.record(state);
        }

        assert_eq!(
            counts,
            IngestionTerminalCounts {
                ready: 1,
                failed: 1,
                skipped_unsupported: 1,
                cancelled_superseded: 1,
            }
        );
    }

    #[test]
    fn import_batch_timing_receipt_records_throughput() {
        let receipt = import_batch_performance_receipt(ImportBatchPerformanceInput {
            elapsed_ms: 2_000,
            scan_ms: 100,
            source_create_ms: 300,
            ingestion_ms: 1_500,
            index_save_ms: 100,
            found: 10,
            created: 8,
            ingested_ready: 6,
        });

        assert_eq!(receipt.schema, "ImportBatchPerformanceReceiptV1");
        assert_eq!(receipt.elapsed_ms, 2_000);
        assert_eq!(receipt.scan_ms, 100);
        assert_eq!(receipt.source_create_ms, 300);
        assert_eq!(receipt.ingestion_ms, 1_500);
        assert_eq!(receipt.index_save_ms, 100);
        assert_eq!(receipt.found_per_second, 5.0);
        assert_eq!(receipt.created_per_second, 4.0);
        assert_eq!(receipt.ingested_ready_per_second, 3.0);
    }

    #[test]
    fn failed_import_quarantine_receipt_shape_is_stable() {
        let receipt = FailedImportQuarantineReceipt {
            schema: "FailedImportQuarantineReceiptV1",
            receipt_id: "r1".to_string(),
            notebook_id: "nb1".to_string(),
            action: "quarantine".to_string(),
            failed_sources_before: 2,
            affected_sources: 2,
            quarantined_sources: 2,
            deleted_sources: 0,
            cancelled_queue_jobs: 1,
            recorded_utc: "2026-05-26T00:00:00Z".to_string(),
        };

        assert_eq!(receipt.schema, "FailedImportQuarantineReceiptV1");
        assert_eq!(receipt.action, "quarantine");
        assert_eq!(receipt.quarantined_sources, 2);
        assert_eq!(receipt.cancelled_queue_jobs, 1);
    }

    #[test]
    fn failed_import_quarantine_updates_source_selection_and_lifecycle() {
        let (_dir, state, notebook_id) = build_state();
        let mut failed = ready_source("failed");
        failed.status = "error".to_string();
        failed.error_message = Some("strict boundary failed".to_string());
        state
            .with_notebook_db_write(&notebook_id, |db| db.insert_source(&failed))
            .unwrap();

        let failed_ids = failed_import_source_ids(&state, &notebook_id).unwrap();
        assert_eq!(failed_ids, vec!["failed".to_string()]);
        let quarantined = quarantine_failed_import_source_rows(&state, &notebook_id).unwrap();
        assert_eq!(quarantined, 1);

        let source = state
            .with_notebook_db(&notebook_id, |db| db.get_source("failed"))
            .unwrap();
        assert_eq!(source.status, "error");
        assert!(!source.selected);
        assert_eq!(
            source.processing_state.unwrap().lifecycle_status,
            "quarantined_failed_import"
        );
    }

    #[test]
    fn url_import_requires_consent_and_public_http_boundary() {
        let no_consent = canonical_url_for_fetch("https://example.com/article", false).unwrap_err();
        assert!(no_consent
            .to_string()
            .contains("explicit per-import network consent"));

        let embedded_secret =
            canonical_url_for_fetch("https://user:pass@example.com/article", true).unwrap_err();
        assert!(embedded_secret.to_string().contains("embedded credentials"));

        let localhost = canonical_url_for_fetch("http://localhost:8080/article", true).unwrap_err();
        assert!(localhost.to_string().contains("localhost"));

        let private_ip = canonical_url_for_fetch("http://192.168.1.5/article", true).unwrap_err();
        assert!(private_ip.to_string().contains("private"));

        let parsed = canonical_url_for_fetch("https://example.com/article#frag", true).unwrap();
        assert_eq!(parsed.as_str(), "https://example.com/article");
    }

    #[test]
    fn url_import_extracts_bounded_readable_html_text() {
        let html = r#"
            <html>
              <head><title>Alpha &amp; Beta</title><style>.x{display:none}</style></head>
              <body><h1>Visible title</h1><script>secret()</script><p>Gamma&nbsp;text</p></body>
            </html>
        "#;
        let text = html_to_readable_text(html);
        assert_eq!(html_title(html).as_deref(), Some("Alpha & Beta"));
        assert!(text.contains("Visible title"));
        assert!(text.contains("Gamma text"));
        assert!(!text.contains("secret"));
        assert!(content_type_is_textual("text/html; charset=utf-8"));
        assert!(!content_type_is_textual("image/png"));
    }

    #[test]
    fn youtube_transcript_parses_strict_url_and_caption_track() {
        let (watch, video_id) =
            canonical_youtube_watch_url("https://youtu.be/abcDEF123_4?t=9", true).unwrap();
        assert_eq!(video_id, "abcDEF123_4");
        assert_eq!(
            watch.as_str(),
            "https://www.youtube.com/watch?v=abcDEF123_4"
        );

        let invalid_host =
            canonical_youtube_watch_url("https://example.com/watch?v=abcDEF123_4", true)
                .unwrap_err();
        assert!(invalid_host.to_string().contains("only accepts"));

        let html = r#"
          <html><head><title>Clip &amp; Notes</title></head><body>
          <script>
          var ytInitialPlayerResponse = {"captions":{"playerCaptionsTracklistRenderer":{"captionTracks":[
            {"baseUrl":"https://www.youtube.com/api/timedtext?v=abcDEF123_4&lang=es","languageCode":"es"},
            {"baseUrl":"https://www.youtube.com/api/timedtext?v=abcDEF123_4&lang=en","languageCode":"en"}
          ]}}};
          </script></body></html>
        "#;
        let (base_url, language) = youtube_caption_base_url(html, "en").unwrap();
        assert_eq!(language, "en");
        assert!(base_url.contains("lang=en"));
        assert_eq!(html_title(html).as_deref(), Some("Clip & Notes"));
    }

    #[test]
    fn youtube_transcript_json3_formats_timestamped_text_and_spans() {
        let raw = r#"{
          "events": [
            {"tStartMs": 12000, "dDurationMs": 2100, "segs": [{"utf8": "Hello "}, {"utf8": "world"}]},
            {"tStartMs": 65000, "dDurationMs": 1000, "segs": [{"utf8": "Second &amp; line"}]},
            {"tStartMs": 90000, "dDurationMs": 1000}
          ]
        }"#;
        let segments = json3_transcript_segments(raw).unwrap();
        assert_eq!(segments.len(), 2);
        let (text, spans) = transcript_text_and_spans("Example", "en", &segments).unwrap();
        assert!(text.contains("[00:12] Hello world"));
        assert!(text.contains("[01:05] Second & line"));
        assert_eq!(spans[0].start_ms, 12000);
        assert_eq!(spans[0].end_ms, 14100);
    }

    #[test]
    fn add_source_files_uses_bounded_ingestion_scheduler() {
        let source = include_str!("mod.rs");
        assert!(source.contains("let mut ingestion_sources = Vec::new();"));
        assert!(source.contains("for src in ingestion_sources"));
    }
}

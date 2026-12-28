//! Read routes for the Tailscale web bridge.
//!
//! Handlers go through the same SQLite files the desktop app uses. API keys
//! are never returned.

use crate::db::app_db::AppDb;
use crate::db::notebook_db::NotebookDb;
use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use serde_json::json;
use std::path::PathBuf;

#[derive(Clone)]
pub struct GlossData {
    pub data_dir: PathBuf,
}

fn db_error(context: &str, err: impl std::fmt::Display) -> Response {
    tracing::warn!("gloss-bridge: {context}: {err}");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({ "error": "database error" })),
    )
        .into_response()
}

fn open_app(data: &GlossData) -> Result<AppDb, String> {
    AppDb::open(&data.data_dir.join("gloss.db")).map_err(|e| e.to_string())
}

fn open_notebook(data: &GlossData, notebook_id: &str) -> Result<NotebookDb, String> {
    let app = open_app(data)?;
    let notebook = app.get_notebook(notebook_id).map_err(|e| e.to_string())?;
    NotebookDb::open(&PathBuf::from(notebook.directory).join("notebook.db"))
        .map_err(|e| e.to_string())
}

fn notebook_for_phone(mut notebook: crate::db::app_db::Notebook) -> crate::db::app_db::Notebook {
    notebook.directory.clear();
    notebook
}

fn source_for_phone(mut source: crate::db::notebook_db::Source) -> crate::db::notebook_db::Source {
    source.file_path = None;
    source
}

async fn list_notebooks(State(data): State<GlossData>) -> Response {
    match open_app(&data).and_then(|db| db.list_notebooks().map_err(|e| e.to_string())) {
        Ok(v) => Json(v.into_iter().map(notebook_for_phone).collect::<Vec<_>>()).into_response(),
        Err(e) => db_error("list_notebooks", e),
    }
}

async fn list_sources(State(data): State<GlossData>, Path(notebook_id): Path<String>) -> Response {
    match open_notebook(&data, &notebook_id)
        .and_then(|db| db.list_sources().map_err(|e| e.to_string()))
    {
        Ok(v) => Json(v.into_iter().map(source_for_phone).collect::<Vec<_>>()).into_response(),
        Err(e) => db_error("list_sources", e),
    }
}

async fn source_content(
    State(data): State<GlossData>,
    Path((notebook_id, source_id)): Path<(String, String)>,
) -> Response {
    match open_notebook(&data, &notebook_id)
        .and_then(|db| db.get_source(&source_id).map_err(|e| e.to_string()))
    {
        Ok(source) => Json(json!({
            "content_text": source.content_text,
            "word_count": source.word_count,
        }))
        .into_response(),
        Err(e) => db_error("source_content", e),
    }
}

async fn list_conversations(
    State(data): State<GlossData>,
    Path(notebook_id): Path<String>,
) -> Response {
    match open_notebook(&data, &notebook_id)
        .and_then(|db| db.list_conversations().map_err(|e| e.to_string()))
    {
        Ok(v) => Json(v).into_response(),
        Err(e) => db_error("list_conversations", e),
    }
}

async fn list_messages(
    State(data): State<GlossData>,
    Path((notebook_id, conversation_id)): Path<(String, String)>,
) -> Response {
    match open_notebook(&data, &notebook_id).and_then(|db| {
        db.load_messages(&conversation_id)
            .map_err(|e| e.to_string())
    }) {
        Ok(v) => Json(v).into_response(),
        Err(e) => db_error("list_messages", e),
    }
}

async fn list_notes(State(data): State<GlossData>, Path(notebook_id): Path<String>) -> Response {
    match open_notebook(&data, &notebook_id)
        .and_then(|db| db.list_notes().map_err(|e| e.to_string()))
    {
        Ok(v) => Json(v).into_response(),
        Err(e) => db_error("list_notes", e),
    }
}

async fn list_providers(State(data): State<GlossData>) -> Response {
    match open_app(&data).and_then(|db| db.list_providers().map_err(|e| e.to_string())) {
        Ok(mut providers) => {
            for provider in &mut providers {
                provider.has_api_key = false;
            }
            Json(providers).into_response()
        }
        Err(e) => db_error("list_providers", e),
    }
}

pub fn read_routes() -> Router<GlossData> {
    Router::new()
        .route("/api/notebooks", get(list_notebooks))
        .route("/api/sources/{notebookId}", get(list_sources))
        .route(
            "/api/source-content/{notebookId}/{sourceId}",
            get(source_content),
        )
        .route("/api/conversations/{notebookId}", get(list_conversations))
        .route(
            "/api/messages/{notebookId}/{conversationId}",
            get(list_messages),
        )
        .route("/api/notes/{notebookId}", get(list_notes))
        .route("/api/providers", get(list_providers))
}

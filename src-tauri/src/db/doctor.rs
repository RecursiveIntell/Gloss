use crate::db::app_db::AppDb;
use crate::db::notebook_db::NotebookDb;
use crate::error::GlossError;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DbDoctorSeverity {
    Info,
    Warning,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DbDoctorFinding {
    pub notebook_id: String,
    pub code: String,
    pub severity: DbDoctorSeverity,
    pub count: usize,
    pub repaired: bool,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DbDoctorNotebookReport {
    pub notebook_id: String,
    pub notebook_db_present: bool,
    pub source_count_recorded: i32,
    pub source_count_actual: Option<i32>,
    pub orphan_source_processing_state_rows: usize,
    pub orphan_projection_status_rows: usize,
    pub orphan_semantic_memory_link_rows: usize,
    pub failed_import_sources: usize,
    pub quarantined_failed_import_sources: usize,
    pub receipt_id: Option<String>,
    pub supersedes_receipt_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DbDoctorReceipt {
    pub schema: String,
    pub receipt_id: String,
    pub repair: bool,
    pub recorded_utc: String,
    pub notebooks_checked: usize,
    pub findings: Vec<DbDoctorFinding>,
    pub notebook_reports: Vec<DbDoctorNotebookReport>,
    pub repaired_source_count_mismatches: usize,
    pub repaired_orphan_rows: usize,
    pub failed_import_sources: usize,
    pub quarantined_failed_import_sources: usize,
    pub queue_jobs_checked: usize,
    pub stale_queue_jobs: usize,
    pub repaired_stale_queue_jobs: usize,
}

pub fn run_db_doctor(app_db: &AppDb, repair: bool) -> Result<DbDoctorReceipt, GlossError> {
    let receipt_id = uuid::Uuid::new_v4().to_string();
    let recorded_utc = crate::time_compat::now_rfc3339();
    let notebooks = app_db.list_notebooks()?;
    let mut findings = Vec::new();
    let mut notebook_reports = Vec::new();
    let mut repaired_source_count_mismatches = 0usize;
    let mut repaired_orphan_rows = 0usize;
    let mut failed_import_sources = 0usize;
    let mut quarantined_failed_import_sources = 0usize;

    for notebook in &notebooks {
        let notebook_db_path = PathBuf::from(&notebook.directory).join("notebook.db");
        if !notebook_db_path.exists() {
            let quarantine = PathBuf::from(&notebook.directory)
                .parent()
                .map(|parent| parent.join(format!(".deleted-{}", notebook.id)));
            let recovery = quarantine.filter(|path| path.join("notebook/notebook.db").is_file());
            findings.push(DbDoctorFinding {
                notebook_id: notebook.id.clone(),
                code: if recovery.is_some() { "interrupted_notebook_delete" } else { "missing_notebook_db" }.to_string(),
                severity: DbDoctorSeverity::Error,
                count: 1,
                repaired: false,
                detail: recovery.map_or_else(
                    || "Notebook registry entry points at a missing notebook.db; automatic repair is not safe.".to_string(),
                    |path| format!("Notebook deletion was interrupted; canonical data and intent are retained at {}. Registry still owns {}. Restore its notebook subdirectory to {} before retrying; diagnosis made no changes.", path.display(), notebook.id, notebook.directory)
                ),
            });
            notebook_reports.push(DbDoctorNotebookReport {
                notebook_id: notebook.id.clone(),
                notebook_db_present: false,
                source_count_recorded: notebook.source_count,
                source_count_actual: None,
                orphan_source_processing_state_rows: 0,
                orphan_projection_status_rows: 0,
                orphan_semantic_memory_link_rows: 0,
                failed_import_sources: 0,
                quarantined_failed_import_sources: 0,
                receipt_id: None,
                supersedes_receipt_id: None,
            });
            continue;
        }

        let notebook_db = if repair {
            NotebookDb::open(&notebook_db_path)
        } else {
            NotebookDb::open_read_only(&notebook_db_path)
        };
        let notebook_db = match notebook_db {
            Ok(db) => db,
            Err(error) => {
                findings.push(DbDoctorFinding {
                    notebook_id: notebook.id.clone(),
                    code: "notebook_inspection_failed".into(),
                    severity: DbDoctorSeverity::Error,
                    count: 1,
                    repaired: false,
                    detail: format!(
                        "Notebook could not be inspected: {error}; no automatic recovery attempted."
                    ),
                });
                notebook_reports.push(uninspected_report(&notebook.id, notebook.source_count));
                continue;
            }
        };
        // Legacy/partial schemas are findings, never an invitation to migrate
        // from check mode. Avoid interpreting unavailable checks as healthy.
        if !repair {
            let required = [
                ("sources", &["id", "status", "selected"][..]),
                ("chunks", &["id"][..]),
                ("source_processing_state", &["source_id"][..]),
                ("semantic_memory_projection_status", &["source_id"][..]),
                (
                    "semantic_memory_links",
                    &[
                        "source_id",
                        "chunk_id",
                        "gloss_chunk_id",
                        "projection_unit_kind",
                        "projection_unit_id",
                    ][..],
                ),
            ];
            let mut incomplete = false;
            for (table, columns) in required {
                if !table_has_columns(&notebook_db, table, columns)? {
                    incomplete = true;
                    findings.push(DbDoctorFinding {
                        notebook_id: notebook.id.clone(), code: "notebook_schema_repair_required".into(),
                        severity: DbDoctorSeverity::Warning, count: 1, repaired: false,
                        detail: format!("{table} is missing or lacks diagnostic columns; explicit migration/repair is required. Check mode made no schema changes."),
                    });
                }
            }
            if incomplete {
                let mut report = uninspected_report(&notebook.id, notebook.source_count);
                if table_exists(&notebook_db, "sources")? {
                    report.source_count_actual = notebook_db.source_count().ok();
                }
                notebook_reports.push(report);
                continue;
            }
        }
        let actual_source_count = notebook_db.source_count()?;
        let source_count_repaired = repair && actual_source_count != notebook.source_count;
        if actual_source_count != notebook.source_count {
            findings.push(DbDoctorFinding {
                notebook_id: notebook.id.clone(),
                code: "source_count_mismatch".to_string(),
                severity: DbDoctorSeverity::Warning,
                count: 1,
                repaired: source_count_repaired,
                detail: format!(
                    "Registry source_count={} but notebook DB contains {} sources.",
                    notebook.source_count, actual_source_count
                ),
            });
        }

        let orphan_processing = count_orphan_source_processing_state(notebook_db.conn())?;
        let orphan_projection = count_orphan_projection_status(notebook_db.conn())?;
        let orphan_links = count_orphan_semantic_memory_links(notebook_db.conn())?;
        let failed_import_count = count_failed_import_sources(notebook_db.conn())?;
        let quarantine_candidates = count_unquarantined_failed_import_sources(notebook_db.conn())?;
        failed_import_sources += failed_import_count;

        if orphan_processing > 0 {
            findings.push(DbDoctorFinding {
                notebook_id: notebook.id.clone(),
                code: "orphan_source_processing_state".to_string(),
                severity: DbDoctorSeverity::Warning,
                count: orphan_processing,
                repaired: repair,
                detail: "source_processing_state rows without sources rows.".to_string(),
            });
        }
        if orphan_projection > 0 {
            findings.push(DbDoctorFinding {
                notebook_id: notebook.id.clone(),
                code: "orphan_projection_status".to_string(),
                severity: DbDoctorSeverity::Warning,
                count: orphan_projection,
                repaired: repair,
                detail: "semantic_memory_projection_status rows without sources rows.".to_string(),
            });
        }
        if orphan_links > 0 {
            findings.push(DbDoctorFinding {
                notebook_id: notebook.id.clone(),
                code: "orphan_semantic_memory_links".to_string(),
                severity: DbDoctorSeverity::Warning,
                count: orphan_links,
                repaired: repair,
                detail: "semantic_memory_links rows without matching source or chunk rows."
                    .to_string(),
            });
        }
        if failed_import_count > 0 {
            findings.push(DbDoctorFinding {
                notebook_id: notebook.id.clone(),
                code: "failed_import_sources".to_string(),
                severity: DbDoctorSeverity::Warning,
                count: failed_import_count,
                repaired: repair && quarantine_candidates > 0,
                detail: "sources with status='error'; repair deselects them as a failed-import quarantine while leaving retry available.".to_string(),
            });
        }

        let should_write_repair = repair
            && (source_count_repaired
                || orphan_processing + orphan_projection + orphan_links > 0
                || quarantine_candidates > 0);
        let (repaired_rows, quarantined_rows, notebook_receipt_id, supersedes_receipt_id) =
            if should_write_repair {
                let notebook_receipt_id = uuid::Uuid::new_v4().to_string();
                let (repaired_rows, quarantined_rows, supersedes) = repair_notebook_transaction(
                    &notebook_db,
                    &notebook.id,
                    &notebook_receipt_id,
                    &receipt_id,
                    &recorded_utc,
                    notebook.source_count,
                    actual_source_count,
                    source_count_repaired,
                )?;
                if source_count_repaired {
                    // app.db is a separate database: this update is a distinct
                    // outcome, after the notebook-local receipt has committed.
                    app_db.update_source_count(&notebook.id, actual_source_count)?;
                    repaired_source_count_mismatches += 1;
                }
                (
                    repaired_rows,
                    quarantined_rows,
                    Some(notebook_receipt_id),
                    supersedes,
                )
            } else {
                (0, 0, None, None)
            };
        repaired_orphan_rows += repaired_rows;
        quarantined_failed_import_sources += quarantined_rows;

        notebook_reports.push(DbDoctorNotebookReport {
            notebook_id: notebook.id.clone(),
            notebook_db_present: true,
            source_count_recorded: notebook.source_count,
            source_count_actual: Some(actual_source_count),
            orphan_source_processing_state_rows: orphan_processing,
            orphan_projection_status_rows: orphan_projection,
            orphan_semantic_memory_link_rows: orphan_links,
            failed_import_sources: failed_import_count,
            quarantined_failed_import_sources: quarantined_rows,
            receipt_id: notebook_receipt_id,
            supersedes_receipt_id,
        });
    }

    Ok(DbDoctorReceipt {
        schema: "DbDoctorReceiptV1".to_string(),
        receipt_id,
        repair,
        recorded_utc,
        notebooks_checked: notebooks.len(),
        findings,
        notebook_reports,
        repaired_source_count_mismatches,
        repaired_orphan_rows,
        failed_import_sources,
        quarantined_failed_import_sources,
        queue_jobs_checked: 0,
        stale_queue_jobs: 0,
        repaired_stale_queue_jobs: 0,
    })
}

fn uninspected_report(id: &str, recorded: i32) -> DbDoctorNotebookReport {
    DbDoctorNotebookReport {
        notebook_id: id.into(),
        notebook_db_present: true,
        source_count_recorded: recorded,
        source_count_actual: None,
        orphan_source_processing_state_rows: 0,
        orphan_projection_status_rows: 0,
        orphan_semantic_memory_link_rows: 0,
        failed_import_sources: 0,
        quarantined_failed_import_sources: 0,
        receipt_id: None,
        supersedes_receipt_id: None,
    }
}

fn table_has_columns(db: &NotebookDb, table: &str, required: &[&str]) -> Result<bool, GlossError> {
    let mut statement = db
        .conn()
        .prepare("SELECT name FROM pragma_table_info(?1)")?;
    let columns = statement
        .query_map([table], |row| row.get::<_, String>(0))?
        .collect::<Result<std::collections::HashSet<_>, _>>()?;
    Ok(required.iter().all(|column| columns.contains(*column)))
}

/// Queue diagnosis needs only source identity, not the migrating list_sources
/// projection. Missing tables are surfaced as errors rather than cancelled jobs.
pub fn inspect_source_ids(
    path: &std::path::Path,
) -> Result<std::collections::HashSet<String>, GlossError> {
    let db = NotebookDb::open_read_only(path)?;
    let mut statement = db.conn().prepare("SELECT id FROM sources")?;
    let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

fn table_exists(db: &NotebookDb, table: &str) -> Result<bool, GlossError> {
    let exists: i64 = db.conn().query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
        [table],
        |row| row.get(0),
    )?;
    Ok(exists > 0)
}

fn table_exists_conn(db: &Connection, table: &str) -> Result<bool, GlossError> {
    let exists: i64 = db.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
        [table],
        |row| row.get(0),
    )?;
    Ok(exists > 0)
}

fn count_orphan_source_processing_state(db: &Connection) -> Result<usize, GlossError> {
    if !table_exists_conn(db, "source_processing_state")? {
        return Ok(0);
    }
    let count: i64 = db.query_row(
        "SELECT COUNT(*)
         FROM source_processing_state ps
         LEFT JOIN sources s ON s.id = ps.source_id
         WHERE s.id IS NULL",
        [],
        |row| row.get(0),
    )?;
    Ok(count.max(0) as usize)
}

fn count_orphan_projection_status(db: &Connection) -> Result<usize, GlossError> {
    if !table_exists_conn(db, "semantic_memory_projection_status")? {
        return Ok(0);
    }
    let count: i64 = db.query_row(
        "SELECT COUNT(*)
         FROM semantic_memory_projection_status ps
         LEFT JOIN sources s ON s.id = ps.source_id
         WHERE s.id IS NULL",
        [],
        |row| row.get(0),
    )?;
    Ok(count.max(0) as usize)
}

fn count_orphan_semantic_memory_links(db: &Connection) -> Result<usize, GlossError> {
    if !table_exists_conn(db, "semantic_memory_links")? {
        return Ok(0);
    }
    let count: i64 = db.query_row(
        "SELECT COUNT(*)
         FROM semantic_memory_links l
         LEFT JOIN chunks c ON c.id = COALESCE(l.gloss_chunk_id, l.chunk_id)
         LEFT JOIN sources s ON s.id = l.source_id
         WHERE c.id IS NULL
            OR s.id IS NULL
            OR (l.projection_unit_kind IS NOT NULL
                AND l.projection_unit_id IS NULL)",
        [],
        |row| row.get(0),
    )?;
    Ok(count.max(0) as usize)
}

fn repair_orphan_rows(db: &Connection) -> Result<usize, GlossError> {
    let mut repaired = 0usize;
    if table_exists_conn(db, "source_processing_state")? {
        repaired += db.execute(
            "DELETE FROM source_processing_state
             WHERE source_id NOT IN (SELECT id FROM sources)",
            [],
        )?;
    }
    if table_exists_conn(db, "semantic_memory_projection_status")? {
        repaired += db.execute(
            "DELETE FROM semantic_memory_projection_status
             WHERE source_id NOT IN (SELECT id FROM sources)",
            [],
        )?;
    }
    if table_exists_conn(db, "semantic_memory_links")? {
        repaired += db.execute(
            "DELETE FROM semantic_memory_links
             WHERE COALESCE(gloss_chunk_id, chunk_id) NOT IN (SELECT id FROM chunks)
                OR source_id NOT IN (SELECT id FROM sources)
                OR (projection_unit_kind IS NOT NULL AND projection_unit_id IS NULL)",
            [],
        )?;
    }
    Ok(repaired)
}

fn count_failed_import_sources(db: &Connection) -> Result<usize, GlossError> {
    let count: i64 = db.query_row(
        "SELECT COUNT(*) FROM sources WHERE status = 'error'",
        [],
        |row| row.get(0),
    )?;
    Ok(count.max(0) as usize)
}

fn count_unquarantined_failed_import_sources(db: &Connection) -> Result<usize, GlossError> {
    let count: i64 = db.query_row(
        "SELECT COUNT(*) FROM sources WHERE status = 'error' AND selected = 1",
        [],
        |row| row.get(0),
    )?;
    Ok(count.max(0) as usize)
}

fn quarantine_failed_import_sources(db: &Connection) -> Result<usize, GlossError> {
    let source_ids = {
        let mut stmt =
            db.prepare("SELECT id FROM sources WHERE status = 'error' AND selected = 1")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    if source_ids.is_empty() {
        return Ok(0);
    }
    let updated = db.execute(
        "UPDATE sources
         SET selected = 0,
             updated_at = datetime('now')
         WHERE status = 'error' AND selected = 1",
        [],
    )?;
    for source_id in source_ids {
        db.execute(
            "INSERT INTO source_processing_state (
                source_id, lifecycle_status, last_error, updated_at
             )
             SELECT id, 'quarantined_failed_import', error_message, datetime('now')
             FROM sources
             WHERE id = ?1
             ON CONFLICT(source_id) DO UPDATE SET
                lifecycle_status = excluded.lifecycle_status,
                last_error = excluded.last_error,
                updated_at = excluded.updated_at",
            [source_id],
        )?;
    }
    Ok(updated)
}

fn latest_doctor_receipt_id(
    db: &Connection,
    notebook_id: &str,
) -> Result<Option<String>, GlossError> {
    if !table_exists_conn(db, "provenance_receipts")? {
        return Ok(None);
    }
    db.query_row(
        "SELECT receipt_id
             FROM provenance_receipts
             WHERE operator_kind = 'db_doctor_repair'
               AND subject_kind = 'notebook'
               AND subject_id = ?1
             ORDER BY recorded_time DESC
             LIMIT 1",
        [notebook_id],
        |row| row.get(0),
    )
    .optional()
    .map_err(GlossError::Database)
}

fn insert_doctor_receipt(
    db: &Connection,
    receipt_id: &str,
    notebook_id: &str,
    supersedes_receipt_id: Option<&str>,
    raw_receipt: &serde_json::Value,
) -> Result<(), GlossError> {
    let raw_receipt_json =
        serde_json::to_string(raw_receipt).map_err(|error| GlossError::Other(error.to_string()))?;
    db.execute(
        "INSERT INTO provenance_receipts (
            receipt_id, operator_kind, subject_kind, subject_id,
            supersedes_receipt_id, raw_receipt_json
         )
         VALUES (?1, 'db_doctor_repair', 'notebook', ?2, ?3, ?4)",
        params![
            receipt_id,
            notebook_id,
            supersedes_receipt_id,
            raw_receipt_json
        ],
    )?;
    if let Some(previous) = supersedes_receipt_id {
        db.execute(
            "UPDATE provenance_receipts
             SET invalidated_by_receipt_id = ?1,
                 valid_time_end = CURRENT_TIMESTAMP
             WHERE receipt_id = ?2",
            params![receipt_id, previous],
        )?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn repair_notebook_transaction(
    db: &NotebookDb,
    notebook_id: &str,
    notebook_receipt_id: &str,
    aggregate_receipt_id: &str,
    recorded_utc: &str,
    registry_source_count_before: i32,
    notebook_source_count: i32,
    repair_registry_source_count: bool,
) -> Result<(usize, usize, Option<String>), GlossError> {
    let tx = db.conn().unchecked_transaction()?;
    let orphan_processing = count_orphan_source_processing_state(&tx)?;
    let orphan_projection = count_orphan_projection_status(&tx)?;
    let orphan_links = count_orphan_semantic_memory_links(&tx)?;
    let failed_import_count = count_failed_import_sources(&tx)?;
    let quarantine_candidates = count_unquarantined_failed_import_sources(&tx)?;
    let repaired_rows = repair_orphan_rows(&tx)?;
    let quarantined_rows = quarantine_failed_import_sources(&tx)?;
    let orphan_processing_after = count_orphan_source_processing_state(&tx)?;
    let orphan_projection_after = count_orphan_projection_status(&tx)?;
    let orphan_links_after = count_orphan_semantic_memory_links(&tx)?;
    let quarantine_selected_after = count_unquarantined_failed_import_sources(&tx)?;
    let supersedes = latest_doctor_receipt_id(&tx, notebook_id)?;
    let raw_receipt = serde_json::json!({
        "schema": "DbDoctorNotebookRepairReceiptV1",
        "receipt_id": notebook_receipt_id,
        "aggregate_receipt_id": aggregate_receipt_id,
        "notebook_id": notebook_id,
        "recorded_utc": recorded_utc,
        "source_count_before": registry_source_count_before,
        "source_count_after": notebook_source_count,
        "notebook_source_count_before": notebook_source_count,
        "notebook_source_count_after": notebook_source_count,
        "app_db_source_count_repair": {
            "database": "app_db",
            "atomic_with_notebook": false,
            "status": if repair_registry_source_count { "separate_transaction_after_notebook_commit" } else { "not_required" },
            "before": registry_source_count_before,
            "after": notebook_source_count
        },
        "orphan_source_processing_state_rows_before": orphan_processing,
        "orphan_source_processing_state_rows_after": orphan_processing_after,
        "orphan_projection_status_rows_before": orphan_projection,
        "orphan_projection_status_rows_after": orphan_projection_after,
        "orphan_semantic_memory_link_rows_before": orphan_links,
        "orphan_semantic_memory_link_rows_after": orphan_links_after,
        "orphan_rows_removed_total": repaired_rows,
        "failed_import_sources": failed_import_count,
        "failed_import_selected_before": quarantine_candidates,
        "failed_import_selected_after": quarantine_selected_after,
        "quarantined_failed_import_sources": quarantined_rows,
        "supersedes_receipt_id": supersedes,
    });
    insert_doctor_receipt(
        &tx,
        notebook_receipt_id,
        notebook_id,
        supersedes.as_deref(),
        &raw_receipt,
    )?;
    tx.commit()?;
    Ok((repaired_rows, quarantined_rows, supersedes))
}

#[cfg(test)]
mod tests {
    use super::run_db_doctor;
    use crate::db::app_db::AppDb;
    use crate::db::notebook_db::{Chunk, NotebookDb, SemanticMemoryProjectionStatusUpdate, Source};
    use tempfile::tempdir;

    fn text_source(id: &str) -> Source {
        Source {
            id: id.to_string(),
            source_type: "text".to_string(),
            title: id.to_string(),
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
    fn db_doctor_detects_orphans_without_repairing_in_check_mode() {
        let dir = tempdir().unwrap();
        let app_db = AppDb::open(&dir.path().join("gloss.db")).unwrap();
        let notebook_dir = dir.path().join("notebooks").join("nb1");
        std::fs::create_dir_all(notebook_dir.join("sources")).unwrap();
        app_db
            .create_notebook("nb1", "Doctor", &notebook_dir.to_string_lossy())
            .unwrap();
        app_db.update_source_count("nb1", 7).unwrap();

        let notebook_db = NotebookDb::open(&notebook_dir.join("notebook.db")).unwrap();
        notebook_db.insert_source(&text_source("s1")).unwrap();
        notebook_db
            .conn()
            .execute(
                "INSERT INTO semantic_memory_links (
                    chunk_id, notebook_id, source_id, content_digest, backend_version, sync_status, synced_at
                 )
                 VALUES ('missing-chunk', 'nb1', 'missing-source', 'digest', 'test', 'synced', datetime('now'))",
                [],
            )
            .unwrap();

        let receipt = run_db_doctor(&app_db, false).unwrap();
        assert_eq!(receipt.schema, "DbDoctorReceiptV1");
        assert_eq!(receipt.repaired_source_count_mismatches, 0);
        assert!(receipt
            .findings
            .iter()
            .any(|finding| finding.code == "source_count_mismatch" && !finding.repaired));
        assert!(receipt
            .findings
            .iter()
            .any(|finding| finding.code == "orphan_semantic_memory_links" && !finding.repaired));
        assert_eq!(app_db.get_notebook("nb1").unwrap().source_count, 7);
    }

    #[test]
    fn db_doctor_repairs_orphans_and_supersedes_prior_receipt() {
        let dir = tempdir().unwrap();
        let app_db = AppDb::open(&dir.path().join("gloss.db")).unwrap();
        let notebook_dir = dir.path().join("notebooks").join("nb1");
        std::fs::create_dir_all(notebook_dir.join("sources")).unwrap();
        app_db
            .create_notebook("nb1", "Doctor", &notebook_dir.to_string_lossy())
            .unwrap();
        app_db.update_source_count("nb1", 7).unwrap();

        let notebook_db = NotebookDb::open(&notebook_dir.join("notebook.db")).unwrap();
        notebook_db.insert_source(&text_source("s1")).unwrap();
        notebook_db
            .conn()
            .execute(
                "INSERT INTO semantic_memory_links (
                    chunk_id, notebook_id, source_id, content_digest, backend_version, sync_status, synced_at
                 )
                 VALUES ('missing-chunk', 'nb1', 'missing-source', 'digest', 'test', 'synced', datetime('now'))",
                [],
            )
            .unwrap();

        let first = run_db_doctor(&app_db, true).unwrap();
        assert_eq!(first.repaired_source_count_mismatches, 1);
        assert_eq!(first.repaired_orphan_rows, 1);
        assert_eq!(app_db.get_notebook("nb1").unwrap().source_count, 1);

        notebook_db
            .conn()
            .execute(
                "INSERT INTO semantic_memory_links (
                    chunk_id, notebook_id, source_id, content_digest, backend_version, sync_status, synced_at
                 )
                 VALUES ('missing-again', 'nb1', 'missing-source', 'digest', 'test', 'synced', datetime('now'))",
                [],
            )
            .unwrap();
        app_db.update_source_count("nb1", 9).unwrap();

        let second = run_db_doctor(&app_db, true).unwrap();
        let report = second
            .notebook_reports
            .iter()
            .find(|report| report.notebook_id == "nb1")
            .unwrap();
        assert!(report.receipt_id.is_some());
        assert!(report.supersedes_receipt_id.is_some());
    }

    #[test]
    fn db_doctor_preserves_oversized_semantic_memory_projection_units() {
        let dir = tempdir().unwrap();
        let app_db = AppDb::open(&dir.path().join("gloss.db")).unwrap();
        let notebook_dir = dir.path().join("notebooks").join("nb1");
        std::fs::create_dir_all(notebook_dir.join("sources")).unwrap();
        app_db
            .create_notebook("nb1", "Doctor", &notebook_dir.to_string_lossy())
            .unwrap();
        app_db.update_source_count("nb1", 1).unwrap();

        let notebook_db = NotebookDb::open(&notebook_dir.join("notebook.db")).unwrap();
        notebook_db
            .insert_source(&text_source("source-large"))
            .unwrap();
        notebook_db
            .insert_chunk(&Chunk {
                id: "chunk-parent".to_string(),
                source_id: "source-large".to_string(),
                chunk_index: 0,
                content: "oversized semantic memory content ".repeat(400),
                token_count: Some(1200),
                start_offset: Some(0),
                end_offset: Some(13_200),
                metadata: None,
                embedding_id: None,
                embedding_model: None,
            })
            .unwrap();
        for ordinal in 0..3 {
            notebook_db
                .conn()
                .execute(
                    "INSERT INTO semantic_memory_links (
                        chunk_id, gloss_chunk_id, notebook_id, source_id, sm_document_id,
                        sm_chunk_id, content_digest, backend_version, sync_status, synced_at,
                        projection_unit_id, projection_unit_kind, projection_unit_ordinal
                     )
                     VALUES (?1, 'chunk-parent', 'nb1', 'source-large', 'doc-large',
                        ?2, ?3, 'semantic-memory test', 'synced', datetime('now'),
                        ?1, 'projection_unit_subchunk', ?4)",
                    rusqlite::params![
                        format!("chunk-parent::projection-{ordinal}"),
                        format!("sm-subchunk-{ordinal}"),
                        format!("digest-{ordinal}"),
                        ordinal,
                    ],
                )
                .unwrap();
        }
        notebook_db
            .upsert_semantic_memory_projection_status(&SemanticMemoryProjectionStatusUpdate {
                notebook_id: "nb1".to_string(),
                source_id: "source-large".to_string(),
                status: "synced".to_string(),
                chunk_count: 1,
                projected_chunk_count: 1,
                healthy_link_count: 1,
                degraded_link_count: 0,
                last_receipt_id: Some("receipt-oversized".to_string()),
                last_error: None,
                artifact_generation_id: None,
                vector_artifact_manifest_digest: None,
            })
            .unwrap();

        let projection_unit_count: i64 = notebook_db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM semantic_memory_links
                 WHERE gloss_chunk_id = 'chunk-parent'
                   AND projection_unit_kind = 'projection_unit_subchunk'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(projection_unit_count, 3);
        let status = notebook_db
            .get_semantic_memory_projection_status("nb1", "source-large")
            .unwrap()
            .unwrap();
        assert_eq!(status.chunk_count, 1);
        assert_eq!(status.healthy_link_count, 1);

        let check = run_db_doctor(&app_db, false).unwrap();
        assert_eq!(check.repaired_orphan_rows, 0);
        assert!(!check
            .findings
            .iter()
            .any(|finding| finding.code == "orphan_semantic_memory_links"));

        let repair = run_db_doctor(&app_db, true).unwrap();
        assert_eq!(repair.repaired_orphan_rows, 0);
        let remaining_projection_units: i64 = notebook_db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM semantic_memory_links
                 WHERE gloss_chunk_id = 'chunk-parent'
                   AND projection_unit_kind = 'projection_unit_subchunk'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(remaining_projection_units, 3);
    }

    #[test]
    fn db_doctor_quarantines_failed_imports_without_removing_retry_state() {
        let dir = tempdir().unwrap();
        let app_db = AppDb::open(&dir.path().join("gloss.db")).unwrap();
        let notebook_dir = dir.path().join("notebooks").join("nb1");
        std::fs::create_dir_all(notebook_dir.join("sources")).unwrap();
        app_db
            .create_notebook("nb1", "Doctor", &notebook_dir.to_string_lossy())
            .unwrap();

        let notebook_db = NotebookDb::open(&notebook_dir.join("notebook.db")).unwrap();
        let mut failed = text_source("failed");
        failed.status = "error".to_string();
        failed.error_message = Some("strict import failed".to_string());
        notebook_db.insert_source(&failed).unwrap();

        let check = run_db_doctor(&app_db, false).unwrap();
        assert_eq!(check.failed_import_sources, 1);
        assert_eq!(check.quarantined_failed_import_sources, 0);

        let repaired = run_db_doctor(&app_db, true).unwrap();
        assert_eq!(repaired.failed_import_sources, 1);
        assert_eq!(repaired.quarantined_failed_import_sources, 1);
        let source = notebook_db.get_source("failed").unwrap();
        assert_eq!(source.status, "error");
        assert!(!source.selected);
        assert_eq!(
            source.processing_state.unwrap().lifecycle_status,
            "quarantined_failed_import"
        );
    }

    #[test]
    fn db_doctor_rolls_back_quarantine_when_a_processing_state_upsert_fails() {
        let dir = tempdir().unwrap();
        let app_db = AppDb::open(&dir.path().join("gloss.db")).unwrap();
        let notebook_dir = dir.path().join("notebooks").join("nb1");
        std::fs::create_dir_all(notebook_dir.join("sources")).unwrap();
        app_db
            .create_notebook("nb1", "Doctor", &notebook_dir.to_string_lossy())
            .unwrap();
        let notebook_db = NotebookDb::open(&notebook_dir.join("notebook.db")).unwrap();
        for id in ["failed-1", "failed-2"] {
            let mut source = text_source(id);
            source.status = "error".into();
            notebook_db.insert_source(&source).unwrap();
        }
        let states_before = processing_state_snapshot(&notebook_db);
        notebook_db
            .conn()
            .execute_batch(
                "CREATE TRIGGER reject_second_quarantine
                 BEFORE UPDATE ON source_processing_state
                 WHEN NEW.source_id = 'failed-2'
                 BEGIN SELECT RAISE(ABORT, 'injected second upsert failure'); END;",
            )
            .unwrap();

        assert!(run_db_doctor(&app_db, true).is_err());
        for id in ["failed-1", "failed-2"] {
            let source = notebook_db.get_source(id).unwrap();
            assert!(source.selected, "{id} selection must roll back");
        }
        let states_after = processing_state_snapshot(&notebook_db);
        let receipts: i64 = notebook_db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM provenance_receipts WHERE operator_kind='db_doctor_repair'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(states_after, states_before);
        assert_eq!(receipts, 0);
    }

    #[test]
    fn db_doctor_rolls_back_notebook_mutations_when_receipt_insert_fails() {
        let dir = tempdir().unwrap();
        let app_db = AppDb::open(&dir.path().join("gloss.db")).unwrap();
        let notebook_dir = dir.path().join("notebooks").join("nb1");
        std::fs::create_dir_all(notebook_dir.join("sources")).unwrap();
        app_db
            .create_notebook("nb1", "Doctor", &notebook_dir.to_string_lossy())
            .unwrap();
        let notebook_db = NotebookDb::open(&notebook_dir.join("notebook.db")).unwrap();
        let mut failed = text_source("failed");
        failed.status = "error".into();
        notebook_db.insert_source(&failed).unwrap();
        let states_before = processing_state_snapshot(&notebook_db);
        notebook_db
            .conn()
            .execute_batch(
                "CREATE TRIGGER reject_doctor_receipt
                 BEFORE INSERT ON provenance_receipts
                 WHEN NEW.operator_kind = 'db_doctor_repair'
                 BEGIN SELECT RAISE(ABORT, 'injected receipt failure'); END;",
            )
            .unwrap();

        assert!(run_db_doctor(&app_db, true).is_err());
        assert!(notebook_db.get_source("failed").unwrap().selected);
        let states_after = processing_state_snapshot(&notebook_db);
        let receipts: i64 = notebook_db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM provenance_receipts WHERE operator_kind='db_doctor_repair'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(states_after, states_before);
        assert_eq!(receipts, 0);
    }

    #[test]
    fn db_doctor_records_app_db_source_count_as_a_distinct_outcome() {
        let dir = tempdir().unwrap();
        let app_db = AppDb::open(&dir.path().join("gloss.db")).unwrap();
        let notebook_dir = dir.path().join("notebooks").join("nb1");
        std::fs::create_dir_all(notebook_dir.join("sources")).unwrap();
        app_db
            .create_notebook("nb1", "Doctor", &notebook_dir.to_string_lossy())
            .unwrap();
        app_db.update_source_count("nb1", 9).unwrap();
        let notebook_db = NotebookDb::open(&notebook_dir.join("notebook.db")).unwrap();
        notebook_db.insert_source(&text_source("s1")).unwrap();
        let mut failed = text_source("failed");
        failed.status = "error".into();
        notebook_db.insert_source(&failed).unwrap();

        let report = run_db_doctor(&app_db, true).unwrap();
        assert_eq!(app_db.get_notebook("nb1").unwrap().source_count, 2);
        let report = report
            .notebook_reports
            .iter()
            .find(|report| report.notebook_id == "nb1")
            .unwrap();
        let receipt: String = notebook_db
            .conn()
            .query_row(
                "SELECT raw_receipt_json FROM provenance_receipts WHERE receipt_id = ?1",
                [report.receipt_id.as_deref().unwrap()],
                |row| row.get(0),
            )
            .unwrap();
        let receipt: serde_json::Value = serde_json::from_str(&receipt).unwrap();
        assert_eq!(receipt["app_db_source_count_repair"]["database"], "app_db");
        assert_eq!(
            receipt["app_db_source_count_repair"]["atomic_with_notebook"],
            false
        );
        assert_eq!(
            receipt["app_db_source_count_repair"]["status"],
            "separate_transaction_after_notebook_commit"
        );
        assert_eq!(receipt["app_db_source_count_repair"]["before"], 9);
        assert_eq!(receipt["app_db_source_count_repair"]["after"], 2);
    }

    #[test]
    fn db_doctor_check_mode_does_not_quarantine_or_write_a_repair_receipt() {
        let dir = tempdir().unwrap();
        let app_db = AppDb::open(&dir.path().join("gloss.db")).unwrap();
        let notebook_dir = dir.path().join("notebooks").join("nb1");
        std::fs::create_dir_all(notebook_dir.join("sources")).unwrap();
        app_db
            .create_notebook("nb1", "Doctor", &notebook_dir.to_string_lossy())
            .unwrap();
        let notebook_db = NotebookDb::open(&notebook_dir.join("notebook.db")).unwrap();
        let mut failed = text_source("failed");
        failed.status = "error".into();
        notebook_db.insert_source(&failed).unwrap();

        let report = run_db_doctor(&app_db, false).unwrap();
        assert_eq!(report.quarantined_failed_import_sources, 0);
        assert!(notebook_db.get_source("failed").unwrap().selected);
        let receipts: i64 = notebook_db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM provenance_receipts WHERE operator_kind='db_doctor_repair'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(receipts, 0);
    }

    fn processing_state_snapshot(db: &NotebookDb) -> Vec<(String, String, Option<String>)> {
        db.conn()
            .prepare(
                "SELECT source_id, lifecycle_status, last_error
                 FROM source_processing_state ORDER BY source_id",
            )
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }
}

#[cfg(test)]
mod read_only_regressions {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn current_schema_check_and_queue_inspection_do_not_commit_or_rebuild_fts() {
        let root = tempdir().unwrap();
        let app = AppDb::open(&root.path().join("app.db")).unwrap();
        let notebook = root.path().join("notebook");
        std::fs::create_dir(&notebook).unwrap();
        app.create_notebook("n", "Notebook", &notebook.to_string_lossy())
            .unwrap();
        let path = notebook.join("notebook.db");
        let db = NotebookDb::open(&path).unwrap();
        db.conn().execute_batch("INSERT INTO sources (id, source_type, title) VALUES ('s', 'text', 'Source');
            INSERT INTO chunks (id, source_id, chunk_index, content) VALUES ('c', 's', 0, 'search term');
            PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
        let observer = rusqlite::Connection::open(&path).unwrap();
        let version: i64 = observer
            .query_row("PRAGMA data_version", [], |r| r.get(0))
            .unwrap();
        let schema = schema_dump(&observer);
        let bytes = std::fs::read(&path).unwrap();
        let receipt = run_db_doctor(&app, false).unwrap();
        assert_eq!(receipt.notebooks_checked, 1);
        assert_eq!(
            inspect_source_ids(&path)
                .unwrap()
                .into_iter()
                .collect::<Vec<_>>(),
            vec!["s"]
        );
        assert_eq!(
            observer
                .query_row("PRAGMA data_version", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            version
        );
        assert_eq!(schema_dump(&observer), schema);
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert_eq!(
            observer
                .query_row(
                    "SELECT COUNT(*) FROM chunks_fts WHERE chunks_fts MATCH 'search'",
                    [],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
            1
        );
    }

    fn schema_dump(conn: &rusqlite::Connection) -> Vec<(String, Option<String>)> {
        conn.prepare("SELECT name, sql FROM sqlite_master ORDER BY name")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    #[test]
    fn legacy_and_missing_table_checks_report_migration_without_mutation() {
        for missing_sources in [false, true] {
            let root = tempdir().unwrap();
            let app = AppDb::open(&root.path().join("app.db")).unwrap();
            let notebook = root.path().join("notebook");
            std::fs::create_dir(&notebook).unwrap();
            app.create_notebook("legacy", "Legacy", &notebook.to_string_lossy())
                .unwrap();
            let path = notebook.join("notebook.db");
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch("CREATE TABLE _meta (key TEXT, value TEXT); INSERT INTO _meta VALUES ('schema_version', '1');").unwrap();
            if !missing_sources {
                conn.execute_batch(
                    "CREATE TABLE sources (id TEXT); INSERT INTO sources VALUES ('s');",
                )
                .unwrap();
            }
            let schema = schema_dump(&conn);
            let bytes = std::fs::read(&path).unwrap();
            let version: i64 = conn
                .query_row("PRAGMA data_version", [], |r| r.get(0))
                .unwrap();
            let receipt = run_db_doctor(&app, false).unwrap();
            assert!(receipt
                .findings
                .iter()
                .any(|f| f.code == "notebook_schema_repair_required" && !f.repaired));
            if missing_sources {
                assert!(inspect_source_ids(&path).is_err());
            } else {
                assert!(inspect_source_ids(&path).unwrap().contains("s"));
            }
            assert_eq!(
                conn.query_row("PRAGMA data_version", [], |r| r.get::<_, i64>(0))
                    .unwrap(),
                version
            );
            assert_eq!(schema_dump(&conn), schema);
            assert_eq!(std::fs::read(path).unwrap(), bytes);
        }
    }

    #[test]
    fn diagnostic_open_does_not_create_missing_database() {
        let root = tempdir().unwrap();
        let path = root.path().join("missing.db");
        assert!(NotebookDb::open_read_only(&path).is_err());
        assert!(inspect_source_ids(&path).is_err());
        assert!(!path.exists());
    }
}

#[cfg(test)]
mod deletion_recovery_regression {
    use super::*;
    #[test]
    fn interrupted_delete_reports_exact_retained_location_without_repair() {
        let root = tempfile::tempdir().unwrap();
        let app = AppDb::open(&root.path().join("app.db")).unwrap();
        let original = root.path().join("n");
        std::fs::create_dir(&original).unwrap();
        drop(NotebookDb::open(&original.join("notebook.db")).unwrap());
        app.create_notebook("n", "Notebook", &original.to_string_lossy())
            .unwrap();
        let quarantine = root.path().join(".deleted-n");
        std::fs::create_dir(&quarantine).unwrap();
        std::fs::rename(&original, quarantine.join("notebook")).unwrap();
        let report = run_db_doctor(&app, false).unwrap();
        let finding = report
            .findings
            .iter()
            .find(|finding| finding.code == "interrupted_notebook_delete")
            .unwrap();
        assert!(finding
            .detail
            .contains(&quarantine.to_string_lossy().to_string()));
        assert!(!finding.repaired);
        assert!(app.get_notebook("n").is_ok());
        assert!(quarantine.join("notebook/notebook.db").exists());
        assert!(!original.exists());
    }
}

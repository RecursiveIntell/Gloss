# Patched crates.io crates (advisory remediation)

Each directory here starts from the **exact crates.io bytes** recorded in
`BASES.json` (sha256 = crates.io index checksum) and carries
`<version>+gloss.1`. `[patch.crates-io]` in the workspace `Cargo.toml` (and in
both `validation/*_harness` workspaces) points the build at these copies.
`validation/validate_patched_crates.py` fails if any file differs from the
published base without being listed below.

Why patch instead of bump: the owner (RecursiveIntell/Libraries) fixed the
SQLite advisory on `main` (PR #82, merge `9179b026`) but never published a
release; no crates.io release of these crates is free of either advisory.

## Changes

1. **RUSTSEC-2026-0459** (bundled SQLite < 3.54.0 in `libsqlite3-sys`).
   `rusqlite` 0.32 → 0.41.1 (`libsqlite3-sys` 0.39.1, SQLite 3.54.1).
   In semantic-memory, the owner's own PR #82 hunks are applied verbatim
   (removed `u64`/`usize` `FromSql`/`ToSql` → read/bind `i64`). One PR #82
   hunk targets code added after 0.5.15 and does not apply; it has no
   counterpart here. Two Gloss call sites use checked `i64` conversions.
2. **RUSTSEC-2026-0543** (`chrono` unmaintained). `chrono` → `jiff` 1.1.1 via
   `src/time_compat.rs`, a byte-identical copy of `src-tauri/time_compat.rs`.
   Every formatter reproduces chrono 0.4.45 output exactly. The parsers port
   chrono's RFC 3339 and strftime grammar. Serde fields keep chrono's text
   through `serde_rfc3339`; bitemporal-runtime's `schema` feature keeps the
   `{"type":"string","format":"date-time"}` schema.
   Proof: `validation/chrono_compat_oracle` (chrono 0.4.45 vs `time_compat`).
   It covers 300,000 random instants plus 150,000 mutated parse inputs. The
   only differences are two documented ones:
   - A leap second `:60` parses to the same instant as chrono, but is normalized
     to `:00` of the next minute.
   - Years outside ±9999 (jiff's range) are rejected.

Both differences need input that Gloss and these crates never write.

## Per-crate file list

## agent-queue
- `src/db.rs`
- `src/lib.rs`
- `src/time_compat.rs`

## bitemporal-runtime
- `examples/in_memory_basic.rs`
- `src/lib.rs`
- `src/queries.rs`
- `src/sqlite.rs`
- `src/time_compat.rs`
- `src/types.rs`
- `tests/hostile_audit_adversarial_tests.rs`
- `tests/sqlite_db_tests.rs`
- `tests/supersession_tests.rs`
- `tests/temporal_snapshot_tests.rs`

## forge-memory-bridge
- `src/error.rs`
- `src/legacy.rs`
- `src/lib.rs`
- `src/time_compat.rs`
- `src/transform.rs`

## quant-governor
- `src/decision.rs`
- `src/lib.rs`
- `src/time_compat.rs`

## scr-runtime-compression
- `src/compressed_search_path.rs`
- `src/lib.rs`
- `src/time_compat.rs`

## semantic-memory
- `examples/hostile_memory_integrity.rs`
- `examples/scifact_retrieval_eval.rs`
- `src/authority.rs`
- `src/benchmark.rs`
- `src/db.rs`
- `src/episodes.rs`
- `src/forgetting.rs`
- `src/graph.rs`
- `src/graph_edges.rs`
- `src/hnsw.rs`
- `src/hnsw_ops.rs`
- `src/knowledge.rs`
- `src/lib.rs`
- `src/origin_authority.rs`
- `src/poly_kv_bridge.rs`
- `src/procedural_memory.rs`
- `src/projection_lane.rs`
- `src/projection_legacy_compat.rs`
- `src/projection_storage.rs`
- `src/provenance.rs`
- `src/rl_routing.rs`
- `src/search.rs`
- `src/shadow_policy.rs`
- `src/state_epistemics.rs`
- `src/store_support.rs`
- `src/subgraph_pruning.rs`
- `src/temporal.rs`
- `src/time_compat.rs`
- `src/types.rs`
- `src/usearch_backend.rs`
- `tests/pool_generation_types.rs`
- `tests/search_tests.rs`

## semantic-memory-forge
- `src/bundle.rs`
- `src/lib.rs`
- `src/time_compat.rs`

## stack-ids
- `src/lib.rs`
- `src/receipt.rs`
- `src/time_compat.rs`

## Removal
Delete a directory and its `[patch.crates-io]` lines (root and both harnesses)
once its owner publishes a release on `rusqlite >= 0.41` without `chrono`. The
rebuild recipe is `gloss-closeout-evidence/rebuild_semantic_memory_patch.sh`
plus `chrono_step3_small_patched.py` / `chrono_step4_bitemporal.py`.

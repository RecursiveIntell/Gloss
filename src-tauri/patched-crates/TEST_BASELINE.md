# Patched-crate test baseline (pre-existing, not caused by advisory remediation)

Measured 2026-12-13 on the UNMODIFIED crates.io bytes (chrono 0.4.45,
rusqlite 0.32), resolving `stack-ids 0.1.3` as Gloss's lockfile does.
Reproduce: `bash patched_baseline_tests.sh` then
`cargo update -p stack-ids --precise 0.1.3 && cargo test --all-features --all-targets`
in each extracted crate.

| crate | baseline (published bytes, stack-ids 0.1.3) | after remediation |
|---|---|---|
| semantic-memory-forge 0.1.1 | 3 FAILED: `empty_envelope_id_rejected`, `v2_digest_matches_pinned_golden_fixture`, `v3_digest_matches_pinned_golden_fixture` | same 3, nothing new |
| forge-memory-bridge 0.1.1 | test target fails to compile: `src/legacy.rs:281` expects `Result<&str, ScopeError>` | same error, nothing new |

Cause: these test files were written against `stack-ids 0.1.1` (the version
locked in each crate's own published `Cargo.lock`). `stack-ids 0.1.3` changed
ID validation (`invalid ID; use a lifecycle constructor: Empty`), scope
accessors (now `Result`), and the canonical digest inputs. Library code
compiles and Gloss links it; only these crates' own unit tests are stale.

They are not fixed here: doing so means rewriting another owner's golden
digests, which is upstream's call. Upstream follow-up: re-pin those fixtures
in RecursiveIntell/Libraries when publishing the next release.

Gate rule: a patched-crate test run passes if its failures are exactly the
recorded baseline set. Any new failure is a regression.

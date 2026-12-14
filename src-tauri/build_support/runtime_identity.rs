use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

const CRATES_IO: &str = "registry+https://github.com/rust-lang/crates.io-index";
const PATCHED_DIR: &str = "src-tauri/patched-crates/semantic-memory";

/// Identity of the semantic-memory runtime compiled into Gloss.
///
/// Two admitted shapes, both bound to exact bytes:
/// * the unmodified crates.io release: `semantic-memory 0.5.15 registry-sha256:<checksum>`
/// * the documented advisory patch of that release (see
///   `src-tauri/patched-crates/PATCHES.md`):
///   `semantic-memory 0.5.15+gloss.N patched-from registry-sha256:<base> source-sha256:<tree>`
///
/// Any other source (an unrecorded path, a git source, a different base) fails the build.
pub fn semantic_memory_identity(manifest_path: &Path, lock_path: &Path) -> String {
    let manifest: toml::Value = std::fs::read_to_string(manifest_path)
        .expect("read Gloss manifest")
        .parse()
        .expect("parse Gloss manifest");
    let pin = manifest["dependencies"]["semantic-memory"]["version"]
        .as_str()
        .expect("semantic-memory must have an exact version pin");
    let version = pin
        .strip_prefix('=')
        .expect("semantic-memory runtime identity requires an exact version pin");
    let lock: toml::Value = std::fs::read_to_string(lock_path)
        .expect("read canonical workspace lock")
        .parse()
        .expect("parse canonical workspace lock");
    let packages = lock["package"].as_array().expect("lock packages");
    let matches: Vec<_> = packages
        .iter()
        .filter(|package| package["name"].as_str() == Some("semantic-memory"))
        .collect();
    assert_eq!(
        matches.len(),
        1,
        "ambiguous semantic-memory runtime identity"
    );
    let package = matches[0];
    let locked = package["version"].as_str().expect("locked version");
    match package.get("source").and_then(|source| source.as_str()) {
        Some(source) => {
            assert_eq!(locked, version, "manifest/lock runtime identity mismatch");
            assert_eq!(
                source, CRATES_IO,
                "semantic-memory must come from crates.io"
            );
            let checksum = package["checksum"].as_str().expect("registry checksum");
            format!("semantic-memory {version} registry-sha256:{checksum}")
        }
        None => patched_identity(lock_path, version, locked),
    }
}

fn patched_identity(lock_path: &Path, version: &str, locked: &str) -> String {
    let suffix = locked
        .strip_prefix(version)
        .and_then(|rest| rest.strip_prefix("+gloss."))
        .expect("a path-sourced semantic-memory must be <pin>+gloss.N");
    assert!(
        !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()),
        "patch revision must be numeric: {locked}"
    );
    let root = lock_path.parent().expect("workspace root");
    let workspace: toml::Value = std::fs::read_to_string(root.join("Cargo.toml"))
        .expect("read workspace manifest")
        .parse()
        .expect("parse workspace manifest");
    let patched_path = workspace["patch"]["crates-io"]["semantic-memory"]["path"]
        .as_str()
        .expect("path-sourced semantic-memory requires a [patch.crates-io] entry");
    assert_eq!(
        patched_path, PATCHED_DIR,
        "semantic-memory may only be patched from the recorded directory"
    );
    let dir = root.join(PATCHED_DIR);
    let bases: serde_json::Value = serde_json::from_slice(
        &std::fs::read(root.join("src-tauri/patched-crates/BASES.json")).expect("read BASES.json"),
    )
    .expect("parse BASES.json");
    let base = bases["crates"]
        .as_array()
        .expect("BASES.json crates")
        .iter()
        .find(|entry| entry["name"] == "semantic-memory")
        .expect("BASES.json must record the semantic-memory base");
    assert_eq!(base["version"], version, "patched base must match the pin");
    assert_eq!(
        base["patched_version"], locked,
        "BASES.json and lock disagree"
    );
    let checksum = base["crate_sha256"].as_str().expect("base checksum");
    let tree = tree_sha256(&dir);
    format!("semantic-memory {locked} patched-from registry-sha256:{checksum} source-sha256:{tree}")
}

/// Order-stable digest of every file under `dir` (relative path + contents).
pub fn tree_sha256(dir: &Path) -> String {
    let mut files = Vec::new();
    collect(dir, dir, &mut files);
    files.sort();
    let mut hasher = Sha256::new();
    for relative in files {
        let bytes = std::fs::read(dir.join(&relative)).expect("read patched source file");
        hasher.update(relative.to_string_lossy().as_bytes());
        hasher.update([0]);
        hasher.update(Sha256::digest(&bytes));
    }
    format!("{:x}", hasher.finalize())
}

fn collect(root: &Path, dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .expect("read patched source directory")
        .map(|entry| entry.expect("directory entry").path())
        .collect();
    entries.sort();
    for path in entries {
        let kind = std::fs::symlink_metadata(&path).expect("stat patched source");
        assert!(
            !kind.file_type().is_symlink(),
            "symlink in patched crate: {path:?}"
        );
        if kind.is_dir() {
            collect(root, &path, out);
        } else {
            out.push(path.strip_prefix(root).expect("relative").to_path_buf());
        }
    }
}

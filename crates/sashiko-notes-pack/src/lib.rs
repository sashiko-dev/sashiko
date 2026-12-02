// Copyright 2026 The Sashiko Authors
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Build-time packer and runtime unpacker for bundled Sashiko code-notes crates.
//!
//! Each large generated code-notes snapshot (for example
//! `projects/linux/prompts/notes/7.3`) is packaged as its own Cargo crate to
//! stay well below crates.io's 10 MiB per-crate limit and avoid re-publishing
//! unchanged historical snapshots on every Sashiko release. At build time this
//! crate packs `manifest.json` and `units/*.md` (skipping `.facts.json`
//! sidecars) into a single deterministic gzip stream (`bundle.bin.gz`); at
//! runtime Sashiko unpacks it once per bundle revision into the local prompt
//! cache directory.

use std::collections::HashSet;
use std::collections::hash_map::DefaultHasher;
use std::env;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};

use flate2::read::GzDecoder;
use flate2::{Compression, GzBuilder};

const MAGIC: &[u8; 8] = b"SHKNOTE1";
const MAX_ENTRIES: usize = 50_000;
const MAX_PATH_BYTES: usize = 4_096;
const MAX_TOTAL_UNCOMPRESSED_BYTES: usize = 128 * 1024 * 1024;

/// Computes the 64-bit content fingerprint over `(relative_path, content)` pairs.
///
/// Callers must pass entries in a deterministic (lexicographically sorted)
/// order so identical trees always yield the same fingerprint.
pub fn content_fingerprint<'a>(files: impl IntoIterator<Item = (&'a str, &'a [u8])>) -> u64 {
    let mut hasher = DefaultHasher::new();
    for (relative, content) in files {
        relative.hash(&mut hasher);
        content.hash(&mut hasher);
    }
    hasher.finish()
}

/// Validates that `path` is a safe, normalized relative bundle path using `/`
/// separators with strictly `Component::Normal` segments.
pub fn validate_relative_path(path: &str) -> Result<(), String> {
    if path.is_empty() {
        return Err("bundle path must not be empty".to_string());
    }
    if path.len() > MAX_PATH_BYTES {
        return Err(format!("bundle path exceeds {MAX_PATH_BYTES} bytes"));
    }
    if path.contains('\0') || path.contains('\\') {
        return Err(format!(
            "bundle path contains forbidden separator: {path:?}"
        ));
    }
    if path.starts_with('/') || path.ends_with('/') {
        return Err(format!(
            "bundle path must not start or end with '/': {path:?}"
        ));
    }
    let mut count = 0usize;
    for component in Path::new(path).components() {
        match component {
            Component::Normal(seg) if !seg.is_empty() => count += 1,
            _ => {
                return Err(format!(
                    "bundle path contains non-normal component: {path:?}"
                ));
            }
        }
    }
    if count == 0 {
        return Err(format!("bundle path has no normal components: {path:?}"));
    }
    Ok(())
}

/// Packs `(relative_path, bytes)` entries into a single deterministic gzip
/// stream (`mtime = 0`). Entries are sorted lexicographically by path and
/// duplicate or invalid paths are rejected.
pub fn pack_entries<'a>(entries: &[(&'a str, &'a [u8])]) -> io::Result<Vec<u8>> {
    if entries.len() > MAX_ENTRIES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("bundle has too many entries: {}", entries.len()),
        ));
    }

    let mut sorted: Vec<(&str, &[u8])> = entries.to_vec();
    sorted.sort_by(|a, b| a.0.cmp(b.0));

    let mut seen = HashSet::with_capacity(sorted.len());
    let mut total_bytes: usize = MAGIC.len() + 4;
    for (path, content) in &sorted {
        validate_relative_path(path).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        if !seen.insert(*path) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("duplicate bundle path: {path}"),
            ));
        }
        total_bytes = total_bytes
            .checked_add(8)
            .and_then(|n| n.checked_add(path.len()))
            .and_then(|n| n.checked_add(content.len()))
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "bundle size overflow"))?;
        if total_bytes > MAX_TOTAL_UNCOMPRESSED_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "uncompressed bundle exceeds limit of {MAX_TOTAL_UNCOMPRESSED_BYTES} bytes"
                ),
            ));
        }
    }

    let mut encoder = GzBuilder::new()
        .mtime(0)
        .write(Vec::new(), Compression::best());
    encoder.write_all(MAGIC)?;
    let count_u32 = u32::try_from(sorted.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "entry count exceeds u32"))?;
    encoder.write_all(&count_u32.to_be_bytes())?;
    for (path, content) in sorted {
        let path_len = u32::try_from(path.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path length exceeds u32"))?;
        let content_len = u32::try_from(content.len()).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "content length exceeds u32")
        })?;
        encoder.write_all(&path_len.to_be_bytes())?;
        encoder.write_all(path.as_bytes())?;
        encoder.write_all(&content_len.to_be_bytes())?;
        encoder.write_all(content)?;
    }
    encoder.finish()
}

/// Unpacks a gzip-compressed notes bundle produced by [`pack_entries`],
/// validating header magic, bounds, path safety, uniqueness, and exact length.
pub fn unpack_notes_bundle(bundle_gz: &[u8]) -> io::Result<Vec<(String, Vec<u8>)>> {
    let decoder = GzDecoder::new(bundle_gz);
    let mut raw = Vec::new();
    decoder
        .take((MAX_TOTAL_UNCOMPRESSED_BYTES + 1) as u64)
        .read_to_end(&mut raw)?;
    if raw.len() > MAX_TOTAL_UNCOMPRESSED_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("uncompressed bundle exceeds limit of {MAX_TOTAL_UNCOMPRESSED_BYTES} bytes"),
        ));
    }

    let mut cursor = raw.as_slice();
    let magic = take_bytes(&mut cursor, MAGIC.len())?;
    if magic != MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid notes bundle magic header",
        ));
    }

    let entry_count = take_u32(&mut cursor)? as usize;
    if entry_count > MAX_ENTRIES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("notes bundle entry count {entry_count} exceeds limit {MAX_ENTRIES}"),
        ));
    }

    let mut entries = Vec::with_capacity(entry_count);
    let mut seen = HashSet::with_capacity(entry_count);
    for _ in 0..entry_count {
        let path_len = take_u32(&mut cursor)? as usize;
        if path_len > MAX_PATH_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("notes bundle path length {path_len} exceeds limit {MAX_PATH_BYTES}"),
            ));
        }
        let path_bytes = take_bytes(&mut cursor, path_len)?;
        let path = std::str::from_utf8(path_bytes)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("invalid utf8: {e}")))?
            .to_string();
        validate_relative_path(&path).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        if !seen.insert(path.clone()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("duplicate path in notes bundle: {path}"),
            ));
        }

        let content_len = take_u32(&mut cursor)? as usize;
        let content = take_bytes(&mut cursor, content_len)?.to_vec();
        entries.push((path, content));
    }

    if !cursor.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("trailing {} bytes in notes bundle", cursor.len()),
        ));
    }

    Ok(entries)
}

fn take_bytes<'a>(cursor: &mut &'a [u8], len: usize) -> io::Result<&'a [u8]> {
    if cursor.len() < len {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "truncated notes bundle",
        ));
    }
    let (head, tail) = cursor.split_at(len);
    *cursor = tail;
    Ok(head)
}

fn take_u32(cursor: &mut &[u8]) -> io::Result<u32> {
    let bytes = take_bytes(cursor, 4)?;
    Ok(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

/// Collects `manifest.json` and `units/**` under `manifest_dir`, prefixing each
/// path with `prefix` (for example `"kernel/notes/6.18"`). Sidecar `.facts.json`
/// files and `.git` directories are excluded.
pub fn collect_notes_files(
    manifest_dir: &Path,
    prefix: &str,
) -> io::Result<Vec<(String, Vec<u8>)>> {
    validate_relative_path(prefix).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;

    let mut files = Vec::new();
    let manifest_path = manifest_dir.join("manifest.json");
    if manifest_path.is_file() {
        let content = fs::read(&manifest_path)?;
        files.push((format!("{prefix}/manifest.json"), content));
    }

    let units_dir = manifest_dir.join("units");
    if units_dir.is_dir() {
        collect_dir_files(manifest_dir, &units_dir, prefix, &mut files)?;
    }

    files.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(files)
}

fn collect_dir_files(
    root: &Path,
    dir: &Path,
    prefix: &str,
    files: &mut Vec<(String, Vec<u8>)>,
) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str == ".git" || name_str.ends_with(".facts.json") {
            continue;
        }
        if path.is_dir() {
            collect_dir_files(root, &path, prefix, files)?;
        } else if path.is_file() {
            let relative = path
                .strip_prefix(root)
                .map_err(|e| io::Error::other(e.to_string()))?
                .to_string_lossy()
                .replace('\\', "/");
            let full = format!("{prefix}/{relative}");
            validate_relative_path(&full)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            files.push((full, fs::read(&path)?));
        }
    }
    Ok(())
}

/// Build-script helper for notes data crates.
///
/// Packs `manifest.json` and `units/` from `CARGO_MANIFEST_DIR` into
/// `$OUT_DIR/bundle.bin.gz` and emits `$OUT_DIR/notes_bundle.rs` exporting
/// `PREFIX`, `FINGERPRINT`, and `BUNDLE_GZ`.
pub fn emit_notes_bundle(prefix: &str) {
    println!("cargo:rerun-if-changed=manifest.json");
    println!("cargo:rerun-if-changed=units");

    let manifest_dir =
        PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR must be set"));
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR must be set"));

    let files = collect_notes_files(&manifest_dir, prefix).unwrap_or_else(|e| {
        panic!(
            "failed to collect notes files from {}: {e}",
            manifest_dir.display()
        )
    });
    assert!(
        !files.is_empty(),
        "notes crate at {} contained no manifest.json or units/ files",
        manifest_dir.display()
    );

    let refs: Vec<(&str, &[u8])> = files
        .iter()
        .map(|(path, content)| (path.as_str(), content.as_slice()))
        .collect();
    let fingerprint = content_fingerprint(refs.iter().copied());
    let packed = pack_entries(&refs).unwrap_or_else(|e| panic!("failed to pack notes bundle: {e}"));

    write_if_changed(&out_dir.join("bundle.bin.gz"), &packed);

    let generated = format!(
        "pub const PREFIX: &str = {prefix:?};\n\
         pub const FINGERPRINT: u64 = 0x{fingerprint:016x};\n\
         pub const BUNDLE_GZ: &[u8] = include_bytes!(concat!(env!(\"OUT_DIR\"), \"/bundle.bin.gz\"));\n"
    );
    write_if_changed(&out_dir.join("notes_bundle.rs"), generated.as_bytes());
}

fn write_if_changed(path: &Path, content: &[u8]) {
    let unchanged = fs::read(path).is_ok_and(|existing| existing == content);
    if !unchanged {
        fs::write(path, content)
            .unwrap_or_else(|e| panic!("failed to write {}: {e}", path.display()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pack_unpack_roundtrip_and_determinism() {
        let entries: &[(&str, &[u8])] = &[
            ("kernel/notes/7.3/units/mm.md", b"# Memory Management\n"),
            ("kernel/notes/7.3/manifest.json", br#"{"set":"7.3"}"#),
        ];
        let gz_a = pack_entries(entries).unwrap();
        let gz_b = pack_entries(&[entries[1], entries[0]]).unwrap();
        assert_eq!(
            gz_a, gz_b,
            "packing must be deterministic and order-independent"
        );

        let unpacked = unpack_notes_bundle(&gz_a).unwrap();
        assert_eq!(
            unpacked,
            vec![
                (
                    "kernel/notes/7.3/manifest.json".to_string(),
                    br#"{"set":"7.3"}"#.to_vec()
                ),
                (
                    "kernel/notes/7.3/units/mm.md".to_string(),
                    b"# Memory Management\n".to_vec()
                ),
            ]
        );
    }

    #[test]
    fn test_validate_relative_path_rejects_traversal_and_invalid_separators() {
        for bad in [
            "",
            "/etc/passwd",
            "kernel/notes/",
            "kernel/../escape",
            "./manifest.json",
            "kernel\\notes\\mm.md",
            "kernel/notes\0mm.md",
        ] {
            assert!(
                validate_relative_path(bad).is_err(),
                "path {bad:?} should be rejected"
            );
        }
        assert!(validate_relative_path("kernel/notes/6.18/manifest.json").is_ok());
    }

    #[test]
    fn test_unpack_rejects_corrupt_magic_truncation_and_trailing_bytes() {
        let gz = pack_entries(&[("kernel/notes/6.18/manifest.json", b"{}")]).unwrap();

        // Corrupt magic header
        let mut raw = Vec::new();
        GzDecoder::new(gz.as_slice()).read_to_end(&mut raw).unwrap();
        let mut bad_magic = raw.clone();
        bad_magic[0] = b'X';
        assert!(unpack_notes_bundle(&gzip_raw(&bad_magic)).is_err());

        // Truncated payload
        let truncated = &raw[..raw.len() - 1];
        assert!(unpack_notes_bundle(&gzip_raw(truncated)).is_err());

        // Trailing garbage
        let mut trailing = raw.clone();
        trailing.push(0);
        assert!(unpack_notes_bundle(&gzip_raw(&trailing)).is_err());
    }

    #[test]
    fn test_collect_notes_files_skips_facts_and_crate_sources() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("Cargo.toml"), "[package]").unwrap();
        fs::write(dir.path().join("build.rs"), "fn main() {}").unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(dir.path().join("src/lib.rs"), "").unwrap();
        fs::write(dir.path().join("manifest.json"), "{}").unwrap();
        fs::create_dir_all(dir.path().join("units")).unwrap();
        fs::write(dir.path().join("units/mm.md"), "note").unwrap();
        fs::write(dir.path().join("units/mm.facts.json"), "facts").unwrap();

        let files = collect_notes_files(dir.path(), "kernel/notes/7.3").unwrap();
        let paths: Vec<&str> = files.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(
            paths,
            vec![
                "kernel/notes/7.3/manifest.json",
                "kernel/notes/7.3/units/mm.md",
            ]
        );
    }

    fn gzip_raw(data: &[u8]) -> Vec<u8> {
        let mut enc = GzBuilder::new()
            .mtime(0)
            .write(Vec::new(), Compression::fast());
        enc.write_all(data).unwrap();
        enc.finish().unwrap()
    }
}

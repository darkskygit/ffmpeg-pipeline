use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use super::{output, sha256, LIBRARIES};

const MANIFEST: &str = "manifest.txt";
const FEATURES: &str = "features.txt";
const BINDINGS: &str = "bindings.rs";
const CHANNEL_LAYOUT: &str = "channel_layout_fixed.h";

fn manifest_fields(sdk: &Path) -> io::Result<[(&'static str, String); 6]> {
    let mut features: Vec<_> = LIBRARIES
        .iter()
        .filter(|lib| {
            lib.feature_name()
                .is_some_and(|key| env::var_os(key).is_some())
        })
        .map(|lib| lib.name)
        .collect();
    features.sort_unstable();
    Ok([
        ("schema", "1".to_owned()),
        ("target", env::var("TARGET").unwrap()),
        ("pkg_version", env!("CARGO_PKG_VERSION").to_owned()),
        ("features", features.join(",")),
        (
            "non_exhaustive_enums",
            cfg!(feature = "non-exhaustive-enums").to_string(),
        ),
        ("headers_sha256", headers_sha256(sdk)?),
    ])
}

fn headers_sha256(sdk: &Path) -> io::Result<String> {
    let include = sdk.join("include");
    let mut headers = Vec::new();
    collect_headers(&include, &include, &mut headers)?;
    headers.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
    headers.push((
        format!("crate:{CHANNEL_LAYOUT}"),
        PathBuf::from(CHANNEL_LAYOUT),
    ));

    let mut framed = Vec::new();
    for (relative, path) in headers {
        let raw = fs::read(&path)
            .map_err(|error| io::Error::other(format!("reading {}: {error}", path.display())))?;
        let mut normalized = Vec::with_capacity(raw.len());
        for line in raw.split_inclusive(|byte| *byte == b'\n') {
            if let Some(line) = line.strip_suffix(b"\r\n") {
                normalized.extend_from_slice(line);
                normalized.push(b'\n');
            } else {
                normalized.extend_from_slice(line);
            }
        }
        framed.extend_from_slice(relative.as_bytes());
        framed.push(0);
        framed.extend_from_slice(&(normalized.len() as u64).to_be_bytes());
        framed.extend_from_slice(&normalized);
    }
    Ok(sha256::hex_digest(framed))
}

fn collect_headers(
    include: &Path,
    dir: &Path,
    headers: &mut Vec<(String, PathBuf)>,
) -> io::Result<()> {
    let entries = fs::read_dir(dir)
        .map_err(|error| io::Error::other(format!("reading {}: {error}", dir.display())))?;
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            return Err(io::Error::other(format!(
                "SDK headers cannot contain symlinks: {}",
                path.display()
            )));
        }
        if kind.is_dir() {
            collect_headers(include, &path, headers)?;
        } else if path.extension().is_some_and(|ext| ext == "h") {
            let relative = path
                .strip_prefix(include)
                .unwrap()
                .to_str()
                .ok_or_else(|| io::Error::other(format!("invalid header path {}", path.display())))?
                .replace(std::path::MAIN_SEPARATOR, "/");
            headers.push((relative, path));
        }
    }
    Ok(())
}

fn track_bundle(dir: &Path) {
    for name in [MANIFEST, FEATURES, BINDINGS] {
        println!("cargo:rerun-if-changed={}", dir.join(name).display());
    }
}

fn expect_field(fields: &mut BTreeMap<&str, &str>, key: &str, expected: &str) -> io::Result<()> {
    let actual = fields
        .remove(key)
        .ok_or_else(|| io::Error::other(format!("{MANIFEST} is missing {key}")))?;
    if actual != expected {
        return Err(io::Error::other(format!(
            "{MANIFEST} {key} mismatch (expected {expected:?}, found {actual:?})"
        )));
    }
    Ok(())
}

pub fn consume(sdk: &Path) -> io::Result<()> {
    let dir = sdk.join("bindings").join(env::var_os("TARGET").unwrap());
    if !dir.is_dir() {
        // Notice an SDK gaining bindings after a successful bindgen fallback.
        if let Some(parent) = dir.ancestors().skip(1).find(|path| path.is_dir()) {
            println!("cargo:rerun-if-changed={}", parent.display());
        }
        return Err(io::Error::other(format!(
            "missing bindings directory {}",
            dir.display()
        )));
    }
    track_bundle(&dir);

    let result = (|| {
        let manifest = fs::read_to_string(dir.join(MANIFEST))
            .map_err(|error| io::Error::other(format!("reading {MANIFEST}: {error}")))?;
        let mut fields = BTreeMap::new();
        for (index, line) in manifest.lines().enumerate() {
            let (key, value) = line.split_once('=').ok_or_else(|| {
                io::Error::other(format!("{MANIFEST} line {} must be key=value", index + 1))
            })?;
            if fields.insert(key, value).is_some() {
                return Err(io::Error::other(format!(
                    "{MANIFEST} repeats field {key:?}"
                )));
            }
        }
        for (key, expected) in manifest_fields(sdk)? {
            expect_field(&mut fields, key, &expected)?;
        }
        let directives = fs::read(dir.join(FEATURES))
            .map_err(|error| io::Error::other(format!("reading {FEATURES}: {error}")))?;
        let bindings = fs::read(dir.join(BINDINGS))
            .map_err(|error| io::Error::other(format!("reading {BINDINGS}: {error}")))?;
        expect_field(
            &mut fields,
            "features_sha256",
            &sha256::hex_digest(directives.clone()),
        )?;
        expect_field(
            &mut fields,
            "bindings_sha256",
            &sha256::hex_digest(bindings.clone()),
        )?;
        if let Some(key) = fields.keys().next() {
            return Err(io::Error::other(format!(
                "{MANIFEST} has unknown field {key:?}"
            )));
        }

        let directives = std::str::from_utf8(&directives)
            .map_err(|error| io::Error::other(format!("reading {FEATURES}: {error}")))?;
        if directives.is_empty() {
            return Err(io::Error::other(format!("{FEATURES} is empty")));
        }
        for (index, line) in directives.lines().enumerate() {
            if !valid_directive(line) {
                return Err(io::Error::other(format!(
                    "{FEATURES} line {} is not an FFmpeg feature directive",
                    index + 1
                )));
            }
        }

        if bindings.is_empty() {
            return Err(io::Error::other(format!("{BINDINGS} is empty")));
        }
        fs::write(output().join(BINDINGS), bindings)?;
        for line in directives.lines() {
            println!("{line}");
        }
        Ok(())
    })();
    result.map_err(|error: io::Error| io::Error::other(format!("{}: {error}", dir.display())))
}

fn valid_directive(line: &str) -> bool {
    // Only these feature namespaces are produced by the upstream C probe.
    let is_probe_name = |name: &str| {
        [
            "FF_API_",
            "ff_api_",
            "ffmpeg_",
            "avcodec_version_greater_than_",
        ]
        .iter()
        .any(|prefix| name.starts_with(prefix))
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    };
    let Some((key, value)) = line
        .strip_prefix("cargo:")
        .and_then(|line| line.split_once('='))
    else {
        return false;
    };
    if key == "rustc-cfg" {
        value
            .strip_prefix("feature=\"")
            .and_then(|value| value.strip_suffix('"'))
            .is_some_and(is_probe_name)
    } else {
        is_probe_name(key) && matches!(value, "" | "true")
    }
}

#[cfg(feature = "bindgen")]
pub fn export(sdk: &Path, destination: &Path, directives: &str, bindings: &Path) -> io::Result<()> {
    use std::fmt::Write;

    let dir = destination.join(env::var_os("TARGET").unwrap());
    let bindings = fs::read(bindings)?;
    let mut manifest = String::new();
    let digests = [
        (
            "features_sha256",
            sha256::hex_digest(directives.as_bytes().to_vec()),
        ),
        ("bindings_sha256", sha256::hex_digest(bindings.clone())),
    ];
    for (key, value) in IntoIterator::into_iter(manifest_fields(sdk)?).chain(digests) {
        writeln!(manifest, "{key}={value}").unwrap();
    }

    let files = [
        (BINDINGS, bindings.as_slice()),
        (FEATURES, directives.as_bytes()),
        (MANIFEST, manifest.as_bytes()),
    ];
    // Preserve timestamps when Cargo reruns after the initial export.
    if files
        .iter()
        .any(|(name, bytes)| !fs::read(dir.join(name)).is_ok_and(|existing| existing == *bytes))
    {
        fs::create_dir_all(&dir)?;
        // Publish the manifest last so an interrupted export has no valid manifest.
        match fs::remove_file(dir.join(MANIFEST)) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        for (name, bytes) in files {
            atomic_write(&dir, name, bytes)?;
        }
    }
    track_bundle(&dir);
    Ok(())
}

#[cfg(feature = "bindgen")]
fn atomic_write(dir: &Path, name: &str, contents: &[u8]) -> io::Result<()> {
    use std::io::Write;
    use std::time::{SystemTime, UNIX_EPOCH};

    let pid = std::process::id();
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let temporary = dir.join(format!(".{name}.{pid}.{timestamp}.tmp"));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)?;
    let written = file.write_all(contents);
    drop(file);
    let result = written.and_then(|()| fs::rename(&temporary, dir.join(name)));
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

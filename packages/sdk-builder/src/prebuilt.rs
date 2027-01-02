use flate2::read::GzDecoder;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, Result},
    path::{Path, PathBuf},
};
use tempfile::TempDir;

use crate::{
    sdk_lock::{validate_component, validate_sha256},
    utils::{download_file, verify_sha256},
    SdkRelease,
};

const SUPPORTED_TARGETS: &[&str] = &[
    "x86_64-pc-windows-msvc",
    "x86_64-apple-darwin",
    "aarch64-apple-darwin",
];

pub fn ensure_prebuilt_sdk(
    cache_root: &Path,
    target: &str,
    tag: &str,
    base_url: &str,
    verbose: bool,
) -> Result<PathBuf> {
    validate_component(tag)?;
    let release_url = format!("{}/{tag}", base_url.trim_end_matches('/'));
    let url = format!("{release_url}/ffmpeg-sdk-{target}.tar.gz");
    let key = format!("{tag}-{:x}", Sha256::digest(release_url.as_bytes()));
    install(cache_root, target, &key, tag, &url, None, verbose)
}

impl SdkRelease {
    pub fn install(&self, cache_root: &Path, target: &str, verbose: bool) -> Result<PathBuf> {
        validate_component(&self.recipe)?;
        validate_sha256(&self.sha256)?;
        let sha256 = self.sha256.to_ascii_lowercase();
        let key = format!("{}-{sha256}", self.recipe);
        install(
            cache_root,
            target,
            &key,
            &self.tag,
            &self.url,
            Some(&sha256),
            verbose,
        )
    }
}

fn install(
    cache_root: &Path,
    target: &str,
    key: &str,
    tag: &str,
    url: &str,
    checksum: Option<&str>,
    verbose: bool,
) -> Result<PathBuf> {
    if !SUPPORTED_TARGETS.contains(&target) {
        return Err(io::Error::other(format!(
            "no prebuilt FFmpeg SDK for {target}"
        )));
    }
    let parent = cache_root.join(target);
    let sdk = parent.join(key);
    let complete = || sdk.join(".complete").is_file() && validate_sdk(&sdk, target).is_ok();
    if complete() {
        return Ok(sdk);
    }

    fs::create_dir_all(&parent)?;
    let lock = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(parent.join(format!("{key}.lock")))?;
    lock.lock()?;
    if complete() {
        return Ok(sdk);
    }

    let stage = TempDir::new_in(&parent)?;
    let archive = stage.path().join("sdk.tar.gz");
    let checksum_contents;
    let checksum = match checksum {
        Some(pinned) => pinned,
        None => {
            let sidecar = stage.path().join("sdk.sha256");
            download_file(&format!("{url}.sha256"), &sidecar, verbose)?;
            checksum_contents = fs::read_to_string(sidecar)?;
            parse_checksum(&checksum_contents)?
        }
    };
    download_file(url, &archive, verbose)?;
    let extracted = stage.path().join("sdk");
    fs::create_dir(&extracted)?;
    verify_and_unpack(&archive, checksum, &extracted, verbose)?;
    validate_sdk(&extracted, target)?;
    fs::write(extracted.join("PROVENANCE.md"),
        format!("FFmpeg SDK\n\nTarget: {target}\nTag: {tag}\nCache key: {key}\nURL: {url}\nSHA-256: {checksum}\n"))?;
    fs::write(extracted.join(".complete"), b"")?;
    if sdk.exists() {
        fs::remove_dir_all(&sdk)?;
    }
    fs::rename(extracted, &sdk)?;
    Ok(sdk)
}

fn verify_and_unpack(
    archive: &Path,
    checksum: &str,
    destination: &Path,
    verbose: bool,
) -> Result<()> {
    if !verify_sha256(archive, &checksum.to_ascii_lowercase(), verbose)? {
        return Err(io::Error::other("FFmpeg SDK checksum verification failed"));
    }

    let mut archive = tar::Archive::new(GzDecoder::new(File::open(archive)?));
    for entry in archive.entries()? {
        let mut entry = entry?;
        let kind = entry.header().entry_type();
        if !(kind.is_file() || kind.is_dir()) || !entry.unpack_in(destination)? {
            return Err(io::Error::other(format!(
                "unsupported FFmpeg SDK archive entry: {}",
                entry.path()?.display()
            )));
        }
    }
    Ok(())
}

const HEADERS: &[&str] = &[
    "libavutil/avutil.h",
    "libavutil/audio_fifo.h",
    "libavcodec/avcodec.h",
    "libavformat/avformat.h",
    "libswresample/swresample.h",
    "libswscale/swscale.h",
];
const LIBRARIES: &[&str] = &["avutil", "avcodec", "avformat", "swresample", "swscale"];

pub fn validate_sdk(path: &Path, target: &str) -> Result<()> {
    for header in HEADERS {
        let header = path.join("include").join(header);
        if !header.is_file() {
            return Err(io::Error::other(format!(
                "missing FFmpeg SDK header {}",
                header.display()
            )));
        }
    }
    let directory = path.join("lib");
    let arch = match target.split('-').next() {
        Some("x86_64") => "amd64",
        Some("aarch64") => "arm64",
        Some("arm") => "armhf",
        _ => "",
    };
    let arch_dir = directory.join(arch);
    let directory = if arch_dir.is_dir() {
        arch_dir
    } else {
        directory
    };
    for name in LIBRARIES {
        let archive = directory.join(format!("lib{name}.a")).is_file();
        let msvc = target.ends_with("msvc")
            && [format!("{name}.lib"), format!("lib{name}.lib")]
                .iter()
                .any(|candidate| directory.join(candidate).is_file());
        if !archive && !msvc {
            return Err(io::Error::other(format!(
                "missing static FFmpeg library {name} in {}",
                directory.display()
            )));
        }
    }
    Ok(())
}

pub fn is_valid_sdk(path: &Path) -> bool {
    let target = if cfg!(target_os = "windows") {
        "x86_64-pc-windows-msvc"
    } else if cfg!(target_arch = "aarch64") {
        "aarch64-apple-darwin"
    } else {
        "x86_64-apple-darwin"
    };
    validate_sdk(path, target).is_ok()
}

fn parse_checksum(contents: &str) -> Result<&str> {
    let checksum = contents.split_whitespace().next().unwrap_or_default();
    validate_sha256(checksum)?;
    Ok(checksum)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_standard_sha256_file() {
        let hash = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        assert_eq!(
            parse_checksum(&format!("{hash}  sdk.tar.gz\n")).unwrap(),
            hash
        );
        assert!(parse_checksum(&format!("{} sdk.tar.gz", &hash[..63])).is_err());
    }

    #[test]
    fn checksum_mismatch_stops_before_extraction() {
        let directory = tempfile::tempdir().unwrap();
        let archive = directory.path().join("archive.tar.gz");
        fs::write(&archive, b"not an archive").unwrap();
        let key = "0".repeat(64);
        assert!(verify_and_unpack(&archive, &key, directory.path(), false)
            .unwrap_err()
            .to_string()
            .contains("checksum verification failed"));
        assert_eq!(directory.path().read_dir().unwrap().count(), 1);
    }

    #[test]
    fn complete_cache_is_reused_offline() {
        let directory = tempfile::tempdir().unwrap();
        let release = SdkRelease {
            tag: "test-v1".into(),
            recipe: "test".into(),
            url: "invalid URL".into(),
            sha256: "0".repeat(64),
            cache_dir: None,
        };
        let target = "aarch64-apple-darwin";
        let sdk = directory
            .path()
            .join(target)
            .join(format!("test-{}", release.sha256));
        for header in HEADERS {
            let file = sdk.join("include").join(header);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, []).unwrap();
        }
        fs::create_dir(sdk.join("lib")).unwrap();
        for library in LIBRARIES {
            fs::write(sdk.join("lib").join(format!("lib{library}.a")), []).unwrap();
        }
        assert!(release.install(directory.path(), target, false).is_err());
        fs::write(sdk.join(".complete"), []).unwrap();
        let start = std::time::Instant::now();
        assert_eq!(
            release.install(directory.path(), target, false).unwrap(),
            sdk
        );
        eprintln!("SDK cache hit: {:?}", start.elapsed());
    }
}

use serde::Deserialize;
use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    process::Command,
};

#[derive(Debug, Deserialize)]
pub struct SdkRelease {
    pub tag: String,
    pub url: String,
    pub sha256: String,
    pub recipe: String,
    #[serde(skip)]
    pub cache_dir: Option<PathBuf>,
}

#[derive(Deserialize)]
struct SdkLock {
    cache_dir: Option<PathBuf>,
    targets: BTreeMap<String, SdkRelease>,
}

impl SdkRelease {
    pub fn from_lock(path: &Path, target: &str) -> io::Result<Self> {
        let SdkLock {
            cache_dir,
            mut targets,
        } = toml::from_str(&fs::read_to_string(path)?)
            .map_err(|error| io::Error::other(format!("{}: {error}", path.display())))?;
        let mut release = targets.remove(target).ok_or_else(|| {
            io::Error::other(format!("{} has no SDK for {target}", path.display()))
        })?;
        validate_component(&release.recipe)?;
        validate_component(&release.tag)?;
        validate_sha256(&release.sha256)?;
        release.sha256.make_ascii_lowercase();
        if release.url.is_empty() {
            return Err(io::Error::other("SDK URL is empty"));
        }
        release.cache_dir = cache_dir;
        Ok(release)
    }
}

/// Resolves a consumer-configured cache directory so linked git worktrees can share one cache.
/// Relative paths join onto the primary worktree root (or `project_dir` outside Git); absolute
/// paths located inside a linked worktree are mapped to the equivalent path under the primary
/// worktree root.
pub fn sdk_cache_root(project_dir: &Path, configured: &Path) -> PathBuf {
    let main = git_main_worktree(project_dir);
    if configured.is_relative() {
        return main.as_deref().unwrap_or(project_dir).join(configured);
    }
    if let (Some(main), Some(top)) = (main, git_worktree_top(project_dir)) {
        let canon_top = top.canonicalize().unwrap_or(top);
        if let Some(rel) = strip_worktree_prefix(configured, &canon_top) {
            return main.join(rel);
        }
    }
    configured.to_path_buf()
}

fn strip_worktree_prefix(configured: &Path, canon_top: &Path) -> Option<PathBuf> {
    if let Ok(rel) = configured.strip_prefix(canon_top) {
        return Some(rel.to_path_buf());
    }
    let mut ancestor = configured;
    let mut tail = Vec::new();
    while !ancestor.exists() {
        tail.push(ancestor.file_name()?.to_os_string());
        ancestor = ancestor.parent()?;
    }
    let mut full = ancestor.canonicalize().ok()?;
    for part in tail.into_iter().rev() {
        full.push(part);
    }
    full.strip_prefix(canon_top).ok().map(Path::to_path_buf)
}

fn git_main_worktree(dir: &Path) -> Option<PathBuf> {
    let output = Command::new("git")
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .current_dir(dir)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    root_from_common_dir(&output.stdout)
}

fn git_worktree_top(dir: &Path) -> Option<PathBuf> {
    let output = Command::new("git")
        .args(["rev-parse", "--path-format=absolute", "--show-toplevel"])
        .current_dir(dir)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    path_from_git_stdout(&output.stdout)
}

fn root_from_common_dir(stdout: &[u8]) -> Option<PathBuf> {
    let path = path_from_git_stdout(stdout)?;
    if path.is_absolute() && path.file_name()? == ".git" {
        path.parent().map(Path::to_path_buf)
    } else {
        None
    }
}

fn path_from_git_stdout(stdout: &[u8]) -> Option<PathBuf> {
    // Strip Git's line ending while preserving spaces and native Unix path bytes.
    let bytes = stdout.strip_suffix(b"\n").unwrap_or(stdout);
    let bytes = bytes.strip_suffix(b"\r").unwrap_or(bytes);
    #[cfg(unix)]
    let path = PathBuf::from(std::ffi::OsStr::from_bytes(bytes));
    #[cfg(not(unix))]
    let path = PathBuf::from(std::str::from_utf8(bytes).ok()?);
    Some(path)
}

#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;

pub(crate) fn validate_component(value: &str) -> io::Result<()> {
    if !value.is_empty()
        && value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || byte == b'-'
                || byte == b'_'
                || (byte == b'.' && !value.ends_with('.'))
        })
    {
        return Ok(());
    }
    Err(io::Error::other(format!(
        "invalid SDK path component: {value:?}"
    )))
}

pub(crate) fn validate_sha256(value: &str) -> io::Result<()> {
    if value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err(io::Error::other(
            "SDK checksum must contain all 64 SHA-256 hex digits",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_lock_entry_for_the_cargo_target() {
        let directory = tempfile::tempdir().unwrap();
        let lock = directory.path().join("ffmpeg-sdk.lock");
        fs::write(&lock, format!(
            "cache_dir = 'cache/ffmpeg-sdk'\n[targets.aarch64-apple-darwin]\ntag = 'sdk-v7.1.5'\nurl = 'https://example.com/sdk.tar.gz'\nsha256 = '{}'\nrecipe = 'slim-v1'\n",
            "AB".repeat(32),
        )).unwrap();
        let release = SdkRelease::from_lock(&lock, "aarch64-apple-darwin").unwrap();
        assert_eq!(release.tag, "sdk-v7.1.5");
        assert_eq!(release.url, "https://example.com/sdk.tar.gz");
        assert_eq!(release.recipe, "slim-v1");
        assert_eq!(release.sha256, "ab".repeat(32));
        assert_eq!(
            release.cache_dir.as_deref(),
            Some(Path::new("cache/ffmpeg-sdk"))
        );
        assert!(SdkRelease::from_lock(&lock, "x86_64-apple-darwin").is_err());
    }

    #[test]
    fn linked_worktree_resolves_the_main_cache_root() {
        let directory = tempfile::tempdir().unwrap();
        let main = directory.path().join("main tree");
        let worktree = directory.path().join("another tree");
        let external = directory.path().join("shared-cache");
        let run = |dir: &Path, args: &[&str]| {
            let output = Command::new("git")
                .current_dir(dir)
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        fs::create_dir(&main).unwrap();
        run(&main, &["init"]);
        run(
            &main,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "--allow-empty",
                "-m",
                "test",
            ],
        );
        run(
            &main,
            &[
                "worktree",
                "add",
                "--detach",
                worktree.to_str().unwrap(),
                "HEAD",
            ],
        );
        let rel = Path::new("cache/ffmpeg-sdk");
        let expected = main.join(rel);
        fs::create_dir_all(&expected).unwrap();
        assert_eq!(
            sdk_cache_root(&worktree, rel).canonicalize().unwrap(),
            expected.canonicalize().unwrap()
        );
        assert_eq!(
            sdk_cache_root(&worktree, &worktree.join(rel))
                .canonicalize()
                .unwrap(),
            expected.canonicalize().unwrap()
        );
        assert_eq!(sdk_cache_root(&worktree, &external), external);
        assert_eq!(
            sdk_cache_root(directory.path(), rel),
            directory.path().join(rel)
        );
    }
}

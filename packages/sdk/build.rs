use std::{
    env, io,
    path::{Path, PathBuf},
};

use ffmpeg_sdk_builder::{sdk_cache_root, validate_sdk, SdkRelease};

#[cfg(not(feature = "build-from-source"))]
use ffmpeg_sdk_builder::ensure_prebuilt_sdk;

#[cfg(feature = "build-from-source")]
use ffmpeg_sdk_builder::pipeline_sdk_builder;

#[cfg(not(feature = "build-from-source"))]
const DEFAULT_SDK_TAG: &str = "sdk-v7.1.5-r2";
#[cfg(not(feature = "build-from-source"))]
const DEFAULT_RELEASE_BASE_URL: &str =
    "https://github.com/darkskygit/ffmpeg-pipeline/releases/download";

fn main() -> io::Result<()> {
    println!("cargo:rerun-if-changed=build.rs");
    for variable in [
        "FFMPEG_DIR",
        "FFMPEG_SDK_LOCK",
        "FFMPEG_SDK_CACHE_DIR",
        "FFMPEG_SDK_TAG",
        "FFMPEG_SDK_BASE_URL",
        "FFMPEG_SDK_SOURCES",
    ] {
        println!("cargo:rerun-if-env-changed={variable}");
    }

    let target = required_env("TARGET")?;
    if let Some(directory) = env::var_os("FFMPEG_DIR") {
        let directory = PathBuf::from(directory);
        validate_sdk(&directory, &target)
            .map_err(|error| io::Error::other(format!("invalid FFMPEG_DIR: {error}")))?;
        println!(
            "cargo:rerun-if-changed={}",
            directory.join("include").display()
        );
        println!("cargo:rerun-if-changed={}", directory.join("lib").display());
        return emit_sdk(&directory);
    }

    if let Some(lock) = env::var_os("FFMPEG_SDK_LOCK") {
        let lock = PathBuf::from(lock).canonicalize()?;
        println!("cargo:rerun-if-changed={}", lock.display());
        let release = SdkRelease::from_lock(&lock, &target)?;
        let root = cache_root(lock.parent().unwrap(), release.cache_dir.as_deref())?;
        let directory = release.install(&root, &target, true)?;
        return emit_cached_sdk(&directory);
    }

    #[cfg(feature = "build-from-source")]
    return build_from_source(&target);

    #[cfg(not(feature = "build-from-source"))]
    {
        let tag = env::var("FFMPEG_SDK_TAG").unwrap_or_else(|_| DEFAULT_SDK_TAG.into());
        let base_url =
            env::var("FFMPEG_SDK_BASE_URL").unwrap_or_else(|_| DEFAULT_RELEASE_BASE_URL.into());
        let root = cache_root(Path::new(env!("CARGO_MANIFEST_DIR")), None)?;
        let directory = ensure_prebuilt_sdk(&root, &target, &tag, &base_url, true)?;
        emit_cached_sdk(&directory)
    }
}

fn cache_root(project_dir: &Path, lock_cache_dir: Option<&Path>) -> io::Result<PathBuf> {
    if let Some(configured) = env::var_os("FFMPEG_SDK_CACHE_DIR") {
        return Ok(sdk_cache_root(project_dir, Path::new(&configured)));
    }
    if let Some(configured) = lock_cache_dir {
        return Ok(sdk_cache_root(project_dir, configured));
    }
    Ok(PathBuf::from(required_env("OUT_DIR")?))
}

#[cfg(feature = "build-from-source")]
fn build_from_source(target: &str) -> io::Result<()> {
    let output_dir = PathBuf::from(required_env("OUT_DIR")?);
    let sources_dir = env::var_os("FFMPEG_SDK_SOURCES")
        .map(PathBuf::from)
        .unwrap_or_else(|| output_dir.join("sources"));
    pipeline_sdk_builder(sources_dir, &output_dir)
        .verbose(true)
        .build()
        .compile()?;
    let directory = output_dir.join("ffmpeg_build");
    validate_sdk(&directory, target)?;
    emit_sdk(&directory)
}

fn emit_cached_sdk(directory: &Path) -> io::Result<()> {
    println!(
        "cargo:rerun-if-changed={}",
        directory.join(".complete").display()
    );
    emit_sdk(directory)
}

fn emit_sdk(directory: &Path) -> io::Result<()> {
    let directory = std::path::absolute(directory)?;
    println!("cargo:library={}", directory.display());
    Ok(())
}

fn required_env(name: &str) -> io::Result<String> {
    env::var(name).map_err(|_| io::Error::other(format!("Cargo did not provide {name}")))
}

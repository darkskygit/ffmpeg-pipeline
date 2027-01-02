# ffmpeg-pipeline

[![Crates.io](https://img.shields.io/crates/v/ffmpeg-pipeline.svg)](https://crates.io/crates/ffmpeg-pipeline)
[![Documentation](https://docs.rs/ffmpeg-pipeline/badge.svg)](https://docs.rs/ffmpeg-pipeline)
[![CI](https://github.com/darkskygit/ffmpeg-pipeline/actions/workflows/ffmpeg-sdk.yml/badge.svg)](https://github.com/darkskygit/ffmpeg-pipeline/actions/workflows/ffmpeg-sdk.yml)
[![License](https://img.shields.io/badge/license-AGPL--3.0--only-blue.svg)](LICENSE)

`ffmpeg-pipeline` provides composable Rust APIs for common media-processing workflows on top of [`ffmpeg-next`](https://crates.io/crates/ffmpeg-next). It operates directly through FFmpeg libraries and never invokes the `ffmpeg` command-line program.

## Features

- Decode audio and video streams as packets or frames.
- Encode audio and video with configurable codec parameters and metadata.
- Resample, reformat, and buffer audio for encoder frame requirements.
- Scale decoded video frames.
- Remux selected streams while preserving or replacing stream metadata.
- Read from files, byte buffers, or custom `Read + Seek` sources.
- Write to files, byte buffers, or custom `Write + Seek` destinations.
- Inspect stream metadata and calculate video frame counts.

## Installation

```toml
[dependencies]
ffmpeg-pipeline = "0.2"
log = "0.4"
```

The crate links FFmpeg statically. Provide a compatible FFmpeg 7.1 installation through `FFMPEG_DIR`, or enable source compilation:

```toml
[dependencies]
ffmpeg-pipeline = { version = "0.2", features = ["build-from-source"] }
```

This workspace supports static SDKs for x86-64 Windows (MSVC with `-C target-feature=+crt-static`), Intel macOS and Apple Silicon macOS. The current source recipe includes software H.264, H.265, AV1, AAC and Opus encoders. The older `sdk-v7.1.5` packages have a smaller codec set.

The workspace first checks `FFMPEG_DIR` when set. Otherwise, set `FFMPEG_SDK_LOCK` to an absolute path to a TOML lock table in the consuming repository. Each target points to one archive and its full SHA-256. For example, to pin the legacy Apple Silicon SDK:

```toml
cache_dir = "cache/ffmpeg-sdk" # optional; relative paths resolve from the main git worktree

[targets.aarch64-apple-darwin]
tag = "sdk-v7.1.5"
url = "https://github.com/darkskygit/ffmpeg-pipeline/releases/download/sdk-v7.1.5/ffmpeg-sdk-aarch64-apple-darwin.tar.gz"
sha256 = "449c26ed665b1d24464ed64ba4f4de518283770b94f0b5a468549be0af9450b8"
recipe = "legacy-7.1.5"
```

Prebuilt SDKs default to Cargo's `OUT_DIR`. Set `FFMPEG_SDK_CACHE_DIR` (or top-level `cache_dir` in `FFMPEG_SDK_LOCK`) to persist and share the cache across clean builds and linked git worktrees. Builds without a lock use `FFMPEG_SDK_TAG` or the default release. An SDK download or verification error fails the build. The `build-from-source` feature explicitly requests a source build when neither SDK override is present.

SDKs produced by the release workflow include Rust bindings under `bindings/<target>/`. The workspace can use these without bindgen, libclang, or a C feature probe when the target, `ffmpeg-sys-next` version, FFmpeg component features, enum mode, and header digest match. A platform linker is still required to link the Rust build.

Use bindgen for an older SDK such as `sdk-v7.1.5`, a custom header or feature set, or a system FFmpeg build. To build the pipeline with bindgen from this workspace, run

```sh
cargo build -p ffmpeg-pipeline -p ffmpeg-sys-next --features ffmpeg-sys-next/bindgen
```

In a consuming workspace, enable the `bindgen` feature for this `ffmpeg-sys-next` crate in `Cargo.toml`. The workspace's source-build feature already enables bindgen. Set a nonempty `FFMPEG_SYS_FORCE_BINDGEN` to regenerate bindings even when a matching bundle is available.

To generate and attach a bundle to a local SDK, set `FFMPEG_DIR` to its root and run:

```sh
FFMPEG_SYS_EXPORT_BINDINGS_DIR="$FFMPEG_DIR/bindings" cargo build --locked -p ffmpeg-sys-next --features bindgen
```

Borrow a buffered input through `audio_decoder` or `video_decoder` and a buffered output through `encoder` or `encoder_preferred`. For file contexts, use the constructors on `Decoder` and `Encoder`.

Create video parameters with `EncodeParams::video` before opening the encoder. For a second track, call `Encoder::add_preferred_stream` before writing the header. For in-memory MP4 with `+faststart`, use `output_buffer` and pass `("movflags", "+faststart")` to `write_header_with_options`. Call `Encoder::finish()` before taking the output writer to flush the codecs and write the trailer.

## Example

```rust,no_run
use ffmpeg_pipeline::{initialize, input_file, parse_stream_info};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    initialize(log::Level::Error)?;

    let input = input_file("sample.mkv")?;
    for stream in input.streams() {
        let info = parse_stream_info(&stream)?;
        println!("{}: {} ({})", stream.index(), info.get_title(), info.format);
    }

    Ok(())
}
```

Call `initialize` once before creating FFmpeg contexts. See the [API documentation](https://docs.rs/ffmpeg-pipeline) for decoding, encoding, remuxing, scaling, and custom I/O types.

## Status

The crate is under active development. The public API may change before version 1.0.

## License

Copyright © 2023–2026 DarkSky.

Licensed under the [GNU Affero General Public License, version 3 only](LICENSE).

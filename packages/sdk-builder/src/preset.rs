use std::path::Path;

use crate::{AudioCodec, Component, FFmpegBuilder, MuxerFormat, VideoCodec};

pub fn pipeline_sdk_builder(
    source_dir: impl AsRef<Path>,
    build_root: impl AsRef<Path>,
) -> FFmpegBuilder {
    FFmpegBuilder::new()
        .source_dir(source_dir)
        .build_dir(build_root)
        .with_component(Component::AOM)
        .with_component(Component::Opus)
        .with_components([Component::ZLib, Component::X264, Component::X265])
        .with_video_codecs([
            VideoCodec::MPEG1,
            VideoCodec::H264,
            VideoCodec::HEVC,
            VideoCodec::AV1,
            VideoCodec::VP9,
            VideoCodec::MPEG2,
            VideoCodec::WMV,
            VideoCodec::VC1,
        ])
        .with_audio_codecs([
            AudioCodec::Opus,
            AudioCodec::AAC,
            AudioCodec::MP3,
            AudioCodec::FLAC,
            AudioCodec::Vorbis,
            AudioCodec::PCM,
            AudioCodec::MP2,
            AudioCodec::WMA,
        ])
        .with_muxer_formats([
            MuxerFormat::Matroska,
            MuxerFormat::MP4,
            MuxerFormat::Ogg,
            MuxerFormat::MOV,
            MuxerFormat::WAV,
            MuxerFormat::IVF,
            MuxerFormat::ASF,
            MuxerFormat::MPEGPS,
            MuxerFormat::MPEGTS,
        ])
        .enable_hwaccel(false)
        .use_cache(true)
}

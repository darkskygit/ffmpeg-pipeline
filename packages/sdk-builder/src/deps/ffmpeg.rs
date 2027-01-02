//! FFmpeg 编译模块

use std::collections::HashSet;
use std::io::{Result, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::types::{AudioCodec, Component, MuxerFormat, VideoCodec};
use crate::utils;

/// FFmpeg n7.1.5 缺失的上游补丁 (名称, diff 内容), 在源码就绪后幂等应用
const FFMPEG_PATCHES: &[(&str, &str)] = &[(
    "libavcodec/hcadec: fix header parsing after 'comp' section (upstream 983a3b17e4)",
    include_str!("patches/hcadec-comp-section.patch"),
)];

pub struct FFmpegBuilder<'a> {
    /// 源码目录
    source_dir: &'a PathBuf,
    /// 输出目录
    output_dir: &'a PathBuf,
    /// 组件列表
    components: &'a HashSet<Component>,
    /// 音频编解码器
    audio_codecs: &'a HashSet<AudioCodec>,
    /// 视频编解码器
    video_codecs: &'a HashSet<VideoCodec>,
    /// 封装格式
    muxer_formats: &'a HashSet<MuxerFormat>,
    /// 是否启用 GPU 硬件加速
    enable_hwaccel: bool,
    /// 编译线程数
    job_count: usize,
    /// 是否输出详细日志
    verbose: bool,
}

impl<'a> FFmpegBuilder<'a> {
    #[expect(
        clippy::too_many_arguments,
        reason = "FFmpeg feature selection is assembled by the outer compiler and passed through explicitly"
    )]
    pub fn new(
        source_dir: &'a PathBuf,
        output_dir: &'a PathBuf,
        components: &'a HashSet<Component>,
        audio_codecs: &'a HashSet<AudioCodec>,
        video_codecs: &'a HashSet<VideoCodec>,
        muxer_formats: &'a HashSet<MuxerFormat>,
        enable_hwaccel: bool,
        job_count: usize,
        verbose: bool,
    ) -> Self {
        Self {
            source_dir,
            output_dir,
            components,
            audio_codecs,
            video_codecs,
            muxer_formats,
            enable_hwaccel,
            job_count,
            verbose,
        }
    }

    /// 获取所有平台通用的 FFmpeg 克隆过程
    fn prepare_ffmpeg_source(&self) -> Result<PathBuf> {
        let branch = "n7.1.5";
        let ffmpeg_dir = self.source_dir.join("ffmpeg");

        if !ffmpeg_dir.exists() {
            utils::clone_repository(
                "https://github.com/ffmpeg/ffmpeg",
                &ffmpeg_dir,
                Some(branch),
                None,
                self.verbose,
            )?;
        }

        self.apply_ffmpeg_patches(&ffmpeg_dir)?;

        Ok(ffmpeg_dir)
    }

    /// 幂等应用 FFMPEG_PATCHES: 反向可应用说明已打过, 正向可应用则打上, 两者都失败则报错
    fn apply_ffmpeg_patches(&self, ffmpeg_dir: &Path) -> Result<()> {
        for (name, patch) in FFMPEG_PATCHES {
            if Self::git_apply(
                ffmpeg_dir,
                patch,
                &["apply", "--ignore-space-change", "--reverse", "--check"],
            )? {
                utils::log_info(&format!("FFmpeg 补丁已存在, 跳过: {name}"), self.verbose);
                continue;
            }
            if Self::git_apply(ffmpeg_dir, patch, &["apply", "--ignore-space-change"])? {
                utils::log_info(&format!("已应用 FFmpeg 补丁: {name}"), self.verbose);
                continue;
            }
            return Err(std::io::Error::other(format!(
                "FFmpeg 补丁无法应用: {name}"
            )));
        }
        Ok(())
    }

    /// 通过 stdin 把 patch 内容喂给 git apply, 返回是否成功
    fn git_apply(ffmpeg_dir: &Path, patch: &str, args: &[&str]) -> Result<bool> {
        let mut child = Command::new("git")
            .current_dir(ffmpeg_dir)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;
        child
            .stdin
            .take()
            .expect("stdin was piped")
            .write_all(patch.as_bytes())?;
        Ok(child.wait_with_output()?.status.success())
    }

    fn configure_args(&self, platform: &str) -> Vec<String> {
        let mut args = [
            "--disable-everything",
            "--disable-programs",
            "--disable-doc",
            "--disable-network",
            "--disable-autodetect",
            "--disable-shared",
            "--disable-avfilter",
            "--disable-avdevice",
            "--disable-postproc",
            "--enable-static",
            "--enable-pic",
            "--enable-gpl",
            "--enable-small",
            "--pkg-config-flags=--static",
            "--enable-protocol=file,data,pipe",
        ]
        .map(str::to_string)
        .to_vec();

        for (component, flag) in [
            (Component::AOM, "--enable-libaom"),
            (Component::Opus, "--enable-libopus"),
            (Component::ZLib, "--enable-zlib"),
            (Component::X264, "--enable-libx264"),
            (Component::X265, "--enable-libx265"),
        ] {
            if self.components.contains(&component) {
                args.push(flag.into());
            }
        }

        let (mut decoders, mut encoders, mut parsers, mut muxers, mut demuxers) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
        for codec in self.video_codecs {
            match codec {
                VideoCodec::MPEG1 => {
                    decoders.push("mpeg1video");
                    parsers.push("mpegvideo");
                    demuxers.push("mpegvideo");
                }
                VideoCodec::MPEG2 => {
                    decoders.push("mpeg2video");
                    parsers.push("mpegvideo");
                }
                VideoCodec::H264 => {
                    decoders.push("h264");
                    parsers.push("h264");
                    if self.components.contains(&Component::X264) {
                        encoders.extend(["libx264", "libx264rgb"]);
                    }
                    if self.enable_hwaccel && platform == "macos" {
                        encoders.push("h264_videotoolbox");
                    }
                }
                VideoCodec::HEVC => {
                    decoders.push("hevc");
                    parsers.push("hevc");
                    if self.components.contains(&Component::X265) {
                        encoders.push("libx265");
                    }
                    if self.enable_hwaccel && platform == "macos" {
                        encoders.push("hevc_videotoolbox");
                    }
                }
                VideoCodec::AV1 if self.components.contains(&Component::AOM) => {
                    decoders.push("libaom_av1");
                    encoders.push("libaom_av1");
                    parsers.push("av1");
                    demuxers.push("ivf");
                }
                VideoCodec::AV1 => (),
                VideoCodec::VP9 => {
                    decoders.push("vp9");
                    parsers.push("vp9");
                }
                VideoCodec::WMV => decoders.extend(["wmv1", "wmv2", "wmv3"]),
                VideoCodec::VC1 => {
                    decoders.push("vc1");
                    parsers.push("vc1");
                }
            }
        }

        for codec in self.audio_codecs {
            match codec {
                AudioCodec::Opus => {
                    decoders.extend(["opus", "libopus"]);
                    encoders.push("libopus");
                    parsers.push("opus");
                }
                AudioCodec::AAC => {
                    decoders.push("aac");
                    encoders.push("aac");
                    parsers.push("aac");
                    demuxers.push("aac");
                    if self.enable_hwaccel && platform == "macos" {
                        encoders.push("aac_at");
                    }
                }
                AudioCodec::MP2 => {
                    decoders.push("mp2");
                    parsers.push("mpegaudio");
                }
                AudioCodec::MP3 => {
                    decoders.push("mp3");
                    parsers.push("mpegaudio");
                    demuxers.push("mp3");
                }
                AudioCodec::FLAC => {
                    decoders.push("flac");
                    parsers.push("flac");
                    demuxers.push("flac");
                }
                AudioCodec::Vorbis => decoders.push("vorbis"),
                AudioCodec::PCM => decoders.extend([
                    "pcm_s16le",
                    "pcm_s24le",
                    "pcm_s32le",
                    "pcm_f32le",
                    "pcm_f64le",
                    "pcm_u8",
                ]),
                AudioCodec::WMA => decoders.extend(["wmav1", "wmav2"]),
            }
        }

        // CRI HCA 音频 (仅解码, 无外部依赖)
        decoders.push("hca");

        for format in self.muxer_formats {
            let (muxer, demuxer) = match format {
                MuxerFormat::Matroska => ("matroska", "matroska"),
                MuxerFormat::MP4 => ("mp4", "mov"),
                MuxerFormat::WebM => ("webm", "matroska"),
                MuxerFormat::Ogg => ("ogg", "ogg"),
                MuxerFormat::MOV => ("mov", "mov"),
                MuxerFormat::WAV => ("wav", "wav"),
                MuxerFormat::IVF => ("ivf", "ivf"),
                MuxerFormat::ASF => ("asf", "asf"),
                MuxerFormat::MPEGPS => ("mpeg", "mpegps"),
                MuxerFormat::MPEGTS => ("mpegts", "mpegts"),
            };
            muxers.push(muxer);
            demuxers.push(demuxer);
        }
        // CRI HCA 容器 (仅解码, 无外部依赖)
        demuxers.push("hca");
        for (kind, mut names) in [
            ("parser", parsers),
            ("decoder", decoders),
            ("encoder", encoders),
            ("muxer", muxers),
            ("demuxer", demuxers),
        ] {
            names.sort_unstable();
            names.dedup();
            if !names.is_empty() {
                args.push(format!("--enable-{kind}={}", names.join(",")));
            }
        }

        if self.enable_hwaccel {
            match platform {
                "macos" => args.extend([
                    "--enable-audiotoolbox",
                    "--enable-videotoolbox",
                    "--enable-hwaccel=h264_videotoolbox,hevc_videotoolbox",
                ].map(str::to_string)),
                "windows" => args.push("--enable-hwaccel=h264_d3d11va,h264_d3d11va2,h264_dxva2,hevc_d3d11va,hevc_d3d11va2,hevc_dxva2,av1_d3d11va,av1_d3d11va2,av1_dxva2".into()),
                "linux" => args.push("--enable-hwaccel=h264_vaapi,hevc_vaapi".into()),
                _ => (),
            }
        }
        args
    }

    pub fn build(&self) -> Result<()> {
        let source = self.prepare_ffmpeg_source()?;
        let args = self.configure_args(std::env::consts::OS);
        #[cfg(not(target_os = "windows"))]
        {
            let configured = Command::new("./configure")
                .current_dir(&source)
                .env("PKG_CONFIG_PATH", self.output_dir.join("lib/pkgconfig"))
                .arg(format!("--prefix={}", self.output_dir.display()))
                .args(&args)
                .output();
            if let Ok(output) = &configured {
                if !output.status.success() {
                    if let Ok(log) = std::fs::read_to_string(source.join("ffbuild/config.log")) {
                        eprintln!(
                            "{}",
                            log.lines()
                                .rev()
                                .take(45)
                                .collect::<Vec<_>>()
                                .into_iter()
                                .rev()
                                .collect::<Vec<_>>()
                                .join("\n")
                        );
                    }
                }
            }
            utils::handle_command_output(configured, "configure FFmpeg")?;
            utils::make_install(&source, self.job_count, "FFmpeg")?;
        }
        #[cfg(target_os = "windows")]
        {
            let prefix = utils::msys_path(self.output_dir);
            let script = format!(
                "export PKG_CONFIG_PATH='{prefix}/lib/pkgconfig'\n\
                 cd '{}'\n\
                 ./configure --prefix='{prefix}' --arch=x86_64 --target-os=win64 \
                 --toolchain=msvc --pkg-config=pkg-config --extra-cflags=-MT {} || {{ tail -n 60 ffbuild/config.log; exit 1; }}\n\
                 make -j{}\nmake install\n",
                utils::msys_path(&source), args.join(" "), self.job_count,
            );
            utils::run_msys_script(
                &self.output_dir.join("_build/ffmpeg"),
                self.output_dir,
                &script,
                "FFmpeg",
            )?;
        }
        // A cached build from a previous recipe may have installed these.
        for library in ["avdevice", "avfilter", "postproc"] {
            for name in [
                format!("lib{library}.a"),
                format!("{library}.lib"),
                format!("lib{library}.lib"),
                format!("pkgconfig/lib{library}.pc"),
            ] {
                let file = self.output_dir.join("lib").join(name);
                if file.is_file() {
                    std::fs::remove_file(file)?;
                }
            }
            let header_dir = self
                .output_dir
                .join("include")
                .join(format!("lib{library}"));
            if header_dir.is_dir() {
                std::fs::remove_dir_all(header_dir)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pipeline_recipe_enables_the_same_software_stack_on_all_targets() {
        let root = PathBuf::from("test");
        let compiler = crate::pipeline_sdk_builder(&root, &root).build();
        let builder = FFmpegBuilder::new(
            &root,
            &root,
            &compiler.components,
            &compiler.audio_codecs,
            &compiler.video_codecs,
            &compiler.muxer_formats,
            compiler.enable_hwaccel,
            1,
            false,
        );
        let args = builder.configure_args("macos");
        assert_eq!(args, builder.configure_args("windows"));
        for (key, names) in [
            (
                "encoder",
                &[
                    "aac",
                    "libopus",
                    "libx264",
                    "libx264rgb",
                    "libx265",
                    "libaom_av1",
                ][..],
            ),
            (
                "decoder",
                &[
                    "h264",
                    "hevc",
                    "vp9",
                    "libaom_av1",
                    "wmv1",
                    "wmv2",
                    "wmv3",
                    "vc1",
                    "mpeg1video",
                    "mpeg2video",
                    "wmav1",
                    "wmav2",
                    "mp2",
                    "mp3",
                    "flac",
                    "vorbis",
                    "opus",
                    "aac",
                    "hca",
                ][..],
            ),
            (
                "muxer",
                &[
                    "matroska", "mp4", "mov", "ogg", "wav", "ivf", "asf", "mpeg", "mpegts",
                ][..],
            ),
            (
                "demuxer",
                &[
                    "matroska", "mov", "ogg", "wav", "ivf", "asf", "mpegps", "mpegts", "hca",
                ][..],
            ),
            ("parser", &["av1", "mpegvideo"][..]),
        ] {
            let values = args
                .iter()
                .find_map(|arg| arg.strip_prefix(&format!("--enable-{key}=")))
                .unwrap();
            for name in names {
                assert!(
                    values.split(',').any(|value| value == *name),
                    "missing {key} {name}"
                );
            }
        }
        for disabled in [
            "--disable-avfilter",
            "--disable-avdevice",
            "--disable-postproc",
            "--disable-programs",
        ] {
            assert!(args.iter().any(|arg| arg == disabled));
        }
    }

    #[test]
    fn apply_ffmpeg_patches_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let hcadec = dir.path().join("libavcodec/hcadec.c");
        std::fs::create_dir_all(hcadec.parent().unwrap()).unwrap();
        std::fs::write(
            &hcadec,
            "        c->base_band_count     = bytestream2_get_byteu(gb);\n\
             \x20       c->stereo_band_count   = bytestream2_get_byte (gb);\n\
             \x20       c->bands_per_hfr_group = bytestream2_get_byte (gb);\n\
             \x20   } else if (chunk == MKBETAG('d', 'e', 'c', 0)) {\n\
             \x20       bytestream2_skipu(gb, 2);\n\
             \x20       bytestream2_skipu(gb, 1);\n",
        )
        .unwrap();

        let root = PathBuf::from("test");
        let compiler = crate::pipeline_sdk_builder(&root, &root).build();
        let builder = FFmpegBuilder::new(
            &root,
            &root,
            &compiler.components,
            &compiler.audio_codecs,
            &compiler.video_codecs,
            &compiler.muxer_formats,
            compiler.enable_hwaccel,
            1,
            false,
        );

        builder.apply_ffmpeg_patches(dir.path()).unwrap();
        let once = std::fs::read_to_string(&hcadec).unwrap();
        assert_eq!(once.matches("bytestream2_skipu(gb, 2);").count(), 2);

        builder.apply_ffmpeg_patches(dir.path()).unwrap();
        assert_eq!(std::fs::read_to_string(&hcadec).unwrap(), once);
    }
}

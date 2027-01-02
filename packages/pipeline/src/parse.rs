use super::*;
use ffmpeg_next::{media::Type as MediaType, sys, Packet, Stream};

fn adjust_precision_of_ratio(numerator: f64, denominator: f64) -> f64 {
    let ratio = numerator / denominator;

    match (ratio * 100.0).round() as u64 {
        0 => (ratio * 10000.0).round() / 10000.0,
        v if v % 100 != 0 => (ratio * 100.0).round() / 100.0,
        v if v % (100 * 1000) != 0 => ratio.round(),
        _ => (ratio / 1000.0).round() * 1000.0,
    }
}

pub fn parse_stream_info(stream: &Stream) -> FFmpegResult<VideoInfo> {
    let mut info = VideoInfo::default();

    info = info.stream(stream.index() as u16);

    let rate = stream.avg_frame_rate();
    let fps = adjust_precision_of_ratio(rate.numerator().into(), rate.denominator().into());
    if fps.is_normal() && fps.is_sign_positive() {
        info.fps = Some(fps);
    }

    let parameters = stream.parameters();
    info.format = match parameters.id().name() {
        "h264" => StreamFormat::H264,
        "hevc" => StreamFormat::HEVC,
        "av1" => StreamFormat::AV1,
        format @ "png" => StreamFormat::Other(format.into()),
        _ => StreamFormat::Other("Unknown".into()),
    };
    info = info.stream_type(
        match parameters.medium() {
            MediaType::Video => "Video",
            MediaType::Audio => "Audio",
            MediaType::Data => "Data",
            MediaType::Subtitle => "Subtitle",
            MediaType::Attachment => "Attachment",
            MediaType::Unknown => "Unknown",
        }
        .to_string(),
    );

    if parameters.medium() == MediaType::Video {
        let codec = unsafe { &*parameters.as_ptr() };
        info.size = info
            .size
            .width(codec.width as isize)
            .height(codec.height as isize);
        info.pixel = pixel_from_codecpar(codec.format);
    }

    for (key, val) in stream.metadata().iter().filter(|(k, _)| *k != "language") {
        info = info.insert(key.to_string(), val.to_string());
    }

    Ok(info)
}

fn pixel_from_codecpar(format: i32) -> VideoPixel {
    // AVCodecParameters.format is an int and may be unknown. Only convert a
    // pixel format returned by FFmpeg itself to the Rust enum.
    unsafe {
        let mut descriptor = sys::av_pix_fmt_desc_next(std::ptr::null());
        while !descriptor.is_null() {
            let pixel = sys::av_pix_fmt_desc_get_id(descriptor);
            if pixel as i32 == format {
                return pixel.into();
            }
            descriptor = sys::av_pix_fmt_desc_next(descriptor);
        }
    }
    VideoPixel::None
}

pub fn parse_video_group(path: &Path, frame_calc: FrameCalculation) -> FFmpegResult<VideoGroups> {
    let mut groups = VideoGroups::default();

    for stream in input_file(path)?.streams() {
        let mut info = parse_stream_info(&stream)?;

        if info.stream_type == "Video" {
            let ts = Instant::now();

            if !matches!(frame_calc, FrameCalculation::Skip) {
                info.frames = parse_video_stream_frame_count(path, info.stream, frame_calc)?;
            }

            if cfg!(not(debug_assertions)) {
                info.cost = ts.elapsed();
            }
        }

        groups.insert(info.get_title(), info);
    }

    Ok(groups)
}

pub fn parse_video_stream_frame_count(
    path: &Path,
    stream_index: u16,
    frame_calc: FrameCalculation,
) -> FFmpegResult<Option<u64>> {
    if matches!(frame_calc, FrameCalculation::Skip) {
        return Ok(None);
    }
    let mut input = input_file(path)?;
    let index = stream_index as usize;
    if input.stream(index).is_none() {
        return Ok(None);
    }
    let mut frames = 0;
    if matches!(frame_calc, FrameCalculation::Full) {
        for frame in Decoder::new_with_video(&mut input, index, FrameProcess::Decode)? {
            frame?;
            frames += 1;
        }
    } else {
        loop {
            let mut packet = Packet::empty();
            match packet.read(&mut input) {
                Ok(()) => frames += u64::from(packet.stream() == index),
                Err(ffmpeg_next::Error::Eof) => break,
                Err(error) => return Err(error.into()),
            }
        }
    }
    Ok(Some(frames))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_video_groups() {
        assert_eq!(adjust_precision_of_ratio(30_000.0, 1_001.0), 29.97);
        assert_eq!(adjust_precision_of_ratio(24.0, 1.0), 24.0);
    }

    #[test]
    fn video_metadata_uses_codec_parameters_without_opening_a_decoder() {
        let input = input_buffer_with_format(crate::tests::encoded_ivf(1), "ivf").unwrap();
        let stream = input.as_ref().stream(0).unwrap();
        unsafe {
            let mut params = stream.parameters();
            let params = &mut *params.as_mut_ptr();
            params.codec_type = sys::AVMediaType::AVMEDIA_TYPE_VIDEO;
            params.codec_id = sys::AVCodecID::AV_CODEC_ID_NONE;
            params.format = -1;
            params.width = 64;
            params.height = 48;
        }
        let info = parse_stream_info(&stream).unwrap();
        assert_eq!((info.size.width, info.size.height), (64, 48));
        assert_eq!(info.pixel, VideoPixel::None);
    }

    #[test]
    fn test_frame_counting() {
        initialize(log::Level::Error).unwrap();
        let path =
            std::env::temp_dir().join(format!("ffmpeg-pipeline-parse-{}.ivf", std::process::id()));
        std::fs::write(&path, crate::tests::encoded_ivf(3)).unwrap();
        assert_eq!(
            parse_video_stream_frame_count(&path, 0, FrameCalculation::Fast).unwrap(),
            Some(3)
        );
        let groups = parse_video_group(&path, FrameCalculation::Full).unwrap();
        std::fs::remove_file(path).unwrap();
        assert_eq!(groups.len(), 1);
        let stream = groups.values().next().unwrap();
        assert_eq!(stream.stream_type, "Video");
        assert_eq!(stream.frames, Some(3));
    }
}

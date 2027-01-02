use ffmpeg_pipeline::*;
use std::{
    cell::Cell,
    io::{self, Cursor, Seek, SeekFrom, Write},
    rc::Rc,
};

const WIDTH: u32 = 64;
const HEIGHT: u32 = 48;
const FRAMES: usize = 5;

fn has_codec(name: &str, available: bool) -> bool {
    if !available {
        assert!(
            std::env::var_os("FFMPEG_REQUIRE_PIPELINE_SDK").is_none(),
            "required codec {name} is missing"
        );
        eprintln!("current SDK has no {name}; requires the software SDK recipe");
    }
    available
}

fn rgb(x: usize, y: usize, i: usize) -> [u8; 3] {
    [
        (x * 7 + i * 5) as u8,
        (x + y * 9) as u8,
        (y * 7 + i * 11) as u8,
    ]
}

#[test]
fn x264rgb_matroska_preserves_every_rgb_component() {
    if !has_codec(
        "libx264rgb",
        ffmpeg_next::encoder::find_by_name("libx264rgb").is_some(),
    ) {
        return;
    }
    let mut output = output_buffer("matroska").unwrap();
    let params = EncodeParams::video(WIDTH, HEIGHT, VideoPixel::GBRP, (1, 25).into())
        .with_video_options(&[("crf", "0")]);
    let mut encoder = output
        .encoder_preferred(CodecId::H264, &["libx264rgb"], params)
        .unwrap();
    encoder.write_header().unwrap();
    for i in 0..FRAMES {
        let mut frame = VideoFrame::new(VideoPixel::GBRP, WIDTH, HEIGHT);
        frame.set_pts(Some(i as i64));
        for (plane, channel) in [1, 2, 0].into_iter().enumerate() {
            let stride = frame.stride(plane);
            let data = frame.data_mut(plane);
            for y in 0..HEIGHT as usize {
                for x in 0..WIDTH as usize {
                    data[y * stride + x] = rgb(x, y, i)[channel];
                }
            }
        }
        encoder.send_frame(&StreamFrame::Video(frame)).unwrap();
        encoder.encode_frame().unwrap();
    }
    encoder.finish().unwrap();

    let mut input =
        input_buffer(output.into_inner::<Cursor<Vec<u8>>>().unwrap().into_inner()).unwrap();
    let mut decoder = input.video_decoder(0, FrameProcess::Decode).unwrap();
    let mut scaler =
        Scaler::new(&FrameSize::default(), VideoPixel::None, VideoPixel::RGB24).unwrap();
    assert_eq!(decoder.time_base(), (1, 1000).into());
    let mut frames = 0;
    for (i, frame) in decoder.by_ref().enumerate() {
        let Frame::Frame(StreamFrame::Video(frame)) = frame.unwrap() else {
            panic!("expected video")
        };
        assert_eq!(frame.pts(), Some(i as i64 * 40));
        let frame = scaler.scale_frame(&frame).unwrap();
        for y in 0..HEIGHT as usize {
            let row = &frame.data(0)[y * frame.stride(0)..][..WIDTH as usize * 3];
            for (x, pixel) in row.chunks_exact(3).enumerate() {
                assert_eq!(pixel, rgb(x, y, i));
            }
        }
        frames += 1;
    }
    assert_eq!(frames, FRAMES);
}

fn yuv_frame(pixel: VideoPixel, i: usize, luma: u8) -> VideoFrame {
    let mut frame = VideoFrame::new(pixel, WIDTH, HEIGHT);
    frame.set_pts(Some(i as i64));
    for plane in 0..frame.planes() {
        let value = if plane == 0 { luma } else { 128 };
        if matches!(pixel, VideoPixel::YUV444P10LE | VideoPixel::GRAY10LE) {
            for sample in frame.data_mut(plane).chunks_exact_mut(2) {
                sample.copy_from_slice(&(u16::from(value) * 4).to_le_bytes());
            }
        } else {
            frame.data_mut(plane).fill(value);
        }
    }
    frame
}

#[test]
fn video_software_profiles_roundtrip_with_alpha_track() {
    let cases = [
        (
            "libx264",
            CodecId::H264,
            VideoPixel::YUV420P,
            "mp4",
            &[("preset", "ultrafast")][..],
        ),
        (
            "libx265",
            CodecId::HEVC,
            VideoPixel::YUV420P,
            "matroska",
            &[
                ("preset", "ultrafast"),
                ("x265-params", "pools=none:frame-threads=1"),
            ][..],
        ),
        (
            "libx265",
            CodecId::HEVC,
            VideoPixel::YUV444P10LE,
            "mp4",
            &[
                ("preset", "ultrafast"),
                ("x265-params", "pools=none:frame-threads=1"),
            ][..],
        ),
        (
            "libaom-av1",
            CodecId::AV1,
            VideoPixel::YUV444P10LE,
            "matroska",
            &[("cpu-used", "8"), ("crf", "20")][..],
        ),
    ];
    for (name, id, pixel, format, options) in cases {
        if !has_codec(name, ffmpeg_next::encoder::find_by_name(name).is_some()) {
            continue;
        }

        let mut output = output_buffer(format).unwrap();
        let alpha_pixel = if pixel == VideoPixel::YUV444P10LE {
            VideoPixel::GRAY10LE
        } else {
            VideoPixel::GRAY8
        };
        let params = |pixel| {
            EncodeParams::video(WIDTH, HEIGHT, pixel, (1, 25).into()).with_video_options(options)
        };
        let mut encoder = output
            .encoder_preferred(id, &[name], params(pixel))
            .unwrap();
        let alpha = encoder
            .add_preferred_stream(id, &[name], params(alpha_pixel))
            .unwrap();
        encoder
            .set_stream_metadata(alpha, "title", "test:alpha")
            .unwrap();
        encoder
            .set_stream_metadata(alpha, "handler_name", "test:alpha")
            .unwrap();
        if format == "mp4" {
            encoder
                .write_header_with_options(&[("movflags", "+faststart")])
                .unwrap();
        } else {
            encoder.write_header().unwrap();
        }
        for i in 0..FRAMES {
            encoder
                .send_frame(&StreamFrame::Video(yuv_frame(pixel, i, 49)))
                .unwrap();
            encoder
                .send_stream_frame(alpha, &StreamFrame::Video(yuv_frame(alpha_pixel, i, 150)))
                .unwrap();
            encoder.encode_frame().unwrap();
        }
        encoder.finish().unwrap();
        let bytes = output.into_inner::<Cursor<Vec<u8>>>().unwrap().into_inner();
        if format == "mp4" {
            let mut boxes = Vec::new();
            let mut offset = 0;
            while offset < bytes.len() {
                let length =
                    u32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap()) as usize;
                assert!(length >= 8 && offset + length <= bytes.len());
                boxes.push(&bytes[offset + 4..offset + 8]);
                offset += length;
            }
            assert!(
                boxes.iter().position(|kind| *kind == b"moov").unwrap()
                    < boxes.iter().position(|kind| *kind == b"mdat").unwrap()
            );
        }
        for (track, expected_luma) in [(0, 49_u16), (alpha, 150)] {
            let mut input = input_buffer(bytes.clone()).unwrap();
            assert_eq!(input.as_ref().nb_streams(), 2);
            if track == alpha {
                let stream = input.as_ref().stream(track).unwrap();
                let key = if format == "mp4" {
                    "handler_name"
                } else {
                    "title"
                };
                assert_eq!(stream.metadata().get(key), Some("test:alpha"));
            }
            let mut frames = 0;
            for frame in input.video_decoder(track, FrameProcess::Decode).unwrap() {
                let Frame::Frame(StreamFrame::Video(frame)) = frame.unwrap() else {
                    panic!("expected video")
                };
                if track != alpha {
                    assert_eq!(frame.format(), pixel);
                } else {
                    assert!(
                        matches!(
                            frame.format(),
                            VideoPixel::GRAY8
                                | VideoPixel::GRAY10LE
                                | VideoPixel::YUV420P
                                | VideoPixel::YUV420P10LE
                        ),
                        "{name} {format} alpha decoded as {:?}",
                        frame.format()
                    );
                }
                assert_eq!((frame.width(), frame.height()), (WIDTH, HEIGHT));
                let luma = if pixel == VideoPixel::YUV444P10LE {
                    u16::from_le_bytes(frame.data(0)[..2].try_into().unwrap()) / 4
                } else {
                    u16::from(frame.data(0)[0])
                };
                assert!(luma.abs_diff(expected_luma) <= 5, "{name} {format}: {luma}");
                frames += 1;
            }
            assert_eq!(frames, FRAMES, "{name} {format}");
        }
    }
}

#[test]
fn audio_fifo_tail_roundtrips_through_ogg_opus() {
    if !has_codec(
        "Opus decoder",
        ffmpeg_next::decoder::find(CodecId::OPUS).is_some(),
    ) {
        return;
    }
    const SAMPLES: usize = 6_403;
    let format = Sample::F32(SampleType::Packed);
    let mut output = output_buffer("ogg").unwrap();
    let mut encoder = output
        .encoder_preferred(
            CodecId::OPUS,
            &["libopus"],
            EncodeParams::audio(ChannelLayout::MONO, 48_000).with_vbr(true),
        )
        .unwrap();
    encoder.write_header().unwrap();
    let source = AudioSpec::new(ChannelLayout::MONO, format, 44_100);
    let mut buffer = AutoAudioBuffer::new(&source, &encoder).unwrap();
    let mut written = Vec::new();
    let mut encode = |frame: AudioFrame| {
        written.push((frame.pts().unwrap(), frame.samples()));
        encoder.send_frame(&StreamFrame::Audio(frame))?;
        encoder.encode_frame()
    };
    for start in (0..SAMPLES).step_by(377) {
        let mut frame = AudioFrame::new(format, (SAMPLES - start).min(377), ChannelLayout::MONO);
        frame.set_rate(44_100);
        frame.set_pts(Some(start as i64));
        for (offset, sample) in frame.plane_mut::<f32>(0).iter_mut().enumerate() {
            *sample =
                (std::f32::consts::TAU * 450.0 * (start + offset) as f32 / 44_100.0).sin() * 0.35;
        }
        buffer.add_frame(&frame).unwrap();
        buffer.recv_frames(&mut encode).unwrap();
    }
    buffer.flush().unwrap();
    buffer.recv_frames(&mut encode).unwrap();
    encoder.finish().unwrap();
    let expected = (SAMPLES * 48_000).div_ceil(44_100);
    assert_eq!(
        written.iter().map(|(_, samples)| samples).sum::<usize>(),
        expected
    );
    assert!(written.windows(2).all(|f| f[0].0 + f[0].1 as i64 == f[1].0));
    assert!(written.last().unwrap().1 < written.first().unwrap().1);

    let mut input =
        input_buffer(output.into_inner::<Cursor<Vec<u8>>>().unwrap().into_inner()).unwrap();
    let decoder = input.audio_decoder(0, FrameProcess::Decode).unwrap();
    let destination = AudioSpec::new(ChannelLayout::MONO, format, 48_000);
    let mut buffer = AutoAudioBuffer::new(&decoder, &destination).unwrap();
    let mut decoded = Vec::new();
    let mut collect = |frame: AudioFrame| {
        decoded.extend_from_slice(frame.plane::<f32>(0));
        Ok(())
    };
    for frame in decoder {
        let Frame::Frame(StreamFrame::Audio(frame)) = frame.unwrap() else {
            panic!("expected audio")
        };
        buffer.add_frame(&frame).unwrap();
        buffer.recv_frames(&mut collect).unwrap();
    }
    buffer.flush().unwrap();
    buffer.recv_frames(&mut collect).unwrap();
    assert_eq!(decoded.len(), expected);
    let squared_error: f32 = decoded
        .iter()
        .enumerate()
        .map(|(i, &sample)| {
            let reference = (std::f32::consts::TAU * 450.0 * i as f32 / 48_000.0).sin() * 0.35;
            (sample - reference).powi(2)
        })
        .sum();
    let rmse = (squared_error / decoded.len() as f32).sqrt();
    assert!(rmse < 0.05, "Opus PCM RMSE {rmse}");
    eprintln!(
        "resampled/decoded {expected} samples, final frame {}, Opus PCM RMSE {rmse}",
        written.last().unwrap().1
    );
}

#[test]
fn finish_propagates_a_buffered_writer_error() {
    struct FailingWriter(Cursor<Vec<u8>>, Rc<Cell<bool>>);
    impl Seek for FailingWriter {
        fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
            self.0.seek(position)
        }
    }
    impl Write for FailingWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.1.get() {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            self.0.write(bytes)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let fail = Rc::new(Cell::new(false));
    let mut output =
        output_writer(FailingWriter(Cursor::new(Vec::new()), fail.clone()), "ogg").unwrap();
    let mut encoder = output
        .encoder_preferred(
            CodecId::OPUS,
            &["libopus"],
            EncodeParams::audio(ChannelLayout::MONO, 48_000),
        )
        .unwrap();
    encoder.write_header().unwrap();
    let StreamEncoder::Audio(codec) = encoder.get_encoder() else {
        panic!("expected audio")
    };
    let mut frame = AudioFrame::new(
        codec.format(),
        codec.frame_size() as usize,
        codec.channel_layout(),
    );
    frame.set_pts(Some(0));
    frame.set_rate(codec.rate());
    frame.data_mut(0).fill(0);
    encoder.send_frame(&StreamFrame::Audio(frame)).unwrap();
    fail.set(true);
    assert_eq!(
        encoder.finish().unwrap_err(),
        FFmpegError::FFmpeg(ffmpeg_next::Error::Other {
            errno: ffmpeg_next::error::EPIPE
        })
    );
}

#[test]
fn faststart_finish_reports_readback_failure() {
    use std::io::Read;

    #[derive(Clone, Copy)]
    enum Fault {
        Read,
        EarlyEof,
        RestorePosition,
    }

    struct FaultyReadback {
        bytes: Cursor<Vec<u8>>,
        fault: Fault,
        reading: bool,
    }

    impl Read for FaultyReadback {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            match self.fault {
                Fault::Read => Err(io::ErrorKind::BrokenPipe.into()),
                Fault::EarlyEof => Ok(0),
                Fault::RestorePosition => {
                    self.reading = true;
                    self.bytes.read(buffer)
                }
            }
        }
    }

    impl Seek for FaultyReadback {
        fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
            if self.reading {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            self.bytes.seek(position)
        }
    }

    impl Write for FaultyReadback {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.bytes.write(bytes)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    if !has_codec(
        "libx264",
        ffmpeg_next::encoder::find_by_name("libx264").is_some(),
    ) {
        return;
    }
    for (fault, errno) in [
        (Fault::Read, ffmpeg_next::error::EPIPE),
        (Fault::EarlyEof, ffmpeg_next::error::EIO),
        (Fault::RestorePosition, ffmpeg_next::error::EPIPE),
    ] {
        let writer = FaultyReadback {
            bytes: Cursor::new(Vec::new()),
            fault,
            reading: false,
        };
        let mut output = BufferedOutput::from_read_writer(writer, "mp4").unwrap();
        let params = EncodeParams::video(WIDTH, HEIGHT, VideoPixel::YUV420P, (1, 25).into());
        let mut encoder = output
            .encoder_preferred(CodecId::H264, &["libx264"], params)
            .unwrap();
        encoder
            .write_header_with_options(&[("movflags", "+faststart")])
            .unwrap();
        encoder
            .send_frame(&StreamFrame::Video(yuv_frame(VideoPixel::YUV420P, 0, 49)))
            .unwrap();
        assert_eq!(
            encoder.finish().unwrap_err(),
            FFmpegError::FFmpeg(ffmpeg_next::Error::Other { errno })
        );
    }
}

#[test]
fn video_encoder_rejects_incompatible_frames_before_conversion() {
    if !has_codec(
        "libx264rgb",
        ffmpeg_next::encoder::find_by_name("libx264rgb").is_some(),
    ) {
        return;
    }
    let mut output = output_buffer("matroska").unwrap();
    let params = EncodeParams::video(WIDTH, HEIGHT, VideoPixel::GBRP, (1, 25).into());
    let mut encoder = output
        .encoder_preferred(CodecId::H264, &["libx264rgb"], params)
        .unwrap();
    for frame in [
        VideoFrame::empty(),
        VideoFrame::new(VideoPixel::GBRP, WIDTH / 2, HEIGHT),
        VideoFrame::new(VideoPixel::YUV420P, WIDTH, HEIGHT),
    ] {
        assert_eq!(
            encoder.send_frame(&StreamFrame::Video(frame)).unwrap_err(),
            FFmpegError::FFmpeg(ffmpeg_next::Error::InvalidData)
        );
    }
}

#[test]
fn audio_encoder_rejects_incompatible_pcm_frames() {
    let mut output = output_buffer("ogg").unwrap();
    let mut encoder = output
        .encoder_preferred(
            CodecId::OPUS,
            &["libopus"],
            EncodeParams::audio(ChannelLayout::MONO, 48_000),
        )
        .unwrap();
    let StreamEncoder::Audio(codec) = encoder.get_encoder() else {
        panic!("expected audio")
    };
    let (format, samples, layout, rate) = (
        codec.format(),
        codec.frame_size() as usize,
        codec.channel_layout(),
        codec.rate(),
    );
    for (format, layout, rate) in [
        (Sample::I32(SampleType::Planar), layout, rate),
        (format, ChannelLayout::STEREO, rate),
        (format, layout, 44_100),
    ] {
        let mut frame = AudioFrame::new(format, samples, layout);
        frame.set_rate(rate);
        assert_eq!(
            encoder.send_frame(&StreamFrame::Audio(frame)).unwrap_err(),
            FFmpegError::FFmpeg(ffmpeg_next::Error::InvalidData)
        );
    }
    assert_eq!(
        encoder
            .send_frame(&StreamFrame::Audio(AudioFrame::empty()))
            .unwrap_err(),
        FFmpegError::FFmpeg(ffmpeg_next::Error::InvalidData)
    );
}

#[test]
fn mp4_finish_reports_trailer_seek_failure() {
    check_mp4_trailer_seek_failure(false);
}

#[test]
fn mp4_finish_reports_trailer_seek_failure_after_faststart_readback() {
    check_mp4_trailer_seek_failure(true);
}

fn check_mp4_trailer_seek_failure(faststart: bool) {
    use std::io::Read;

    struct TrailerWriter {
        bytes: Cursor<Vec<u8>>,
        faststart: bool,
        readback: bool,
        shifted: bool,
        failed: Rc<Cell<bool>>,
    }

    impl Read for TrailerWriter {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let size = self.bytes.read(buffer)?;
            self.readback |= size > 0;
            Ok(size)
        }
    }

    impl Write for TrailerWriter {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            self.shifted |= self.readback && !buffer.is_empty();
            self.bytes.write(buffer)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.bytes.flush()
        }
    }

    impl Seek for TrailerWriter {
        fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
            if let SeekFrom::Start(target) = position {
                let data = self.bytes.get_ref();
                let patch_mdat =
                    data.get(target as usize + 4..target as usize + 8) == Some(b"mdat".as_slice());
                // After moving mdat, the muxer returns to the end of ftyp to write moov.
                let write_front_moov = self.shifted
                    && data.get(4..8) == Some(b"ftyp".as_slice())
                    && u64::from(u32::from_be_bytes(data[..4].try_into().unwrap())) == target;
                if target < self.bytes.position()
                    && ((!self.faststart && patch_mdat) || (self.faststart && write_front_moov))
                {
                    self.failed.set(true);
                    return Err(io::ErrorKind::BrokenPipe.into());
                }
            }
            self.bytes.seek(position)
        }
    }

    if !has_codec(
        "libx264",
        ffmpeg_next::encoder::find_by_name("libx264").is_some(),
    ) {
        return;
    }

    let failed = Rc::new(Cell::new(false));
    let mut output = BufferedOutput::from_read_writer(
        TrailerWriter {
            bytes: Cursor::new(Vec::new()),
            faststart,
            readback: false,
            shifted: false,
            failed: failed.clone(),
        },
        "mp4",
    )
    .unwrap();
    let params = EncodeParams::video(WIDTH, HEIGHT, VideoPixel::YUV444P, (1, 25).into())
        .with_video_options(&[("crf", "0"), ("preset", "ultrafast")]);
    let mut encoder = output
        .encoder_preferred(CodecId::H264, &["libx264"], params)
        .unwrap();
    if faststart {
        encoder
            .write_header_with_options(&[("movflags", "+faststart")])
            .unwrap();
    } else {
        encoder.write_header().unwrap();
    }

    // Make mdat larger than AVIO's write buffer so the trailer has to seek on the writer.
    let mut frame = yuv_frame(VideoPixel::YUV444P, 0, 0);
    let mut seed = 1_u32;
    for plane in 0..frame.planes() {
        for sample in frame.data_mut(plane) {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            *sample = (seed >> 24) as u8;
        }
    }
    encoder.send_frame(&StreamFrame::Video(frame)).unwrap();

    let result = encoder.finish();
    assert!(
        failed.get(),
        "the intended trailer seek must reach the writer"
    );
    let error = FFmpegError::FFmpeg(ffmpeg_next::Error::Other {
        errno: ffmpeg_next::error::EPIPE,
    });
    assert_eq!(result, Err(error));
    assert!(matches!(
        output.into_inner::<TrailerWriter>(),
        Err(FFmpegError::FFmpeg(ffmpeg_next::Error::Other {
            errno: ffmpeg_next::error::EPIPE
        })),
    ));
}

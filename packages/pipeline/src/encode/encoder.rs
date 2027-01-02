use super::*;
use std::ffi::CString;

use ffmpeg_next::{
    codec::{context::Context, Compliance, Flags as CodecFlags, Id},
    encoder,
    error::{EAGAIN, EINVAL},
    format::{context::Output, Flags as FormatFlags},
    sys, Codec, Dictionary, Error, Packet,
};

/// Owns the encoders for one muxed output. Call `finish` to flush the codecs
/// and write the container trailer.
pub struct Encoder<'o> {
    output: &'o mut Output,
    tracks: Vec<Track>,
    header_written: bool,
}

struct Track {
    index: usize,
    encoder: StreamEncoder,
    time_base: Rational,
    scaler: Option<(Scaler, VideoFrame)>,
    eof_sent: bool,
}

impl<'o> Encoder<'o> {
    pub fn new(
        output: &'o mut Output,
        codec_id: Id,
        codec_params: EncodeParams,
    ) -> FFmpegResult<Self> {
        Self::new_preferred(output, codec_id, &[], codec_params)
    }

    /// Try named implementations in order, then the default for `codec_id`.
    pub fn new_preferred(
        output: &'o mut Output,
        codec_id: Id,
        preferred_names: &[&str],
        codec_params: EncodeParams,
    ) -> FFmpegResult<Self> {
        let mut encoder = Self {
            output,
            tracks: Vec::new(),
            header_written: false,
        };
        encoder.add_preferred_stream(codec_id, preferred_names, codec_params)?;
        Ok(encoder)
    }

    /// Register another track before writing the header. The returned index is
    /// the muxed stream index used by `send_stream_frame` and `set_stream_metadata`.
    pub fn add_preferred_stream(
        &mut self,
        codec_id: Id,
        preferred_names: &[&str],
        codec_params: EncodeParams,
    ) -> FFmpegResult<usize> {
        if self.header_written {
            return Err(Error::Other { errno: EINVAL }.into());
        }
        let codec = preferred_names
            .iter()
            .filter_map(|name| encoder::find_by_name(name))
            .find(|codec| codec.id() == codec_id)
            .or_else(|| encoder::find(codec_id))
            .ok_or(FFmpegError::CodecNotFound(codec_id))?;
        let global_header = self
            .output
            .format()
            .flags()
            .contains(FormatFlags::GLOBAL_HEADER);
        let (encoder, scaler, time_base) = open_codec(codec, codec_params, global_header)?;
        if time_base.numerator() <= 0 || time_base.denominator() <= 0 {
            return Err(Error::InvalidData.into());
        }
        let mut stream = match &encoder {
            StreamEncoder::Audio(encoder) => self.output.add_stream_with(encoder)?,
            StreamEncoder::Video(encoder) => self.output.add_stream_with(encoder)?,
        };
        stream.set_time_base(time_base);
        if let StreamEncoder::Video(_) = encoder {
            stream.set_avg_frame_rate(Rational::new(
                time_base.denominator(),
                time_base.numerator(),
            ));
        }
        let index = stream.index();
        self.tracks.push(Track {
            index,
            encoder,
            time_base,
            scaler: scaler.map(|scaler| (scaler, VideoFrame::empty())),
            eof_sent: false,
        });
        Ok(index)
    }

    pub fn get_encoder(&self) -> &StreamEncoder {
        &self.tracks[0].encoder
    }

    pub fn set_metadata(&mut self, key: &str, value: &str) -> FFmpegResult {
        self.set_stream_metadata(self.tracks[0].index, key, value)
    }

    pub fn set_stream_metadata(&mut self, index: usize, key: &str, value: &str) -> FFmpegResult {
        let mut stream = self
            .output
            .stream_mut(index)
            .ok_or(FFmpegError::StreamNotFound(index))?;
        let key = CString::new(key).map_err(|_| Error::InvalidData)?;
        let value = CString::new(value).map_err(|_| Error::InvalidData)?;
        let result = unsafe {
            sys::av_dict_set(
                &mut (*stream.as_mut_ptr()).metadata,
                key.as_ptr(),
                value.as_ptr(),
                0,
            )
        };
        if result < 0 {
            return Err(Error::from(result).into());
        }
        Ok(())
    }

    pub fn write_header(&mut self) -> FFmpegResult {
        self.write_header_with_options(&[])
    }

    /// Pass muxer options, for example `&[("movflags", "+faststart")]` for MP4.
    pub fn write_header_with_options(&mut self, options: &[(&str, &str)]) -> FFmpegResult {
        if self.header_written {
            return Err(Error::Other { errno: EINVAL }.into());
        }
        let mut dictionary = Dictionary::new();
        for (key, value) in options {
            dictionary.set(key, value);
        }
        let result = unsafe {
            let mut raw = dictionary.disown();
            let result = sys::avformat_write_header(self.output.as_mut_ptr(), &mut raw);
            drop(Dictionary::own(raw));
            result
        };
        if result < 0 {
            return Err(Error::from(result).into());
        }
        self.header_written = true;
        self.check_io()
    }

    pub fn send_frame(&mut self, frame: &StreamFrame) -> FFmpegResult {
        self.send_stream_frame(self.tracks[0].index, frame)
    }

    pub fn send_stream_frame(&mut self, index: usize, frame: &StreamFrame) -> FFmpegResult {
        let track = self
            .tracks
            .iter_mut()
            .find(|track| track.index == index)
            .ok_or(FFmpegError::StreamNotFound(index))?;
        match (&mut track.encoder, frame) {
            (StreamEncoder::Audio(encoder), StreamFrame::Audio(frame)) => {
                let input = unsafe { frame.as_ptr().as_ref() }.ok_or(Error::InvalidData)?;
                let format = sys::AVSampleFormat::from(encoder.format());
                if input.nb_samples <= 0
                    || input.extended_data.is_null()
                    || input.format != format as i32
                    || frame.channel_layout() != encoder.channel_layout()
                    || frame.rate() != encoder.rate()
                {
                    return Err(Error::InvalidData.into());
                }
                let planes = if unsafe { sys::av_sample_fmt_is_planar(format) } != 0 {
                    encoder.channel_layout().channels() as usize
                } else {
                    1
                };
                if (0..planes).any(|plane| unsafe { (*input.extended_data.add(plane)).is_null() }) {
                    return Err(Error::InvalidData.into());
                }
                encoder.send_frame(frame)?;
            }
            (StreamEncoder::Video(encoder), StreamFrame::Video(frame)) => {
                let expected = if track.scaler.is_some() {
                    VideoPixel::GBRP
                } else {
                    encoder.format()
                };
                validate_video_frame(frame, encoder.width(), encoder.height(), expected)?;
                let frame = if let Some((scaler, scaled)) = &mut track.scaler {
                    scaler.scale_into(frame, scaled)?;
                    validate_video_frame(
                        scaled,
                        encoder.width(),
                        encoder.height(),
                        encoder.format(),
                    )?;
                    scaled
                } else {
                    frame
                };
                encoder.send_frame(frame)?;
            }
            (_, StreamFrame::Eof) => track.send_eof()?,
            _ => return Err(FFmpegError::InvalidFrameType(frame.to_string())),
        }
        Ok(())
    }

    pub fn encode_frame(&mut self) -> FFmpegResult {
        if !self.header_written {
            return Err(Error::Other { errno: EINVAL }.into());
        }
        for track in &mut self.tracks {
            track.drain(self.output)?;
        }
        self.check_io()
    }

    pub fn finish(mut self) -> FFmpegResult {
        self.encode_frame()?;
        for track in &mut self.tracks {
            track.send_eof()?;
            track.drain(self.output)?;
        }
        self.output.write_trailer()?;
        self.check_io()
    }

    fn check_io(&self) -> FFmpegResult {
        let pb = unsafe { (*self.output.as_ptr()).pb };
        if !pb.is_null() {
            let error = unsafe { (*pb).error };
            if error < 0 {
                return Err(Error::from(error).into());
            }
        }
        Ok(())
    }
}

impl Track {
    fn send_eof(&mut self) -> FFmpegResult {
        if !self.eof_sent {
            match &mut self.encoder {
                StreamEncoder::Audio(encoder) => encoder.send_eof()?,
                StreamEncoder::Video(encoder) => encoder.send_eof()?,
            }
            self.eof_sent = true;
        }
        Ok(())
    }

    fn drain(&mut self, output: &mut Output) -> FFmpegResult {
        let time_base = output
            .stream(self.index)
            .ok_or(FFmpegError::StreamNotFound(self.index))?
            .time_base();
        let mut packet = Packet::empty();
        loop {
            let result = match &mut self.encoder {
                StreamEncoder::Audio(encoder) => encoder.receive_packet(&mut packet),
                StreamEncoder::Video(encoder) => encoder.receive_packet(&mut packet),
            };
            match result {
                Ok(()) => {
                    packet.set_stream(self.index);
                    packet.rescale_ts(self.time_base, time_base);
                    packet.write_interleaved(output)?;
                }
                Err(Error::Other { errno: EAGAIN }) if !self.eof_sent => return Ok(()),
                Err(Error::Eof) => return Ok(()),
                Err(error) => return Err(error.into()),
            }
        }
    }
}

fn validate_video_frame(
    frame: &VideoFrame,
    width: u32,
    height: u32,
    format: VideoPixel,
) -> FFmpegResult {
    let raw = unsafe { frame.as_ptr().as_ref() }.ok_or(Error::InvalidData)?;
    let planes = unsafe { sys::av_pix_fmt_count_planes(format.into()) };
    let missing_plane = planes <= 0
        || raw.data[..planes as usize]
            .iter()
            .any(|plane| plane.is_null());
    if raw.data[0].is_null()
        || missing_plane
        || frame.width() != width
        || frame.height() != height
        || raw.format != sys::AVPixelFormat::from(format) as i32
    {
        return Err(Error::InvalidData.into());
    }
    Ok(())
}

fn open_codec(
    codec: Codec,
    params: EncodeParams,
    output_requires_global_header: bool,
) -> FFmpegResult<(StreamEncoder, Option<Scaler>, Rational)> {
    let codec_id = codec.id();
    let mut context = Context::new_with_codec(codec).encoder();
    context.compliance(Compliance::Experimental);
    let global_header = match &params {
        EncodeParams::Audio { global_header, .. } | EncodeParams::Video { global_header, .. } => {
            *global_header
        }
    };
    if global_header || output_requires_global_header {
        context.set_flags(CodecFlags::GLOBAL_HEADER);
    }

    match params {
        EncodeParams::Audio {
            bitrate,
            channel_layout,
            compression,
            rate,
            time_base,
            vbr,
            opus,
            ..
        } if codec.is_audio() => {
            let codec = codec.audio()?;
            let mut encoder = context.audio()?;
            let layout = codec
                .channel_layouts()
                .map(|layouts| layouts.best(channel_layout.channels()))
                .unwrap_or(channel_layout);
            if rate <= 0 {
                return Err(Error::InvalidData.into());
            }
            let source_rate = rate;
            let rate = codec
                .rates()
                .and_then(|rates| rates.min_by_key(|&r| r.abs_diff(rate)))
                .unwrap_or(rate);
            let time_base = if time_base.numerator() <= 0
                || time_base.denominator() <= 0
                || time_base == Rational::new(1, source_rate)
            {
                Rational::new(1, rate)
            } else {
                time_base
            };
            encoder.set_bit_rate(bitrate);
            encoder.set_channel_layout(layout);
            encoder.set_compression(compression.or((codec.name() == "libopus").then_some(10)));
            encoder.set_format(
                codec
                    .formats()
                    .and_then(|mut formats| formats.next())
                    .ok_or(FFmpegError::CodecNotFound(codec_id))?,
            );
            encoder.set_rate(rate);
            encoder.set_time_base(time_base);
            let mut options = Dictionary::new();
            if codec_id == Id::OPUS {
                options.set("vbr", if vbr { "on" } else { "off" });
                if let Some(opus) = opus {
                    options.set("application", opus.application.as_str());
                    options.set("compression_level", &opus.complexity.to_string());
                    options.set("frame_duration", &opus.frame_duration_ms.to_string());
                }
            }
            let encoder = encoder.open_as_with(codec, options)?;
            let time_base = encoder.time_base();
            Ok((StreamEncoder::Audio(encoder), None, time_base))
        }
        EncodeParams::Video {
            width,
            height,
            format,
            time_base,
            mut options,
            ..
        } if codec.is_video() => {
            if time_base.numerator() <= 0 || time_base.denominator() <= 0 {
                return Err(Error::InvalidData.into());
            }
            let mut encoder = context.video()?;
            let mut encoder_format = format;
            if codec.name() == "libx264rgb" && format == VideoPixel::GBRP {
                // libx264rgb accepts packed RGB. This conversion only rearranges bytes.
                encoder_format = VideoPixel::RGB24;
            }
            if codec.name() == "libx264rgb" && options.get("crf").is_none() {
                options.set("crf", "0");
            }
            let scaler = if encoder_format != format {
                Some(Scaler::new(
                    &FrameSize::new()
                        .width(width as isize)
                        .height(height as isize),
                    format,
                    encoder_format,
                )?)
            } else {
                None
            };
            encoder.set_width(width);
            encoder.set_height(height);
            encoder.set_format(encoder_format);
            encoder.set_time_base(time_base);
            encoder.set_frame_rate(Some(Rational::new(
                time_base.denominator(),
                time_base.numerator(),
            )));
            let encoder = encoder.open_as_with(codec, options)?;
            let time_base = encoder.time_base();
            Ok((StreamEncoder::Video(encoder), scaler, time_base))
        }
        _ => Err(FFmpegError::CodecNotFound(codec_id)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn receive_packet_propagates_a_codec_error() {
        let mut output = output_buffer("ogg").unwrap();
        let mut encoder = output
            .encoder(CodecId::OPUS, EncodeParams::default())
            .unwrap();
        encoder.write_header().unwrap();
        let codec = encoder::find(CodecId::OPUS).unwrap();
        // The codec wrapper exists but has not been opened. avcodec_receive_packet returns EINVAL.
        let unopened = Context::new_with_codec(codec).encoder().audio().unwrap();
        encoder.tracks[0].encoder = StreamEncoder::Audio(encoder::audio::Encoder(unopened));
        assert_eq!(
            encoder.encode_frame().unwrap_err(),
            FFmpegError::FFmpeg(Error::Other { errno: EINVAL }),
        );
    }
}

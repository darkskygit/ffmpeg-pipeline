use super::*;
use ffmpeg_next::{format::context, sys, Error};
use std::{
    ffi::CString,
    io::SeekFrom,
    ptr::{null, null_mut},
};

pub struct BufferedInput {
    input: Input,
    _io: Avio,
    _ctx: Opaque<AVInputContextData>,
}

impl BufferedInput {
    pub fn audio_decoder(
        &mut self,
        index: usize,
        process: FrameProcess,
    ) -> FFmpegResult<Decoder<'_>> {
        Decoder::new_with_audio(&mut self.input, index, process)
    }

    pub fn video_decoder(
        &mut self,
        index: usize,
        process: FrameProcess,
    ) -> FFmpegResult<Decoder<'_>> {
        Decoder::new_with_video(&mut self.input, index, process)
    }

    pub fn from_reader(reader: impl Readable + 'static) -> FFmpegResult<Self> {
        Self::from_reader_with_format(reader, None)
    }

    pub fn from_reader_with_format(
        reader: impl Readable + 'static,
        format: Option<&str>,
    ) -> FFmpegResult<Self> {
        Self::from_reader_with_format_and_options(reader, format, &[])
    }

    pub fn from_reader_with_format_and_options(
        mut reader: impl Readable + 'static,
        format: Option<&str>,
        input_options: &[(&str, &str)],
    ) -> FFmpegResult<Self> {
        let position = reader.stream_position()?;
        let length = reader.seek(SeekFrom::End(0))?;
        reader.seek(SeekFrom::Start(position))?;
        let cursor = Box::new(reader) as Box<dyn Readable>;
        let format_name = format
            .map(CString::new)
            .transpose()
            .map_err(|_| Error::InvalidData)?;
        let mut options = Dictionary::new();
        options.set("max_streams", "8192");
        for (key, value) in input_options {
            options.set(key, value);
        }

        let ctx = Opaque::new(AVInputContextData {
            cursor,
            length,
            error: 0,
        });
        unsafe {
            let input_format = format_name
                .as_ref()
                .map(|name| sys::av_find_input_format(name.as_ptr()))
                .unwrap_or(null());
            if format.is_some() && input_format.is_null() {
                return Err(Error::DemuxerNotFound.into());
            }
            let io = Avio::new(false, ctx.as_ptr().cast())?;
            let mut ps = sys::avformat_alloc_context();
            if ps.is_null() {
                return Err(Error::Other {
                    errno: ffmpeg_next::error::ENOMEM,
                }
                .into());
            }
            (*ps).pb = io.as_ptr();
            (*ps).flags |= sys::AVFMT_FLAG_CUSTOM_IO;
            let mut opts = options.disown();
            let result = sys::avformat_open_input(&mut ps, null(), input_format, &mut opts);
            drop(Dictionary::own(opts));
            if result < 0 {
                return Err(Error::from(result).into());
            }

            let mut input = Self {
                input: context::Input::wrap(ps),
                _io: io,
                _ctx: ctx,
            };
            let result = sys::avformat_find_stream_info(input.input.as_mut_ptr(), null_mut());
            if result < 0 {
                return Err(Error::from(result).into());
            }
            Ok(input)
        }
    }
}

impl Drop for BufferedInput {
    fn drop(&mut self) {
        unsafe {
            // Stream parameters can retain ffmpeg-next's format context past this drop.
            (*self.input.as_mut_ptr()).pb = null_mut();
        }
    }
}

impl AsRef<Input> for BufferedInput {
    fn as_ref(&self) -> &Input {
        &self.input
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffered_input_can_read_then_drop() {
        let pcm = [0_i16, 300, -500, 10000];
        let mut wave = Vec::new();
        wave.extend(b"RIFF");
        wave.extend(44_u32.to_le_bytes());
        wave.extend(b"WAVEfmt ");
        wave.extend(16_u32.to_le_bytes());
        wave.extend(1_u16.to_le_bytes());
        wave.extend(1_u16.to_le_bytes());
        wave.extend(48_000_u32.to_le_bytes());
        wave.extend(96_000_u32.to_le_bytes());
        wave.extend(2_u16.to_le_bytes());
        wave.extend(16_u16.to_le_bytes());
        wave.extend(b"data");
        wave.extend(8_u32.to_le_bytes());
        wave.extend(pcm.into_iter().flat_map(i16::to_le_bytes));

        let mut input = BufferedInput::from_reader(Cursor::new(wave)).unwrap();
        let decoder = input.audio_decoder(0, FrameProcess::Decode).unwrap();
        let mut decoded = Vec::new();
        for frame in decoder {
            let Frame::Frame(StreamFrame::Audio(frame)) = frame.unwrap() else {
                panic!("expected PCM")
            };
            decoded.extend_from_slice(frame.plane::<i16>(0));
        }
        assert_eq!(decoded, pcm);
        let parameters = input.as_ref().stream(0).unwrap().parameters();
        drop(input);
        assert_eq!(parameters.id(), CodecId::PCM_S16LE);
    }
}

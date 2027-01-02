use super::{utils::OutputWriter, *};
use ffmpeg_next::{error::EIO, format::context, sys, Error};
use std::{
    ffi::{c_char, c_int, CString},
    io::{self, Read, Seek, SeekFrom},
    ptr::{null, null_mut},
};

pub struct BufferedOutput {
    output: Output,
    io: Avio,
    ctx: Opaque<AVOutputContextData>,
}

impl BufferedOutput {
    pub fn encoder(&mut self, codec: CodecId, params: EncodeParams) -> FFmpegResult<Encoder<'_>> {
        Encoder::new(&mut self.output, codec, params)
    }

    pub fn encoder_preferred(
        &mut self,
        codec: CodecId,
        preferred_names: &[&str],
        params: EncodeParams,
    ) -> FFmpegResult<Encoder<'_>> {
        Encoder::new_preferred(&mut self.output, codec, preferred_names, params)
    }

    pub fn from_writer(writer: impl Writable + 'static, format: &str) -> FFmpegResult<Self> {
        Self::open(OutputWriter { writer, read: None }, format)
    }

    /// A readable destination also supports the MP4 muxer's second pass for `+faststart`.
    pub fn from_read_writer<W: Writable + Read>(writer: W, format: &str) -> FFmpegResult<Self> {
        Self::open(
            OutputWriter {
                writer,
                read: Some(W::read),
            },
            format,
        )
    }

    fn open<W: Writable>(writer: OutputWriter<W>, format: &str) -> FFmpegResult<Self> {
        let readable = writer.read.is_some();
        let format = CString::new(format).map_err(|_| FFmpegError::InvalidFormat(format.into()))?;
        let ctx = Opaque::new(AVOutputContextData {
            cursor: Some(Box::new(writer)),
            seek_error: 0,
            pb: null_mut(),
        });
        unsafe {
            let opaque = ctx.as_ptr().cast();
            let io = Avio::new(true, opaque)?;
            (*ctx.as_ptr()).pb = io.as_ptr();
            let mut ps = null_mut();
            let result =
                sys::avformat_alloc_output_context2(&mut ps, null_mut(), format.as_ptr(), null());
            if result < 0 {
                return Err(Error::from(result).into());
            }
            if ps.is_null() {
                return Err(Error::InvalidData.into());
            }

            (*ps).pb = io.as_ptr();
            (*ps).flags |= sys::AVFMT_FLAG_CUSTOM_IO;
            (*ps).opaque = opaque;
            (*ps).io_open = Some(if readable { open_readback } else { reject_open });
            (*ps).io_close2 = Some(close_readback);
            Ok(Self {
                output: context::Output::wrap(ps),
                io,
                ctx,
            })
        }
    }

    pub fn into_inner<T: Writable>(self) -> FFmpegResult<T> {
        unsafe {
            sys::avio_flush(self.io.as_ptr());
            let error = (*self.io.as_ptr()).error;
            if error < 0 {
                return Err(Error::from(error).into());
            }
        }
        let mut cursor = unsafe { (*self.ctx.as_ptr()).cursor.take().unwrap() };
        cursor.flush()?;
        cursor
            .into_writer()
            .downcast::<T>()
            .map(|writer| *writer)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid cursor type").into())
    }
}

impl Drop for BufferedOutput {
    fn drop(&mut self) {
        unsafe {
            // ffmpeg-next closes Output.pb as URL I/O. This AVIO has its own owner.
            let context = self.output.as_mut_ptr();
            (*context).pb = null_mut();
            (*context).opaque = null_mut();
        }
    }
}

impl AsRef<Output> for BufferedOutput {
    fn as_ref(&self) -> &Output {
        &self.output
    }
}

// The MOV muxer reads from an independent offset while shifting output data.
struct ReadbackCursor {
    output: *mut AVOutputContextData,
    position: Cursor<[u8; 0]>,
    length: u64,
}

impl Read for ReadbackCursor {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let remaining = self.length.saturating_sub(self.position.position());
        let limit = remaining.min(buffer.len() as u64) as usize;
        if limit == 0 {
            return Ok(0);
        }
        let writer = unsafe { (*self.output).cursor.as_mut().unwrap() };
        let write_position = writer.stream_position()?;
        writer.seek(SeekFrom::Start(self.position.position()))?;
        let read = writer.read_back(&mut buffer[..limit]);
        writer.seek(SeekFrom::Start(write_position))?;
        let read = read?;
        if read == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        self.position
            .set_position(self.position.position() + read as u64);
        Ok(read)
    }
}

impl Seek for ReadbackCursor {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        match position {
            SeekFrom::End(offset) => {
                let position = self
                    .length
                    .checked_add_signed(offset)
                    .ok_or(io::ErrorKind::InvalidInput)?;
                self.position.seek(SeekFrom::Start(position))
            }
            position => self.position.seek(position),
        }
    }
}

unsafe extern "C" fn open_readback(
    format: *mut sys::AVFormatContext,
    io: *mut *mut sys::AVIOContext,
    _url: *const c_char,
    flags: c_int,
    _options: *mut *mut sys::AVDictionary,
) -> c_int {
    if flags != sys::AVIO_FLAG_READ || (*format).opaque.is_null() {
        return -EIO;
    }
    let output = (*format).opaque.cast::<AVOutputContextData>();
    // The muxer flushes the writer before opening this second handle.
    let end = sys::avio_seek((*format).pb, 0, sys::SEEK_CUR);
    if end < 0 {
        return end as c_int;
    }
    let length = end as u64;
    let cursor = ReadbackCursor {
        output,
        position: Cursor::new([]),
        length,
    };
    let ctx = Box::into_raw(Box::new(AVInputContextData {
        cursor: Box::new(cursor),
        length,
        error: 0,
    }));
    match Avio::new(false, ctx.cast()) {
        Ok(opened) => {
            *io = opened.into_raw();
            0
        }
        Err(error) => {
            drop(Box::from_raw(ctx));
            error.into()
        }
    }
}

unsafe extern "C" fn reject_open(
    _format: *mut sys::AVFormatContext,
    _io: *mut *mut sys::AVIOContext,
    _url: *const c_char,
    _flags: c_int,
    _options: *mut *mut sys::AVDictionary,
) -> c_int {
    -EIO
}

unsafe extern "C" fn close_readback(
    format: *mut sys::AVFormatContext,
    io: *mut sys::AVIOContext,
) -> c_int {
    if io.is_null() || (!format.is_null() && io == (*format).pb) {
        return 0;
    }
    let ctx = (*io).opaque.cast::<AVInputContextData>();
    let mut error = (*ctx).error;
    if error == 0 && !format.is_null() && !(*format).opaque.is_null() {
        error = (*(*format).opaque.cast::<AVOutputContextData>()).seek_error;
    }
    Avio::free(io);
    drop(Box::from_raw(ctx));
    error
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_unknown_muxer() {
        assert!(output_buffer("unknown-muxer").is_err());
    }

    #[test]
    fn buffered_output_writes_ogg() {
        assert!(crate::tests::encoded_ogg().starts_with(b"OggS"));
    }
}

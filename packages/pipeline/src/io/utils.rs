use ffmpeg_next::ffi::{
    av_free, av_malloc, avio_alloc_context, avio_context_free, AVIOContext, AVERROR_EOF,
    AVSEEK_SIZE, SEEK_CUR, SEEK_END, SEEK_SET,
};
use ffmpeg_next::{
    error::{EINVAL, EIO, ENOMEM, EPIPE},
    Error,
};
use std::{
    any::Any,
    io::{Read, Seek, SeekFrom, Write},
    os::raw::c_void,
    ptr::NonNull,
    slice::{from_raw_parts, from_raw_parts_mut},
};

pub trait Readable: Read + Seek {}

impl<T: Read + Seek> Readable for T {}

pub trait Writable: Seek + Write + Any {
    fn into_any(self: Box<Self>) -> Box<dyn Any>;
}

impl<T: Seek + Write + Any> Writable for T {
    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

#[repr(C)]
pub struct AVInputContextData {
    pub(super) cursor: Box<dyn Readable>,
    pub(super) length: u64,
    pub(super) error: i32,
}

#[repr(C)]
pub struct AVOutputContextData {
    pub(super) cursor: Option<Box<dyn OutputCursor>>,
    pub(super) seek_error: i32,
    pub(super) pb: *mut AVIOContext,
}

pub(super) trait OutputCursor: Writable {
    fn read_back(&mut self, buffer: &mut [u8]) -> std::io::Result<usize>;
    fn into_writer(self: Box<Self>) -> Box<dyn Any>;
}

pub(super) struct OutputWriter<W> {
    pub writer: W,
    pub read: Option<fn(&mut W, &mut [u8]) -> std::io::Result<usize>>,
}

impl<W: Writable> Write for OutputWriter<W> {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.writer.write(buffer)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.writer.flush()
    }
}

impl<W: Writable> Seek for OutputWriter<W> {
    fn seek(&mut self, position: SeekFrom) -> std::io::Result<u64> {
        self.writer.seek(position)
    }
}

impl<W: Writable> OutputCursor for OutputWriter<W> {
    fn read_back(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        self.read.ok_or(std::io::ErrorKind::Unsupported)?(&mut self.writer, buffer)
    }

    fn into_writer(self: Box<Self>) -> Box<dyn Any> {
        Box::new(self.writer).into_any()
    }
}

#[inline]
unsafe extern "C" fn read(opaque: *mut c_void, buf: *mut u8, buf_size: i32) -> i32 {
    let ctx = &mut *(opaque as *mut AVInputContextData);
    let slice = from_raw_parts_mut(buf, buf_size as usize);
    match ctx.cursor.read(slice) {
        Ok(size) => {
            if size != 0 {
                size as i32
            } else {
                AVERROR_EOF
            }
        }
        Err(error) => {
            ctx.error = io_error(error);
            ctx.error
        }
    }
}

#[inline]
unsafe extern "C" fn write(opaque: *mut c_void, buf: *const u8, buf_size: i32) -> i32 {
    let ctx = &mut *(opaque as *mut AVOutputContextData);
    let slice = from_raw_parts(buf, buf_size as usize);
    match ctx.cursor.as_mut().unwrap().write_all(slice) {
        Ok(()) => buf_size,
        Err(error) => io_error(error),
    }
}

fn io_error(error: std::io::Error) -> i32 {
    use std::io::ErrorKind::{BrokenPipe, InvalidInput};
    -match error.kind() {
        BrokenPipe => EPIPE,
        InvalidInput => EINVAL,
        _ => EIO,
    }
}

fn seek_position(offset: i64, whence: i32) -> std::io::Result<SeekFrom> {
    match whence {
        SEEK_SET => Ok(SeekFrom::Start(
            u64::try_from(offset).map_err(|_| std::io::ErrorKind::InvalidInput)?,
        )),
        SEEK_CUR => Ok(SeekFrom::Current(offset)),
        SEEK_END => Ok(SeekFrom::End(offset)),
        _ => Err(std::io::ErrorKind::InvalidInput.into()),
    }
}

unsafe extern "C" fn seek(opaque: *mut c_void, offset: i64, whence: i32) -> i64 {
    let ctx = &mut *opaque.cast::<AVInputContextData>();
    if whence == AVSEEK_SIZE {
        return ctx.length as i64;
    }
    match seek_position(offset, whence).and_then(|position| ctx.cursor.seek(position)) {
        Ok(position) => position as i64,
        Err(error) => {
            ctx.error = io_error(error);
            i64::from(ctx.error)
        }
    }
}

unsafe extern "C" fn seek_output(opaque: *mut c_void, offset: i64, whence: i32) -> i64 {
    let ctx = &mut *opaque.cast::<AVOutputContextData>();
    let cursor = ctx.cursor.as_mut().unwrap();
    let result = if whence == AVSEEK_SIZE {
        (|| {
            let position = cursor.stream_position()?;
            let size = cursor.seek(SeekFrom::End(0))?;
            cursor.seek(SeekFrom::Start(position))?;
            Ok(size)
        })()
    } else {
        seek_position(offset, whence).and_then(|position| cursor.seek(position))
    };
    match result {
        Ok(position) => position as i64,
        Err(error) => {
            ctx.seek_error = io_error(error);
            // Some muxers ignore failed seeks when writing the trailer.
            if !ctx.pb.is_null() && (*ctx.pb).error == 0 {
                (*ctx.pb).error = ctx.seek_error;
            }
            i64::from(ctx.seek_error)
        }
    }
}

// FFmpeg keeps this address until its AVIO has been freed.
pub(super) struct Opaque<T>(NonNull<T>);

impl<T> Opaque<T> {
    pub fn new(value: T) -> Self {
        Self(NonNull::new(Box::into_raw(Box::new(value))).unwrap())
    }

    pub fn as_ptr(&self) -> *mut T {
        self.0.as_ptr()
    }
}

impl<T> Drop for Opaque<T> {
    fn drop(&mut self) {
        unsafe { drop(Box::from_raw(self.as_ptr())) }
    }
}

pub(super) struct Avio(NonNull<AVIOContext>);

impl Avio {
    pub unsafe fn new(writable: bool, opaque: *mut c_void) -> Result<Self, Error> {
        const BUFFER_SIZE: usize = 4096;
        let buffer = av_malloc(BUFFER_SIZE).cast::<u8>();
        if buffer.is_null() {
            return Err(Error::Other { errno: ENOMEM });
        }
        let context = avio_alloc_context(
            buffer,
            BUFFER_SIZE as i32,
            i32::from(writable),
            opaque,
            if writable { None } else { Some(read) },
            if writable { Some(write) } else { None },
            if writable {
                Some(seek_output)
            } else {
                Some(seek)
            },
        );
        match NonNull::new(context) {
            Some(context) => Ok(Self(context)),
            None => {
                av_free(buffer.cast());
                Err(Error::Other { errno: ENOMEM })
            }
        }
    }

    pub fn as_ptr(&self) -> *mut AVIOContext {
        self.0.as_ptr()
    }

    pub fn into_raw(self) -> *mut AVIOContext {
        std::mem::ManuallyDrop::new(self).as_ptr()
    }

    pub unsafe fn free(mut context: *mut AVIOContext) {
        // libavformat may replace the original buffer during probing.
        av_free((*context).buffer.cast());
        avio_context_free(&mut context);
    }
}

impl Drop for Avio {
    fn drop(&mut self) {
        unsafe { Self::free(self.as_ptr()) }
    }
}

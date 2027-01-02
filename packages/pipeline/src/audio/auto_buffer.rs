use super::*;
use ffmpeg_next::{
    codec::Capabilities,
    error::{EINVAL, ENOMEM},
    sys, Error, Rescale,
};
use std::ptr::{null_mut, NonNull};

/// Resamples PCM and supplies complete encoder frames, with a final short frame at EOF.
pub struct AutoAudioBuffer {
    swr: *mut sys::SwrContext,
    fifo: NonNull<sys::AVAudioFifo>,
    src: AudioSpec,
    dst: AudioSpec,
    first_pts: Option<i64>,
    samples_read: i64,
    flushed: bool,
}

impl AutoAudioBuffer {
    pub fn new<S, D>(src: S, dst: D) -> FFmpegResult<Self>
    where
        S: TryInto<AudioSpec, Error = FFmpegError>,
        D: TryInto<AudioSpec, Error = FFmpegError>,
    {
        let src = src.try_into()?;
        let mut dst = dst.try_into()?;
        if [&src, &dst].iter().any(|spec| {
            spec.sample_rate == 0
                || spec.sample_rate > i32::MAX as u32
                || spec.time_base.numerator() <= 0
                || spec.time_base.denominator() <= 0
        }) {
            return Err(Error::InvalidData.into());
        }
        if dst.codec.is_some_and(|codec| {
            codec
                .capabilities()
                .contains(Capabilities::VARIABLE_FRAME_SIZE)
        }) {
            dst.frame_size = 0;
        }
        let fifo = unsafe {
            NonNull::new(sys::av_audio_fifo_alloc(
                dst.format.into(),
                dst.channel_layout.channels(),
                1,
            ))
            .ok_or(Error::Other { errno: ENOMEM })?
        };
        let mut buffer = Self {
            swr: null_mut(),
            fifo,
            src,
            dst,
            first_pts: None,
            samples_read: 0,
            flushed: false,
        };
        unsafe {
            check(sys::swr_alloc_set_opts2(
                &mut buffer.swr,
                &buffer.dst.channel_layout.into(),
                buffer.dst.format.into(),
                buffer.dst.sample_rate as i32,
                &buffer.src.channel_layout.into(),
                buffer.src.format.into(),
                buffer.src.sample_rate as i32,
                0,
                null_mut(),
            ))?;
            check(sys::swr_init(buffer.swr))?;
        }
        Ok(buffer)
    }

    pub fn add_frame(&mut self, frame: &AudioFrame) -> FFmpegResult {
        if self.flushed {
            return Err(Error::Eof.into());
        }
        if frame.format() != self.src.format
            || frame.rate() != self.src.sample_rate
            || (frame.channel_layout() != self.src.channel_layout
                && !(frame.channel_layout().is_empty()
                    && i32::from(frame.channels()) == self.src.channel_layout.channels()))
        {
            return Err(Error::InputChanged.into());
        }
        if frame.samples() == 0 {
            return Ok(());
        }
        self.first_pts.get_or_insert_with(|| {
            frame
                .pts()
                .or(frame.timestamp())
                .unwrap_or(0)
                .rescale(self.src.time_base, self.dst.time_base)
        });
        self.convert(Some(frame))?;
        Ok(())
    }

    pub fn recv_frames<F>(&mut self, cb: &mut F) -> FFmpegResult
    where
        F: FnMut(AudioFrame) -> FFmpegResult,
    {
        let fifo = self.fifo.as_ptr();
        loop {
            let available = unsafe { sys::av_audio_fifo_size(fifo) } as u32;
            let frame_size = self.dst.frame_size;
            if available == 0 || (!self.flushed && available < frame_size) {
                return Ok(());
            }
            let samples = if frame_size == 0 {
                available
            } else {
                available.min(frame_size)
            };
            let mut frame = self.allocate(samples as i32)?;
            unsafe {
                check(sys::av_audio_fifo_read(
                    fifo,
                    (*frame.as_mut_ptr()).extended_data.cast(),
                    samples as i32,
                ))?;
            }
            let offset = self
                .samples_read
                .rescale((1, self.dst.sample_rate as i32), self.dst.time_base);
            frame.set_pts(Some(self.first_pts.unwrap_or(0).saturating_add(offset)));
            self.samples_read += i64::from(samples);
            cb(frame)?;
        }
    }

    pub fn flush(&mut self) -> FFmpegResult {
        if !self.flushed {
            while self.convert(None)? != 0 {}
            self.flushed = true;
        }
        Ok(())
    }

    fn convert(&mut self, input: Option<&AudioFrame>) -> FFmpegResult<i32> {
        let input_samples = input.map_or(0, |frame| frame.samples() as i32);
        unsafe {
            let input_data = if let Some(frame) = input {
                let data = (*frame.as_ptr()).extended_data;
                if data.is_null() || (*data).is_null() {
                    return Err(Error::Other { errno: EINVAL }.into());
                }
                data.cast()
            } else {
                null_mut()
            };
            let capacity = check(sys::swr_get_out_samples(self.swr, input_samples))?;
            if capacity == 0 {
                return Ok(0);
            }
            let mut frame = self.allocate(capacity)?;
            let data = (*frame.as_mut_ptr()).extended_data;
            let written = check(sys::swr_convert(
                self.swr,
                data,
                capacity,
                input_data,
                input_samples,
            ))?;
            if written > 0 {
                check(sys::av_audio_fifo_write(
                    self.fifo.as_ptr(),
                    data.cast(),
                    written,
                ))?;
            }
            Ok(written)
        }
    }

    fn allocate(&self, samples: i32) -> FFmpegResult<AudioFrame> {
        let mut frame = AudioFrame::empty();
        unsafe {
            if frame.as_ptr().is_null() {
                return Err(Error::Other { errno: ENOMEM }.into());
            }
            frame.set_format(self.dst.format);
            frame.set_channel_layout(self.dst.channel_layout);
            frame.set_rate(self.dst.sample_rate);
            frame.set_samples(samples as usize);
            check(sys::av_frame_get_buffer(frame.as_mut_ptr(), 0))?;
        }
        Ok(frame)
    }
}

impl Drop for AutoAudioBuffer {
    fn drop(&mut self) {
        unsafe {
            sys::av_audio_fifo_free(self.fifo.as_ptr());
            sys::swr_free(&mut self.swr);
        }
    }
}

fn check(result: i32) -> FFmpegResult<i32> {
    if result < 0 {
        Err(Error::from(result).into())
    } else {
        Ok(result)
    }
}

use super::*;
use ffmpeg_next::{
    color::{Range, Space},
    error::ENOMEM,
    format::Pixel,
    software::scaling::{
        context::{Context as ScalerContext, Definition},
        flag::Flags as ScalerFlags,
    },
    sys, Error, Stream,
};

pub struct Scaler {
    scaler: Option<ScalerContext>,
    dst_format: Pixel,
    dst_size: Option<(u32, u32)>,
    colors: (Space, Range),
    output_range: Range,
    flags: ScalerFlags,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ScalingAlgorithm {
    Bilinear,
    Bicubic,
    #[default]
    Spline,
    Lanczos,
}

impl Scaler {
    pub fn new(size: &FrameSize, src_format: Pixel, dst_format: Pixel) -> FFmpegResult<Self> {
        Self::with_algorithm(size, src_format, dst_format, ScalingAlgorithm::default())
    }

    pub fn with_algorithm(
        size: &FrameSize,
        src_format: Pixel,
        dst_format: Pixel,
        algorithm: ScalingAlgorithm,
    ) -> FFmpegResult<Self> {
        let flags = match algorithm {
            ScalingAlgorithm::Bilinear => ScalerFlags::BILINEAR,
            ScalingAlgorithm::Bicubic => ScalerFlags::BICUBIC,
            ScalingAlgorithm::Spline => ScalerFlags::SPLINE,
            ScalingAlgorithm::Lanczos => ScalerFlags::LANCZOS,
        };
        let mut scaler = Self {
            scaler: None,
            dst_format,
            dst_size: None,
            colors: (Space::Unspecified, Range::Unspecified),
            output_range: Range::Unspecified,
            flags,
        };
        if src_format != Pixel::None && !size.is_empty() {
            let width = u32::try_from(size.width).map_err(|_| Error::InvalidData)?;
            let height = u32::try_from(size.height).map_err(|_| Error::InvalidData)?;
            scaler.configure(
                Definition {
                    format: src_format,
                    width,
                    height,
                },
                scaler.colors,
            )?;
        }
        Ok(scaler)
    }

    /// Scale to fixed output dimensions, even when the decoded input changes size.
    pub fn with_output_size(
        source: &FrameSize,
        destination: &FrameSize,
        src_format: Pixel,
        dst_format: Pixel,
    ) -> FFmpegResult<Self> {
        let width = u32::try_from(destination.width).map_err(|_| Error::InvalidData)?;
        let height = u32::try_from(destination.height).map_err(|_| Error::InvalidData)?;
        if width == 0 || height == 0 {
            return Err(Error::InvalidData.into());
        }
        let mut scaler = Self::new(&FrameSize::default(), src_format, dst_format)?;
        scaler.dst_size = Some((width, height));
        if src_format != Pixel::None && !source.is_empty() {
            scaler.configure(
                Definition {
                    format: src_format,
                    width: u32::try_from(source.width).map_err(|_| Error::InvalidData)?,
                    height: u32::try_from(source.height).map_err(|_| Error::InvalidData)?,
                },
                scaler.colors,
            )?;
        }
        Ok(scaler)
    }

    pub fn from_info(info: &VideoInfo, dst_format: Pixel) -> FFmpegResult<Self> {
        Self::new(&info.size, info.pixel, dst_format)
    }

    pub fn from_stream(stream: &Stream, dst_format: Pixel) -> FFmpegResult<Self> {
        Self::from_info(&parse::parse_stream_info(stream)?, dst_format)
    }

    pub fn from_path(path: &Path, index: usize, dst_format: Pixel) -> FFmpegResult<Self> {
        let input = input_file(path)?;
        let stream = input
            .stream(index)
            .ok_or(FFmpegError::StreamNotFound(index))?;
        Self::from_stream(&stream, dst_format)
    }

    pub fn scale_frame(&mut self, frame: &VideoFrame) -> FFmpegResult<VideoFrame> {
        let mut scaled = VideoFrame::empty();
        self.scale_into(frame, &mut scaled)?;
        Ok(scaled)
    }

    /// Reuse the destination's storage when its definition and ownership permit.
    pub fn scale_into(&mut self, frame: &VideoFrame, scaled: &mut VideoFrame) -> FFmpegResult {
        unsafe {
            if frame.as_ptr().is_null() || frame.is_empty() {
                return Err(Error::InvalidData.into());
            }
            if scaled.as_ptr().is_null() {
                return Err(Error::Other { errno: ENOMEM }.into());
            }
        }
        let definition = Definition {
            format: frame.format(),
            width: frame.width(),
            height: frame.height(),
        };
        let colors = (frame.color_space(), frame.color_range());
        if self.scaler.as_ref().map(ScalerContext::input) != Some(&definition)
            || self.colors != colors
        {
            self.configure(definition, colors)?;
        }
        let scaler = self.scaler.as_mut().unwrap();
        let dst = scaler.output();
        unsafe {
            let output = scaled.as_mut_ptr();
            if scaled.is_empty()
                || (scaled.format(), scaled.width(), scaled.height())
                    != (dst.format, dst.width, dst.height)
            {
                sys::av_frame_unref(output);
                scaled.set_format(dst.format);
                scaled.set_width(dst.width);
                scaled.set_height(dst.height);
                check(sys::av_frame_get_buffer(output, 32))?;
            } else {
                check(sys::av_frame_make_writable(output))?;
            }
            let input = frame.as_ptr();
            let rows = check(sys::sws_scale(
                scaler.as_mut_ptr(),
                (*input).data.as_ptr().cast(),
                (*input).linesize.as_ptr(),
                0,
                definition.height as i32,
                (*output).data.as_ptr(),
                (*output).linesize.as_ptr(),
            ))?;
            if rows as u32 != scaled.height() {
                return Err(Error::InvalidData.into());
            }
        }
        scaled.set_pts(frame.pts());
        scaled.set_color_space(if is_rgb(self.dst_format) {
            Space::RGB
        } else if colors.0 == Space::RGB {
            Space::SMPTE170M
        } else {
            colors.0
        });
        scaled.set_color_range(self.output_range);
        scaled.set_color_primaries(frame.color_primaries());
        scaled.set_color_transfer_characteristic(frame.color_transfer_characteristic());
        Ok(())
    }

    fn configure(&mut self, input: Definition, colors: (Space, Range)) -> FFmpegResult {
        let (width, height) = self.dst_size.unwrap_or((input.width, input.height));
        let mut scaler = ScalerContext::get(
            input.format,
            input.width,
            input.height,
            self.dst_format,
            width,
            height,
            self.flags,
        )?;
        let matrix = match colors.0 {
            Space::BT709 => sys::SWS_CS_ITU709,
            Space::FCC => sys::SWS_CS_FCC,
            Space::SMPTE240M => sys::SWS_CS_SMPTE240M,
            Space::BT2020NCL | Space::BT2020CL => sys::SWS_CS_BT2020,
            _ => sys::SWS_CS_DEFAULT,
        };
        let (mut inv, mut table) = (std::ptr::null_mut(), std::ptr::null_mut());
        let (mut src_range, mut dst_range, mut brightness, mut contrast, mut saturation) =
            (0, 0, 0, 0, 0);
        unsafe {
            let context = scaler.as_mut_ptr();
            check(sys::sws_getColorspaceDetails(
                context,
                &mut inv,
                &mut src_range,
                &mut table,
                &mut dst_range,
                &mut brightness,
                &mut contrast,
                &mut saturation,
            ))?;
            match colors.1 {
                Range::JPEG => src_range = 1,
                Range::MPEG => src_range = 0,
                Range::Unspecified => (),
            }
            if !is_rgb(input.format) && !is_rgb(self.dst_format) && colors.1 != Range::Unspecified {
                dst_range = src_range;
            }
            let coefficients = sys::sws_getCoefficients(matrix as i32);
            check(sys::sws_setColorspaceDetails(
                context,
                coefficients,
                src_range,
                coefficients,
                dst_range,
                brightness,
                contrast,
                saturation,
            ))?;
        }
        self.output_range = if dst_range != 0 {
            Range::JPEG
        } else {
            Range::MPEG
        };
        self.colors = colors;
        self.scaler = Some(scaler);
        Ok(())
    }
}

fn check(result: i32) -> FFmpegResult<i32> {
    if result < 0 {
        Err(Error::from(result).into())
    } else {
        Ok(result)
    }
}

fn is_rgb(format: Pixel) -> bool {
    unsafe {
        sys::av_pix_fmt_desc_get(format.into())
            .as_ref()
            .is_some_and(|descriptor| descriptor.flags & sys::AV_PIX_FMT_FLAG_RGB as u64 != 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reuses_scaler_when_video_dimensions_and_format_change() {
        let mut scaler = Scaler::new(
            &FrameSize::new().width(16_isize).height(16_isize),
            Pixel::GRAY8,
            Pixel::RGB24,
        )
        .unwrap();
        for (format, width, height) in [
            (Pixel::GRAY8, 16, 16),
            (Pixel::RGB24, 32, 24),
            (Pixel::GRAY8, 19, 13),
        ] {
            let mut input = VideoFrame::new(format, width, height);
            input.data_mut(0).fill(42);
            input.set_pts(Some(7));
            let output = scaler.scale_frame(&input).unwrap();
            assert_eq!((output.width(), output.height()), (width, height));
            assert_eq!(output.format(), Pixel::RGB24);
            assert_eq!(output.pts(), Some(7));
            assert_eq!(&output.data(0)[..3], &[42, 42, 42]);
        }
    }

    #[test]
    fn scales_tagged_yuv_to_fixed_rgb_size_with_reused_storage() {
        let source = FrameSize {
            width: 16,
            height: 16,
        };
        let destination = FrameSize {
            width: 32,
            height: 24,
        };
        let mut scaler =
            Scaler::with_output_size(&source, &destination, Pixel::YUV444P, Pixel::RGB24).unwrap();
        let mut output = VideoFrame::empty();
        let mut previous = None;
        for (width, height, matrix, range, expected) in [
            (16, 16, Space::BT709, Range::JPEG, [150_u8, 82, 130]),
            (20, 18, Space::SMPTE170M, Range::MPEG, [149, 66, 130]),
            (20, 18, Space::BT709, Range::JPEG, [150, 82, 130]),
        ] {
            let mut input = VideoFrame::new(Pixel::YUV444P, width, height);
            for (plane, value) in [100, 144, 160].into_iter().enumerate() {
                input.data_mut(plane).fill(value);
            }
            input.set_color_space(matrix);
            input.set_color_range(range);
            scaler.scale_into(&input, &mut output).unwrap();
            assert_eq!((output.width(), output.height()), (32, 24));
            assert_eq!(output.color_space(), Space::RGB);
            assert_eq!(output.color_range(), Range::JPEG);
            let storage = output.data(0).as_ptr();
            if let Some(previous) = previous {
                assert_eq!(storage, previous);
            }
            previous = Some(storage);
            for y in 0..24 {
                let row = &output.data(0)[y * output.stride(0)..][..32 * 3];
                for pixel in row.chunks_exact(3) {
                    for (actual, reference) in pixel.iter().zip(expected) {
                        assert!(
                            actual.abs_diff(reference) <= 1,
                            "{matrix:?} {range:?}: {pixel:?} != {expected:?}"
                        );
                    }
                }
            }
        }
    }
}

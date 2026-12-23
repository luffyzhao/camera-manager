//! 平台无关的软件像素格式转换。
//!
//! YUV 与 RGB 之间采用 BT.601 limited range；Gray8 使用 full-range luma。
//! YUV 之间的转换不重走 RGB，避免额外的色度精度损失。

#![forbid(unsafe_code)]

use crate::error::{Error, Result};
use crate::frame::{Frame, PixelFormat, Resolution};

impl Frame {
    /// 将帧转换为指定的像素格式，原帧保持不变。
    ///
    /// 当前支持所有未压缩格式之间的转换；涉及 [`PixelFormat::Mjpeg`] 的
    /// 编码或解码返回 [`Error::UnsupportedConversion`]。目标格式与当前格式
    /// 相同时直接克隆，不检查或改动帧数据。
    ///
    /// 颜色约定：
    ///
    /// - YUV 与 RGB 之间使用 BT.601 limited range；输出 Alpha 固定为 255。
    /// - RGB 转 Gray8 使用 BT.601 full-range luma；Gray8 转 RGB 时复制灰度值。
    /// - YUV 转 Gray8 将 limited-range Y 扩展到 full range，忽略色度。
    /// - RGB/Gray8 转 YUV 时，色度按每个采样块的 2x1（YUYV）或 2x2
    ///   （NV12/I420）像素求平均；边缘不足一个采样块时使用实际像素。
    ///
    /// 分辨率与采集时间戳保持不变。输入数据长度不符合格式布局时返回
    /// [`Error::InvalidFrameData`]。YUYV 要求偶数宽度，NV12/I420 支持奇数尺寸，
    /// 此时色度平面尺寸向上取整。
    ///
    /// 该方法是同步 CPU 计算。在 async 任务中转换高分辨率帧时，应通过
    /// `tokio::task::spawn_blocking` 或专用线程执行，避免阻塞异步运行时。
    pub fn convert_to(&self, target: PixelFormat) -> Result<Frame> {
        convert_frame(self, target)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PackedFormat {
    Rgb24,
    Bgr24,
    Rgba,
    Bgra,
    Gray8,
}

impl PackedFormat {
    fn from_pixel_format(format: PixelFormat) -> Option<Self> {
        match format {
            PixelFormat::Rgb24 => Some(Self::Rgb24),
            PixelFormat::Bgr24 => Some(Self::Bgr24),
            PixelFormat::Rgba => Some(Self::Rgba),
            PixelFormat::Bgra => Some(Self::Bgra),
            PixelFormat::Gray8 => Some(Self::Gray8),
            _ => None,
        }
    }

    fn pixel_format(self) -> PixelFormat {
        match self {
            Self::Rgb24 => PixelFormat::Rgb24,
            Self::Bgr24 => PixelFormat::Bgr24,
            Self::Rgba => PixelFormat::Rgba,
            Self::Bgra => PixelFormat::Bgra,
            Self::Gray8 => PixelFormat::Gray8,
        }
    }

    fn bytes_per_pixel(self) -> usize {
        match self {
            Self::Rgb24 | Self::Bgr24 => 3,
            Self::Rgba | Self::Bgra => 4,
            Self::Gray8 => 1,
        }
    }

    fn read(self, pixel: &[u8]) -> Rgb {
        match self {
            Self::Rgb24 => Rgb::new(pixel[0], pixel[1], pixel[2]),
            Self::Bgr24 => Rgb::new(pixel[2], pixel[1], pixel[0]),
            Self::Rgba => Rgb::new(pixel[0], pixel[1], pixel[2]),
            Self::Bgra => Rgb::new(pixel[2], pixel[1], pixel[0]),
            Self::Gray8 => Rgb::new(pixel[0], pixel[0], pixel[0]),
        }
    }

    fn read_at(self, data: &[u8], index: usize) -> Rgb {
        let stride = self.bytes_per_pixel();
        self.read(&data[index * stride..(index + 1) * stride])
    }

    fn write(self, pixel: &mut [u8], rgb: Rgb) {
        match self {
            Self::Rgb24 => pixel[..3].copy_from_slice(&[rgb.r, rgb.g, rgb.b]),
            Self::Bgr24 => pixel[..3].copy_from_slice(&[rgb.b, rgb.g, rgb.r]),
            Self::Rgba => pixel[..4].copy_from_slice(&[rgb.r, rgb.g, rgb.b, 255]),
            Self::Bgra => pixel[..4].copy_from_slice(&[rgb.b, rgb.g, rgb.r, 255]),
            Self::Gray8 => pixel[0] = rgb_to_gray(rgb),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum YuvFormat {
    Yuyv,
    Nv12,
    I420,
}

impl YuvFormat {
    fn from_pixel_format(format: PixelFormat) -> Option<Self> {
        match format {
            PixelFormat::Yuyv => Some(Self::Yuyv),
            PixelFormat::Nv12 => Some(Self::Nv12),
            PixelFormat::I420 => Some(Self::I420),
            _ => None,
        }
    }

    fn pixel_format(self) -> PixelFormat {
        match self {
            Self::Yuyv => PixelFormat::Yuyv,
            Self::Nv12 => PixelFormat::Nv12,
            Self::I420 => PixelFormat::I420,
        }
    }

    fn chroma_dimensions(self, width: usize, height: usize) -> (usize, usize) {
        match self {
            Self::Yuyv => (width / 2, height),
            Self::Nv12 | Self::I420 => (width.div_ceil(2), height.div_ceil(2)),
        }
    }

    fn sampling_block_height(self) -> usize {
        match self {
            Self::Yuyv => 1,
            Self::Nv12 | Self::I420 => 2,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Rgb {
    r: u8,
    g: u8,
    b: u8,
}

impl Rgb {
    fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }
}

#[derive(Debug, Clone, Copy)]
struct Yuv {
    y: u8,
    u: u8,
    v: u8,
}

struct YuvPlanes {
    width: usize,
    height: usize,
    chroma_width: usize,
    chroma_height: usize,
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
}

impl YuvPlanes {
    fn uv_at(&self, x: usize, y: usize) -> (u8, u8) {
        let chroma_y = if self.chroma_height == self.height {
            y
        } else {
            y / 2
        };
        let index = chroma_y * self.chroma_width + x / 2;
        (self.u[index], self.v[index])
    }

    fn uv_for_target(&self, target: YuvFormat, x: usize, y: usize) -> (u8, u8) {
        match target {
            YuvFormat::Yuyv => self.uv_at(x * 2, y),
            YuvFormat::Nv12 | YuvFormat::I420 => {
                let index = y * self.chroma_width + x;
                if self.chroma_height != self.height {
                    return (self.u[index], self.v[index]);
                }

                let first = y * 2 * self.chroma_width + x;
                let second_row = (y * 2 + 1).min(self.height - 1);
                let second = second_row * self.chroma_width + x;
                (
                    average_two(self.u[first], self.u[second]),
                    average_two(self.v[first], self.v[second]),
                )
            }
        }
    }
}

fn convert_frame(frame: &Frame, target: PixelFormat) -> Result<Frame> {
    let source = frame.format();
    if source == target {
        return Ok(frame.clone());
    }
    if source == PixelFormat::Mjpeg || target == PixelFormat::Mjpeg {
        return Err(unsupported_conversion(source, target));
    }

    validate_frame_data(frame)?;
    expected_len(target, frame.resolution())?;

    if let Some(source_format) = PackedFormat::from_pixel_format(source) {
        if let Some(target_format) = PackedFormat::from_pixel_format(target) {
            return packed_to_packed(frame, source_format, target_format);
        }
        if let Some(target_format) = YuvFormat::from_pixel_format(target) {
            return packed_to_yuv(frame, source_format, target_format);
        }
    }

    if let Some(source_format) = YuvFormat::from_pixel_format(source) {
        if let Some(target_format) = PackedFormat::from_pixel_format(target) {
            return yuv_to_packed(frame, source_format, target_format);
        }
        if let Some(target_format) = YuvFormat::from_pixel_format(target) {
            let planes = decode_yuv(frame, source_format)?;
            return encode_yuv(planes, target_format, frame);
        }
    }

    Err(unsupported_conversion(source, target))
}

fn packed_to_packed(frame: &Frame, source: PackedFormat, target: PackedFormat) -> Result<Frame> {
    let mut data = vec![0; expected_len(target.pixel_format(), frame.resolution())?];
    for (source_pixel, target_pixel) in frame
        .data()
        .chunks_exact(source.bytes_per_pixel())
        .zip(data.chunks_exact_mut(target.bytes_per_pixel()))
    {
        target.write(target_pixel, source.read(source_pixel));
    }
    Ok(rebuild_frame(frame, target.pixel_format(), data))
}

fn packed_to_yuv(frame: &Frame, source: PackedFormat, target: YuvFormat) -> Result<Frame> {
    let (width, height) = dimensions(frame.resolution())?;
    let pixel_count = width * height;
    let (chroma_width, chroma_height) = target.chroma_dimensions(width, height);
    let mut planes = YuvPlanes {
        width,
        height,
        chroma_width,
        chroma_height,
        y: vec![0; pixel_count],
        u: vec![0; chroma_width * chroma_height],
        v: vec![0; chroma_width * chroma_height],
    };

    for (source_pixel, y) in frame
        .data()
        .chunks_exact(source.bytes_per_pixel())
        .zip(planes.y.iter_mut())
    {
        *y = rgb_to_yuv(source.read(source_pixel)).y;
    }

    let block_height = target.sampling_block_height();
    for chroma_y in 0..chroma_height {
        for chroma_x in 0..chroma_width {
            let mut sum_u = 0u32;
            let mut sum_v = 0u32;
            let mut samples = 0u32;
            for dy in 0..block_height {
                let y = chroma_y * block_height + dy;
                if y >= height {
                    continue;
                }
                for dx in 0..2 {
                    let x = chroma_x * 2 + dx;
                    if x >= width {
                        continue;
                    }
                    let rgb = source.read_at(frame.data(), y * width + x);
                    let yuv = rgb_to_yuv(rgb);
                    sum_u += u32::from(yuv.u);
                    sum_v += u32::from(yuv.v);
                    samples += 1;
                }
            }
            let index = chroma_y * chroma_width + chroma_x;
            planes.u[index] = rounded_average(sum_u, samples);
            planes.v[index] = rounded_average(sum_v, samples);
        }
    }

    encode_yuv(planes, target, frame)
}

fn decode_yuv(frame: &Frame, format: YuvFormat) -> Result<YuvPlanes> {
    let (width, height) = dimensions(frame.resolution())?;
    let pixel_count = width * height;
    let (chroma_width, chroma_height) = format.chroma_dimensions(width, height);
    let chroma_count = chroma_width * chroma_height;
    let mut planes = YuvPlanes {
        width,
        height,
        chroma_width,
        chroma_height,
        y: vec![0; pixel_count],
        u: vec![0; chroma_count],
        v: vec![0; chroma_count],
    };

    match format {
        YuvFormat::Yuyv => {
            for (pair_index, source) in frame.data().chunks_exact(4).enumerate() {
                let chroma_y = pair_index / chroma_width;
                let chroma_x = pair_index % chroma_width;
                let pixel_index = chroma_y * width + chroma_x * 2;
                planes.y[pixel_index] = source[0];
                planes.y[pixel_index + 1] = source[2];
                planes.u[pair_index] = source[1];
                planes.v[pair_index] = source[3];
            }
        }
        YuvFormat::Nv12 => {
            let (source_y, source_uv) = frame.data().split_at(pixel_count);
            planes.y.copy_from_slice(source_y);
            for (index, uv) in source_uv.chunks_exact(2).enumerate() {
                planes.u[index] = uv[0];
                planes.v[index] = uv[1];
            }
        }
        YuvFormat::I420 => {
            let (source_y, source_chroma) = frame.data().split_at(pixel_count);
            let (source_u, source_v) = source_chroma.split_at(chroma_count);
            planes.y.copy_from_slice(source_y);
            planes.u.copy_from_slice(source_u);
            planes.v.copy_from_slice(source_v);
        }
    }

    Ok(planes)
}

fn encode_yuv(planes: YuvPlanes, target: YuvFormat, source: &Frame) -> Result<Frame> {
    let mut data = vec![0; expected_len(target.pixel_format(), source.resolution())?];
    let pixel_count = planes.width * planes.height;

    match target {
        YuvFormat::Yuyv => {
            for (pair_index, target_pixel) in data.chunks_exact_mut(4).enumerate() {
                let y = pair_index / planes.chroma_width;
                let x = pair_index % planes.chroma_width;
                let pixel_index = y * planes.width + x * 2;
                let (u, v) = planes.uv_for_target(target, x, y);
                target_pixel.copy_from_slice(&[
                    planes.y[pixel_index],
                    u,
                    planes.y[pixel_index + 1],
                    v,
                ]);
            }
        }
        YuvFormat::Nv12 => {
            let (target_y, target_uv) = data.split_at_mut(pixel_count);
            target_y.copy_from_slice(&planes.y);
            for (index, target_pixel) in target_uv.chunks_exact_mut(2).enumerate() {
                let y = index / planes.chroma_width;
                let x = index % planes.chroma_width;
                let (u, v) = planes.uv_for_target(target, x, y);
                target_pixel.copy_from_slice(&[u, v]);
            }
        }
        YuvFormat::I420 => {
            let chroma_count = planes.chroma_width * planes.height.div_ceil(2);
            let (target_y, target_chroma) = data.split_at_mut(pixel_count);
            let (target_u, target_v) = target_chroma.split_at_mut(chroma_count);
            target_y.copy_from_slice(&planes.y);
            for index in 0..chroma_count {
                let y = index / planes.chroma_width;
                let x = index % planes.chroma_width;
                let (u, v) = planes.uv_for_target(target, x, y);
                target_u[index] = u;
                target_v[index] = v;
            }
        }
    }

    Ok(rebuild_frame(source, target.pixel_format(), data))
}

fn yuv_to_packed(frame: &Frame, source: YuvFormat, target: PackedFormat) -> Result<Frame> {
    let planes = decode_yuv(frame, source)?;
    let mut data = vec![0; expected_len(target.pixel_format(), frame.resolution())?];

    for (index, target_pixel) in data.chunks_exact_mut(target.bytes_per_pixel()).enumerate() {
        if target == PackedFormat::Gray8 {
            target_pixel[0] = limited_y_to_gray(planes.y[index]);
            continue;
        }
        let x = index % planes.width;
        let y = index / planes.width;
        let (u, v) = planes.uv_at(x, y);
        target.write(target_pixel, yuv_to_rgb(planes.y[index], u, v));
    }

    Ok(rebuild_frame(frame, target.pixel_format(), data))
}

fn rebuild_frame(source: &Frame, format: PixelFormat, data: Vec<u8>) -> Frame {
    Frame::new(data, format, source.resolution(), source.timestamp())
}

fn unsupported_conversion(from: PixelFormat, to: PixelFormat) -> Error {
    Error::UnsupportedConversion { from, to }
}

fn invalid_data(message: String) -> Error {
    Error::InvalidFrameData(message)
}

fn dimensions(resolution: Resolution) -> Result<(usize, usize)> {
    if resolution.width() == 0 || resolution.height() == 0 {
        return Err(invalid_data(format!(
            "frame resolution must be non-zero, got {resolution}"
        )));
    }
    let width = usize::try_from(resolution.width())
        .map_err(|_| invalid_data(format!("frame width is too large: {resolution}")))?;
    let height = usize::try_from(resolution.height())
        .map_err(|_| invalid_data(format!("frame height is too large: {resolution}")))?;
    Ok((width, height))
}

fn checked_size(size: Option<usize>, resolution: Resolution) -> Result<usize> {
    size.ok_or_else(|| invalid_data(format!("frame dimensions are too large: {resolution}")))
}

fn expected_len(format: PixelFormat, resolution: Resolution) -> Result<usize> {
    let (width, height) = dimensions(resolution)?;
    let pixel_count = checked_size(width.checked_mul(height), resolution)?;
    let pixel_bytes =
        |bytes_per_pixel| checked_size(pixel_count.checked_mul(bytes_per_pixel), resolution);

    match format {
        PixelFormat::Rgb24 | PixelFormat::Bgr24 => pixel_bytes(3),
        PixelFormat::Rgba | PixelFormat::Bgra => pixel_bytes(4),
        PixelFormat::Gray8 => Ok(pixel_count),
        PixelFormat::Yuyv => {
            if width % 2 != 0 {
                return Err(invalid_data(format!(
                    "YUYV requires an even width, got {resolution}"
                )));
            }
            pixel_bytes(2)
        }
        PixelFormat::Nv12 => {
            let chroma = checked_size(
                width
                    .div_ceil(2)
                    .checked_mul(height.div_ceil(2))
                    .and_then(|size| size.checked_mul(2)),
                resolution,
            )?;
            checked_size(pixel_count.checked_add(chroma), resolution)
        }
        PixelFormat::I420 => {
            let plane = checked_size(
                width.div_ceil(2).checked_mul(height.div_ceil(2)),
                resolution,
            )?;
            let chroma = checked_size(plane.checked_mul(2), resolution)?;
            checked_size(pixel_count.checked_add(chroma), resolution)
        }
        PixelFormat::Mjpeg => Err(invalid_data(
            "MJPEG has no uncompressed frame length".into(),
        )),
    }
}

fn validate_frame_data(frame: &Frame) -> Result<()> {
    let expected = expected_len(frame.format(), frame.resolution())?;
    if frame.data().len() != expected {
        return Err(invalid_data(format!(
            "{:?} frame at {} requires {expected} bytes, got {}",
            frame.format(),
            frame.resolution(),
            frame.data().len()
        )));
    }
    Ok(())
}

fn rgb_to_gray(rgb: Rgb) -> u8 {
    let r = i32::from(rgb.r);
    let g = i32::from(rgb.g);
    let b = i32::from(rgb.b);
    clamp_u8((19_595 * r + 38_470 * g + 7_471 * b + 32_768) >> 16)
}

fn rgb_to_yuv(rgb: Rgb) -> Yuv {
    let r = i32::from(rgb.r);
    let g = i32::from(rgb.g);
    let b = i32::from(rgb.b);
    Yuv {
        y: clamp_u8(((16_829 * r + 33_039 * g + 6_416 * b + 32_768) >> 16) + 16),
        u: clamp_u8(((-9_714 * r - 19_070 * g + 28_784 * b + 32_768) >> 16) + 128),
        v: clamp_u8(((28_784 * r - 24_118 * g - 4_666 * b + 32_768) >> 16) + 128),
    }
}

fn yuv_to_rgb(y: u8, u: u8, v: u8) -> Rgb {
    let c = i32::from(y) - 16;
    let d = i32::from(u) - 128;
    let e = i32::from(v) - 128;
    Rgb {
        r: clamp_u8((298 * c + 409 * e + 128) >> 8),
        g: clamp_u8((298 * c - 100 * d - 208 * e + 128) >> 8),
        b: clamp_u8((298 * c + 516 * d + 128) >> 8),
    }
}

fn limited_y_to_gray(y: u8) -> u8 {
    clamp_u8((298 * (i32::from(y) - 16) + 128) >> 8)
}

fn clamp_u8(value: i32) -> u8 {
    value.clamp(0, 255) as u8
}

fn average_two(a: u8, b: u8) -> u8 {
    (u16::from(a) + u16::from(b)).div_ceil(2) as u8
}

fn rounded_average(sum: u32, count: u32) -> u8 {
    ((sum + count / 2) / count) as u8
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    const UNCOMPRESSED: [PixelFormat; 8] = [
        PixelFormat::Rgb24,
        PixelFormat::Bgr24,
        PixelFormat::Rgba,
        PixelFormat::Bgra,
        PixelFormat::Gray8,
        PixelFormat::Yuyv,
        PixelFormat::Nv12,
        PixelFormat::I420,
    ];

    fn test_frame(format: PixelFormat, width: u32, height: u32) -> Frame {
        let resolution = Resolution::new(width, height);
        let len = expected_len(format, resolution).expect("valid test dimensions");
        let data = (0..len)
            .map(|index| ((index * 37 + 11) % 256) as u8)
            .collect();
        Frame::new(data, format, resolution, Duration::from_millis(123))
    }

    #[test]
    fn packed_layouts_convert_directly() {
        let frame = Frame::new(
            vec![255, 0, 0, 0, 255, 0],
            PixelFormat::Rgb24,
            Resolution::new(2, 1),
            Duration::ZERO,
        );
        let bgr = frame.convert_to(PixelFormat::Bgr24).expect("BGR");
        assert_eq!(bgr.data(), &[0, 0, 255, 0, 255, 0]);
        let rgba = frame.convert_to(PixelFormat::Rgba).expect("RGBA");
        assert_eq!(rgba.data(), &[255, 0, 0, 255, 0, 255, 0, 255]);
        let bgra = frame.convert_to(PixelFormat::Bgra).expect("BGRA");
        assert_eq!(bgra.data(), &[0, 0, 255, 255, 0, 255, 0, 255]);
    }

    #[test]
    fn rgb_to_i420_uses_bt601_limited_range() {
        let frame = Frame::new(
            vec![255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 255],
            PixelFormat::Rgb24,
            Resolution::new(2, 2),
            Duration::ZERO,
        );
        let converted = frame.convert_to(PixelFormat::I420).expect("I420");
        assert_eq!(converted.data(), &[81, 145, 41, 235, 128, 128]);
    }

    #[test]
    fn nv12_to_bgra_uses_shared_chroma_and_opaque_alpha() {
        let frame = Frame::new(
            vec![81, 81, 81, 81, 90, 240],
            PixelFormat::Nv12,
            Resolution::new(2, 2),
            Duration::ZERO,
        );
        let converted = frame.convert_to(PixelFormat::Bgra).expect("BGRA");
        assert_eq!(converted.data(), &[0, 0, 255, 255].repeat(4));
    }

    #[test]
    fn nv12_and_i420_preserve_planes() {
        let nv12 = Frame::new(
            vec![1, 2, 3, 4, 5, 6, 7, 8, 128, 64, 90, 120],
            PixelFormat::Nv12,
            Resolution::new(4, 2),
            Duration::from_millis(9),
        );
        let i420 = nv12.convert_to(PixelFormat::I420).expect("I420");
        assert_eq!(i420.data(), &[1, 2, 3, 4, 5, 6, 7, 8, 128, 90, 64, 120]);
        assert_eq!(i420.timestamp(), Duration::from_millis(9));
        let round_trip = i420.convert_to(PixelFormat::Nv12).expect("NV12");
        assert_eq!(round_trip.data(), nv12.data());
    }

    #[test]
    fn yuyv_to_nv12_averages_vertical_chroma() {
        let yuyv = Frame::new(
            vec![10, 40, 20, 60, 30, 80, 40, 100],
            PixelFormat::Yuyv,
            Resolution::new(2, 2),
            Duration::ZERO,
        );
        let nv12 = yuyv.convert_to(PixelFormat::Nv12).expect("NV12");
        assert_eq!(nv12.data(), &[10, 20, 30, 40, 60, 80]);
        let round_trip = nv12.convert_to(PixelFormat::Yuyv).expect("YUYV");
        assert_eq!(round_trip.data(), &[10, 60, 20, 80, 30, 60, 40, 80]);
    }

    #[test]
    fn gray_conversion_has_explicit_range_semantics() {
        let rgb = Frame::new(
            vec![0, 0, 0, 255, 255, 255],
            PixelFormat::Rgb24,
            Resolution::new(2, 1),
            Duration::ZERO,
        );
        let gray = rgb.convert_to(PixelFormat::Gray8).expect("Gray8");
        assert_eq!(gray.data(), &[0, 255]);
        let i420 = gray.convert_to(PixelFormat::I420).expect("I420");
        assert_eq!(i420.data(), &[16, 235, 128, 128]);
        let expanded = i420.convert_to(PixelFormat::Gray8).expect("Gray8");
        assert_eq!(expanded.data(), &[0, 255]);
    }

    #[test]
    fn all_uncompressed_format_pairs_convert() {
        for source in UNCOMPRESSED {
            let frame = test_frame(source, 4, 4);
            for target in UNCOMPRESSED {
                let converted = frame
                    .convert_to(target)
                    .unwrap_or_else(|error| panic!("{source:?} -> {target:?} failed: {error}"));
                assert_eq!(converted.format(), target);
                assert_eq!(converted.resolution(), frame.resolution());
                assert_eq!(converted.timestamp(), frame.timestamp());
                assert_eq!(
                    converted.data().len(),
                    expected_len(target, frame.resolution()).expect("target length"),
                    "{source:?} -> {target:?}"
                );
            }
        }
    }

    #[test]
    fn identity_conversion_clones_without_changing_data() {
        let frame = test_frame(PixelFormat::Nv12, 4, 2);
        let converted = frame.convert_to(PixelFormat::Nv12).expect("identity");
        assert_eq!(converted, frame);
    }

    #[test]
    fn mjpeg_encoding_and_decoding_are_explicitly_unsupported() {
        let jpeg = Frame::new(
            vec![0xff, 0xd8, 0xff, 0xd9],
            PixelFormat::Mjpeg,
            Resolution::new(1, 1),
            Duration::ZERO,
        );
        assert!(matches!(
            jpeg.convert_to(PixelFormat::Rgb24),
            Err(Error::UnsupportedConversion {
                from: PixelFormat::Mjpeg,
                to: PixelFormat::Rgb24
            })
        ));
        let rgb = test_frame(PixelFormat::Rgb24, 1, 1);
        assert!(matches!(
            rgb.convert_to(PixelFormat::Mjpeg),
            Err(Error::UnsupportedConversion {
                from: PixelFormat::Rgb24,
                to: PixelFormat::Mjpeg
            })
        ));
    }

    #[test]
    fn invalid_source_length_is_rejected() {
        let frame = Frame::new(
            vec![0; 11],
            PixelFormat::Rgb24,
            Resolution::new(2, 2),
            Duration::ZERO,
        );
        assert!(matches!(
            frame.convert_to(PixelFormat::Rgba),
            Err(Error::InvalidFrameData(_))
        ));
    }

    #[test]
    fn zero_resolution_is_rejected() {
        let frame = Frame::new(
            Vec::new(),
            PixelFormat::Rgb24,
            Resolution::new(0, 2),
            Duration::ZERO,
        );
        assert!(matches!(
            frame.convert_to(PixelFormat::Gray8),
            Err(Error::InvalidFrameData(_))
        ));
    }

    #[test]
    fn odd_width_yuyv_is_rejected() {
        let frame = test_frame(PixelFormat::Rgb24, 3, 2);
        assert!(matches!(
            frame.convert_to(PixelFormat::Yuyv),
            Err(Error::InvalidFrameData(_))
        ));
    }

    #[test]
    fn odd_sized_420_frames_use_ceil_chroma_dimensions() {
        let frame = test_frame(PixelFormat::Rgb24, 3, 3);
        for target in [PixelFormat::Nv12, PixelFormat::I420] {
            let converted = frame.convert_to(target).expect("odd-sized 4:2:0");
            assert_eq!(converted.data().len(), 17);
            let rgb = converted.convert_to(PixelFormat::Rgb24).expect("RGB");
            assert_eq!(rgb.data().len(), 27);
            assert_eq!(rgb.resolution(), Resolution::new(3, 3));
        }
    }
}

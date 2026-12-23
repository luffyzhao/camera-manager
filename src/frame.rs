//! 平台无关的视频帧类型。
//!
//! 后端把平台原生帧（MediaFoundation sample / `CMSampleBuffer` / V4L2 buffer）
//! 收敛成 [`Frame`] 交给上层；像素格式用 [`PixelFormat`] 统一描述，布局约定
//! 见各变体的文档。

#![forbid(unsafe_code)]

use std::fmt;
use std::time::Duration;

/// 帧分辨率（像素）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Resolution {
    width: u32,
    height: u32,
}

impl Resolution {
    /// 创建分辨率。`width` / `height` 为像素数，应大于 0（后端不产出 0 尺寸帧）。
    pub fn new(width: u32, height: u32) -> Self {
        Self { width, height }
    }

    /// 宽度（像素）。
    pub fn width(&self) -> u32 {
        self.width
    }

    /// 高度（像素）。
    pub fn height(&self) -> u32 {
        self.height
    }

    /// 总像素数（`width * height`）。
    pub fn pixel_count(&self) -> u64 {
        u64::from(self.width) * u64::from(self.height)
    }
}

impl fmt::Display for Resolution {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}x{}", self.width, self.height)
    }
}

impl From<(u32, u32)> for Resolution {
    fn from((width, height): (u32, u32)) -> Self {
        Self::new(width, height)
    }
}

/// 像素格式。
///
/// 用 `#[non_exhaustive]` 标记：后端以后可能补充新格式，下游 `match`
/// 必须带通配分支。未列出的平台原生格式由后端先转换成下表之一再上交；
/// 无法无损转换时后端返回 [`crate`] 错误而非静默换格式（待 error 模块落地）。
///
/// 内存布局约定：帧数据**紧密排列**（无行 padding）；planar 格式的各平面
/// 按变体文档中的顺序首尾相接，stride 等于该平面宽度。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum PixelFormat {
    /// 打包 RGB，每像素 3 字节，内存序 R、G、B。
    Rgb24,
    /// 打包 BGR，每像素 3 字节，内存序 B、G、R。
    Bgr24,
    /// 打包 RGBA，每像素 4 字节，内存序 R、G、B、A。
    Rgba,
    /// 打包 BGRA，每像素 4 字节，内存序 B、G、R、A。
    Bgra,
    /// 8 位灰度，每像素 1 字节。
    Gray8,
    /// YUV 4:2:2 打包，每 2 像素 4 字节，内存序 Y0、U、Y1、V。
    Yuyv,
    /// YUV 4:2:0 半平面：完整 Y 平面后接交错 UV 平面（每 2x2 像素 2 字节）。
    Nv12,
    /// YUV 4:2:0 三平面：Y 平面、U 平面、V 平面依次排列（各 1/4 分辨率）。
    I420,
    /// MJPEG 压缩流，一帧即一张完整 JPEG。不解码，原样上交。
    Mjpeg,
}

impl PixelFormat {
    /// 是否为压缩格式（`true` 时 [`Frame`] 数据不是原始像素）。
    pub fn is_compressed(&self) -> bool {
        matches!(self, Self::Mjpeg)
    }

    /// 是否为多平面格式（数据由多个首尾相接的平面组成）。
    pub fn is_planar(&self) -> bool {
        matches!(self, Self::Nv12 | Self::I420)
    }
}

/// 一帧视频画面。
///
/// 数据当前由 `Vec<u8>` 独占持有；后续若要多订阅者零拷贝共享，会换成
/// `Bytes`（0.x 阶段的 breaking 变更，届时见 CHANGELOG）。
///
/// [`Frame`] 是 `Send + Sync`，可安全跨线程交付（frame 流 channel 的载荷）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    data: Vec<u8>,
    format: PixelFormat,
    resolution: Resolution,
    timestamp: Duration,
}

impl Frame {
    /// 由平台后端构造一帧。上层代码不应调用此方法。
    ///
    /// - `data`：紧密排列的帧数据，布局见 [`PixelFormat`] 变体文档
    /// - `timestamp`：采集时刻的单调时钟读数（同一台设备内可比、可算帧间隔；
    ///   起点平台相关，不要当墙钟时间用）
    #[doc(hidden)]
    pub fn new(
        data: Vec<u8>,
        format: PixelFormat,
        resolution: Resolution,
        timestamp: Duration,
    ) -> Self {
        Self {
            data,
            format,
            resolution,
            timestamp,
        }
    }

    /// 帧数据（布局见 [`Frame::format`] 对应变体的文档）。
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    /// 消耗帧并取回数据缓冲区（避免拷贝；缓冲区可复用）。
    pub fn into_data(self) -> Vec<u8> {
        self.data
    }

    /// 像素格式。
    pub fn format(&self) -> PixelFormat {
        self.format
    }

    /// 分辨率。
    pub fn resolution(&self) -> Resolution {
        self.resolution
    }

    /// 采集时刻（单调时钟，见 [`Frame::new`] 的说明）。
    pub fn timestamp(&self) -> Duration {
        self.timestamp
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolution_basics() {
        let r = Resolution::new(1920, 1080);
        assert_eq!(r.width(), 1920);
        assert_eq!(r.height(), 1080);
        assert_eq!(r.pixel_count(), 1920 * 1080);
        assert_eq!(r.to_string(), "1920x1080");
        assert_eq!(Resolution::from((1280, 720)), Resolution::new(1280, 720));
    }

    #[test]
    fn pixel_format_classification() {
        assert!(PixelFormat::Mjpeg.is_compressed());
        assert!(!PixelFormat::Rgb24.is_compressed());
        assert!(PixelFormat::Nv12.is_planar());
        assert!(PixelFormat::I420.is_planar());
        assert!(!PixelFormat::Yuyv.is_planar());
    }

    #[test]
    fn frame_accessors_and_into_data() {
        let frame = Frame::new(
            vec![0u8; 4],
            PixelFormat::Gray8,
            Resolution::new(2, 2),
            Duration::from_millis(33),
        );
        assert_eq!(frame.data(), &[0u8; 4]);
        assert_eq!(frame.format(), PixelFormat::Gray8);
        assert_eq!(frame.resolution(), Resolution::new(2, 2));
        assert_eq!(frame.timestamp(), Duration::from_millis(33));
        assert_eq!(frame.into_data(), vec![0u8; 4]);
    }

    #[test]
    fn frame_is_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Frame>();
        assert_send_sync::<PixelFormat>();
        assert_send_sync::<Resolution>();
    }
}

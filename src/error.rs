//! 统一错误类型。
//!
//! 整个 crate 的公开 API 只返回 [`Error`]（经 [`Result`] 别名）；
//! 平台原生错误一律包进 [`Error::Backend`] 的 `#[source]`，**不允许**
//! 把平台原生类型泄露进公开签名（保持公共 API 平台无关）。

#![forbid(unsafe_code)]

use crate::device::DeviceId;
use crate::frame::PixelFormat;

/// crate 统一错误类型。
///
/// 用 `#[non_exhaustive]` 标记：后续会补充新变体（如超时、会话已关闭），
/// 下游 `match` 必须带通配分支。
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// 系统里没有任何可用摄像头（设备枚举结果为空）。
    #[error("no camera found")]
    NoDevice,

    /// 按 id 找设备时设备不存在（可能已拔出或从未存在）。
    #[error("camera device not found: {0}")]
    DeviceNotFound(DeviceId),

    /// 设备被占用或当前不可用（被其他进程独占、权限被拒等）。
    #[error("device busy or unavailable: {0}")]
    DeviceUnavailable(String),

    /// 后端无法把平台原生格式无损转换为请求的像素格式。
    #[error("unsupported format: {0:?}")]
    UnsupportedFormat(PixelFormat),

    /// 不支持请求的像素格式转换。
    #[error("unsupported pixel format conversion: {from:?} -> {to:?}")]
    UnsupportedConversion {
        /// 源像素格式。
        from: PixelFormat,
        /// 目标像素格式。
        to: PixelFormat,
    },

    /// 帧的声明信息与实际数据不一致，无法转换。
    #[error("invalid frame data: {0}")]
    InvalidFrameData(String),

    /// 平台后端报错。原始错误在 `source()` 链上，可 `downcast` 取回。
    #[error("platform backend error: {0}")]
    Backend(#[source] Box<dyn std::error::Error + Send + Sync>),
}

/// crate 统一 `Result` 别名。
pub type Result<T> = std::result::Result<T, Error>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_messages() {
        assert_eq!(Error::NoDevice.to_string(), "no camera found");
        assert_eq!(
            Error::DeviceNotFound(DeviceId::new("/dev/video0")).to_string(),
            "camera device not found: /dev/video0"
        );
        assert_eq!(
            Error::DeviceUnavailable("in use".into()).to_string(),
            "device busy or unavailable: in use"
        );
        assert_eq!(
            Error::UnsupportedFormat(PixelFormat::Mjpeg).to_string(),
            "unsupported format: Mjpeg"
        );
    }

    #[test]
    fn backend_error_source_chain() {
        use std::error::Error as _;
        let io_err = std::io::Error::other("mf init failed");
        let err = Error::Backend(Box::new(io_err));
        assert_eq!(err.to_string(), "platform backend error: mf init failed");
        let source = err.source().expect("backend error must carry source");
        assert_eq!(source.to_string(), "mf init failed");
    }

    #[test]
    fn error_is_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Error>();
    }
}

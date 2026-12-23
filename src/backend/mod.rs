//! 平台后端抽象与实现选择。
//!
//! 各平台后端把原生摄像头 API（Windows MediaFoundation / macOS AVFoundation /
//! Linux V4L2）收敛为统一的 [`Backend`] trait；公共 API（[`crate::session`]）
//! 只面对本 trait，不接触任何平台原生类型。

// 注意：本模块不能声明 #![forbid(unsafe_code)]——子模块 windows 是 crate 内
// 唯一的 unsafe 豁免点，forbid 无法被 allow 覆盖。crate 根的 deny 已覆盖本文件。

use std::future::Future;
use std::pin::Pin;
#[cfg(any(target_os = "windows", target_os = "linux"))]
use std::sync::Arc;

use tokio::sync::broadcast;

use crate::device::{DeviceId, DeviceInfo};
use crate::error::Result;
use crate::frame::Frame;

#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "windows")]
pub mod windows;

/// 帧流 channel 容量（每订阅者）。
///
/// 背压策略：**慢订阅者丢旧帧、保最新画面**——`broadcast` 缓冲满后最旧的帧
/// 被丢弃，订阅者恢复时从最新帧继续（被丢帧数见
/// [`tokio::sync::broadcast::error::RecvError::Lagged`]）。
pub(crate) const FRAME_CHANNEL_CAPACITY: usize = 8;

/// 对象安全的 boxed future（`async fn` 直接进 trait 不利于 trait 对象的写法）。
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// 后端打开的会话：设备描述 + 帧流入口。
///
/// 帧数据是多订阅者共享的（`broadcast`），每个 receiver 拿到 [`Frame`] 的
/// 克隆（数据是 `Vec<u8>` 深拷贝，订阅者多时留意内存带宽）。
pub struct BackendSession {
    /// 被打开设备的描述（与枚举结果一致）。
    pub device: DeviceInfo,
    /// 帧流 receiver；新订阅者通过 `resubscribe()` 派生。
    pub frames: broadcast::Receiver<Frame>,
}

/// 平台后端统一接口。
///
/// 实现要求：
///
/// - 所有方法返回的 future 必须 `Send`（[`BoxFuture`] 已约束）
/// - 采集线程/任务的阻塞调用不得进 async 上下文（见 AGENTS.md 异步铁律）
/// - 会话生命周期由 channel 表达：所有 receiver 都 drop 后，后端必须停止
///   采集并释放设备（其他进程/句柄可重新打开）
pub trait Backend: Send + Sync {
    /// 枚举当前所有可用摄像头；为空时返回空 vec（由上层决定是否报
    /// [`crate::error::Error::NoDevice`]）。
    fn enumerate(&self) -> BoxFuture<'_, Result<Vec<DeviceInfo>>>;

    /// 按 id 打开设备并启动采集。
    ///
    /// 设备不存在返回 [`crate::error::Error::DeviceNotFound`]；被占用或权限
    /// 被拒返回 [`crate::error::Error::DeviceUnavailable`]。
    fn open<'a>(&'a self, id: &'a DeviceId) -> BoxFuture<'a, Result<BackendSession>>;
}

/// 当前平台的默认后端。
///
/// Windows 使用 MediaFoundation，Linux 使用 V4L2；macOS 原生后端尚未实现。
#[cfg(target_os = "windows")]
pub(crate) fn default_backend() -> Arc<dyn Backend> {
    Arc::new(windows::MfBackend)
}

/// Linux 默认后端（单平面 MMAP V4L2）。
#[cfg(target_os = "linux")]
pub(crate) fn default_backend() -> Arc<dyn Backend> {
    Arc::new(linux::V4lBackend)
}

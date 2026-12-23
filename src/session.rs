//! 摄像头会话与帧流订阅（公共 API）。
//!
//! 注意：Windows 的默认后端是 MediaFoundation，Linux 的默认后端是 V4L2
//! （[`enumerate_devices`] / [`CameraSession::open`]）；macOS 原生后端尚未实现。
//! 自定义后端请用 [`CameraSession::open_with`]。

#![forbid(unsafe_code)]

use std::sync::Arc;

use tokio::sync::broadcast;

#[cfg(any(target_os = "windows", target_os = "linux"))]
use crate::backend::default_backend;
use crate::backend::Backend;
use crate::device::{DeviceId, DeviceInfo};
use crate::error::{Error, Result};
use crate::frame::Frame;

/// 用默认后端枚举系统里所有可用摄像头。
///
/// Windows 使用 MediaFoundation，Linux 使用 V4L2；macOS 原生后端尚未实现。
/// 不支持的节点会被跳过；没有可用设备时返回空 vec。
#[cfg(any(target_os = "windows", target_os = "linux"))]
pub async fn enumerate_devices() -> Result<Vec<DeviceInfo>> {
    default_backend().enumerate().await
}

/// 一枚已打开摄像头的会话句柄。
///
/// 帧流是**多订阅者**模型（`broadcast`）：[`CameraSession::subscribe`]
/// 每调一次派生一个独立订阅者。背压策略为**丢旧帧保最新**（容量见
/// 源码 `FRAME_CHANNEL_CAPACITY`），慢订阅者丢帧后从最新帧继续。
///
/// `Drop` 语义：会话句柄与所有订阅者 drop 后，后端停止采集并释放设备。
#[derive(Debug)]
pub struct CameraSession {
    device: DeviceInfo,
    frames: broadcast::Receiver<Frame>,
}

impl CameraSession {
    /// 用默认后端打开设备。可用性同 [`enumerate_devices`]。
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    pub async fn open(id: &DeviceId) -> Result<Self> {
        Self::open_with(default_backend(), id).await
    }

    /// 用指定后端打开设备。
    ///
    /// 设备不存在返回 [`Error::DeviceNotFound`]；被占用或权限被拒返回
    /// [`Error::DeviceUnavailable`]。
    pub async fn open_with(backend: Arc<dyn Backend>, id: &DeviceId) -> Result<Self> {
        let session = backend.open(id).await?;
        tracing::debug!(device = %session.device.name(), "camera session opened");
        Ok(Self {
            device: session.device,
            frames: session.frames,
        })
    }

    /// 被打开设备的描述。
    pub fn device(&self) -> &DeviceInfo {
        &self.device
    }

    /// 派生一个新的帧流订阅者（从调用时刻之后的新帧开始收）。
    pub fn subscribe(&self) -> broadcast::Receiver<Frame> {
        self.frames.resubscribe()
    }

    /// 接收下一帧。
    ///
    /// 慢消费导致缓冲满时自动丢弃最旧帧、从最新帧继续（丢帧数记 debug
    /// 日志）。帧流被后端关闭时返回 [`Error::Backend`]。
    pub async fn next_frame(&mut self) -> Result<Frame> {
        loop {
            match self.frames.recv().await {
                Ok(frame) => return Ok(frame),
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::debug!(skipped, "frame subscriber lagged; oldest frames dropped");
                    continue;
                }
                Err(broadcast::error::RecvError::Closed) => {
                    return Err(Error::Backend("camera frame stream closed".into()));
                }
            }
        }
    }
}

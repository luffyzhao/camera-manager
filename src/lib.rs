//! `camera-manager`：跨平台桌面摄像头管理 crate（Windows / macOS / Linux）。
//!
//! 对外暴露 async (tokio) API：设备枚举、会话管理、帧流订阅。
//! 公共类型全部平台无关；平台差异收在 [`backend`] 模块中。
//!
//! 默认后端：Windows 为 MediaFoundation，Linux 为 V4L2；macOS 的默认后端入口
//! （[`session::enumerate_devices`] / [`CameraSession::open`]）待原生后端落地后
//! 提供，当前可用 [`CameraSession::open_with`] 接入自定义后端。

// unsafe 只豁免 src/backend/windows.rs（模块级 #![allow(unsafe_code)]，
// 见 AGENTS.md unsafe 约束）；纯逻辑模块各自 #![forbid(unsafe_code)]。
#![deny(unsafe_code)]
#![warn(missing_docs)]

mod convert;

pub mod backend;
pub mod device;
pub mod error;
pub mod frame;
pub mod session;

pub use device::{DeviceId, DeviceInfo, DeviceKind};
pub use error::{Error, Result};
pub use frame::{Frame, PixelFormat, Resolution};
#[cfg(any(target_os = "windows", target_os = "linux"))]
pub use session::enumerate_devices;
pub use session::CameraSession;

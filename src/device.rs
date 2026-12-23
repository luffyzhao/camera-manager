//! 平台无关的摄像头设备描述类型。
//!
//! 本模块只放「枚举设备」场景的类型：后端把平台原生设备信息收敛成
//! [`DeviceInfo`] 交给上层；上层不允许反向依赖任何平台原生类型。

#![forbid(unsafe_code)]

use std::fmt;

/// 设备稳定标识符。
///
/// 由平台后端生成（如 Windows 的设备路径、Linux 的 `/dev/video*`、macOS 的
/// `uniqueID`），格式平台相关，对上层**不透明**：只能比较相等性、做 map 键、
/// 传回给后端打开设备，不允许解析其内容。
///
/// 同一物理设备在同一次运行内 id 稳定；跨运行是否稳定由平台决定
/// （USB 设备换端口后 id 可能变化），持久化场景应以 [`DeviceInfo::name`]
/// 辅助匹配。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DeviceId(String);

impl DeviceId {
    /// 由平台后端构造一个设备 id。上层代码不应调用此方法。
    #[doc(hidden)]
    pub fn new(raw: impl Into<String>) -> Self {
        Self(raw.into())
    }

    /// id 的原始字符串形式，仅用于日志与调试输出。
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// 摄像头物理类别。
///
/// 用 `#[non_exhaustive]` 标记：后端以后可能补充新类别（如网络摄像头），
/// 下游 `match` 必须带通配分支。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum DeviceKind {
    /// 机身内置摄像头（笔记本前置摄像头等）。
    Builtin,
    /// USB 外接摄像头（UVC 设备）。
    Usb,
    /// 软件虚拟摄像头（OBS Virtual Camera 等）。
    Virtual,
}

/// 一枚摄像头的平台无关描述。
///
/// 由设备枚举返回；字段全部平台无关，平台特有的能力（像素格式、帧率档位）
/// 在打开会话后查询，见 crate 根的会话 API（待实现）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInfo {
    id: DeviceId,
    name: String,
    kind: DeviceKind,
}

impl DeviceInfo {
    /// 由平台后端构造设备描述。上层代码不应调用此方法。
    #[doc(hidden)]
    pub fn new(id: DeviceId, name: impl Into<String>, kind: DeviceKind) -> Self {
        Self {
            id,
            name: name.into(),
            kind,
        }
    }

    /// 设备稳定标识符，见 [`DeviceId`] 的稳定性说明。
    pub fn id(&self) -> &DeviceId {
        &self.id
    }

    /// 人类可读的设备名（如 `"Integrated Camera"`、`"Logitech C920"`）。
    ///
    /// 不保证唯一：两台同型号摄像头会返回相同的名字。
    pub fn name(&self) -> &str {
        &self.name
    }

    /// 设备物理类别。
    pub fn kind(&self) -> DeviceKind {
        self.kind
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_id_equality_and_display() {
        let a = DeviceId::new("/dev/video0");
        let b = DeviceId::new("/dev/video0");
        let c = DeviceId::new("USB\\VID_046D");
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_eq!(a.to_string(), "/dev/video0");
        assert_eq!(a.as_str(), "/dev/video0");
    }

    #[test]
    fn device_info_accessors() {
        let info = DeviceInfo::new(DeviceId::new("id-1"), "Logitech C920", DeviceKind::Usb);
        assert_eq!(info.id(), &DeviceId::new("id-1"));
        assert_eq!(info.name(), "Logitech C920");
        assert_eq!(info.kind(), DeviceKind::Usb);
    }

    #[test]
    fn device_kind_is_non_exhaustive_copy() {
        // 验证 Copy 语义与可哈希性（可用作 map 键）。
        let kind = DeviceKind::Builtin;
        let copied = kind;
        assert_eq!(kind, copied);
        let mut set = std::collections::HashSet::new();
        set.insert(DeviceKind::Virtual);
        assert!(set.contains(&DeviceKind::Virtual));
    }
}

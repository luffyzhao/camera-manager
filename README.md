# camera-manager

跨平台桌面摄像头管理 Rust crate，提供基于 Tokio 的异步 API，支持设备枚举、摄像头会话、多订阅者帧流和软件像素格式转换。

当前版本为 `0.1.0`，公共 API 仍可能调整。

## 特性

- 异步设备枚举与帧接收。
- Windows Media Foundation 和 Linux V4L2 原生后端。
- 基于 `tokio::sync::broadcast` 的多订阅者帧流。
- 明确的背压策略：慢订阅者丢旧帧、保留最新画面。
- 会话和订阅者全部释放后停止采集并关闭设备。
- 平台无关的 `Frame`、`PixelFormat`、`Resolution` 和统一错误类型。
- 纯 Rust 像素格式转换，无额外转换依赖。

## 平台支持

| 平台 | 后端 | 当前能力 |
| --- | --- | --- |
| Windows | Media Foundation | 设备枚举、异步采集、NV12/YUY2/I420/MJPEG |
| Linux | V4L2 单平面 MMAP | 设备枚举、采集、YUYV/NV12/YU12/GREY/RGB3/BGR3/MJPG/JPEG |
| macOS | 尚未实现 | 可通过 `CameraSession::open_with` 接入自定义后端 |

Linux 当前不支持 multi-planar、read/write 采集路径，也不启用 libv4lconvert。

## 环境要求

- Rust 1.85 或更高版本，Edition 2021。
- Windows：MSVC 工具链和 Windows SDK。
- Linux：内核头文件与 libclang。Ubuntu/Debian 可安装：

  ```bash
  sudo apt install libclang-dev linux-libc-dev
  ```

  Linux 构建不需要安装或链接 libv4l。

## 引入依赖

当前可按本地路径引入：

```toml
[dependencies]
camera-manager = { path = "../camera-manager" }
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

## 快速开始

枚举摄像头，打开第一台设备并接收一帧：

```rust
use camera_manager::{CameraSession, Error, Result};

#[tokio::main]
async fn main() -> Result<()> {
    let devices = camera_manager::enumerate_devices().await?;

    for device in &devices {
        println!(
            "{}: {} ({:?})",
            device.id(),
            device.name(),
            device.kind()
        );
    }

    let device = devices.first().ok_or(Error::NoDevice)?;
    let mut camera = CameraSession::open(device.id()).await?;

    let frame = camera.next_frame().await?;
    println!(
        "frame: {} {:?}, {} bytes, timestamp {:?}",
        frame.resolution(),
        frame.format(),
        frame.data().len(),
        frame.timestamp()
    );

    Ok(())
}
```

完整的多订阅者与帧率统计示例见 [examples/capture.rs](examples/capture.rs)，运行方式：

```bash
cargo run --example capture
```

## 像素格式转换

`Frame::convert_to` 支持以下未压缩格式之间的转换：

- `Rgb24`、`Bgr24`、`Rgba`、`Bgra`
- `Gray8`
- `Yuyv`
- `Nv12`
- `I420`

```rust
use camera_manager::{PixelFormat, Result};

fn to_rgba(frame: camera_manager::Frame) -> Result<camera_manager::Frame> {
    frame.convert_to(PixelFormat::Rgba)
}
```

转换会保留分辨率和采集时间戳，原帧保持不变。目标格式与当前格式相同时直接克隆。

颜色约定：

- YUV 与 RGB 之间使用 BT.601 limited range。
- `Gray8` 使用 full-range luma。
- RGB/Gray8 转 YUV 时对色度采样块求平均。
- 输出 RGBA/BGRA 的 Alpha 固定为 255。
- NV12/I420 支持奇数尺寸；YUYV 要求偶数宽度。

MJPEG 帧可以原样采集，但目前不支持 MJPEG 编码或解码；涉及 MJPEG 的转换会返回 `Error::UnsupportedConversion`。

`convert_to` 是同步 CPU 计算。在异步任务中转换高分辨率帧时，应使用 `tokio::task::spawn_blocking` 或专用线程，避免阻塞异步运行时。

## 帧流与生命周期

### 多订阅者

`CameraSession::subscribe` 可以派生独立订阅者。每个订阅者从调用时刻之后的新帧开始接收。

`CameraSession::next_frame` 会在慢消费导致缓冲区溢出时自动跳过旧帧。如果直接使用 `subscribe` 返回的 `broadcast::Receiver`，需要自行处理 `RecvError::Lagged`。

### 背压

每个订阅者的广播缓冲区容量为 8 帧。缓冲区满时丢弃最旧帧，捕获线程不会阻塞等待慢订阅者。

当前 `Frame` 使用 `Vec<u8>` 持有数据，多订阅者接收帧时会发生深拷贝；高分辨率、多订阅者场景需要留意内存带宽。

### 释放

会话句柄与全部订阅者释放后，后端停止采集并关闭设备。帧时间戳来自单调时钟，只应用于比较帧顺序和计算间隔，不应当作墙钟时间。

## 构建与测试

```bash
cargo fmt
cargo clippy --all-targets -- -D warnings
cargo test
```

Linux 交叉编译检查：

```bash
cargo check --target x86_64-unknown-linux-gnu
```

硬件相关测试默认忽略。有真实摄像头时可分别运行：

```bash
# Windows / Media Foundation
cargo test -- --ignored mf_hardware_smoke

# Linux / V4L2
cargo test -- --ignored v4l_hardware_smoke
```

## 当前限制

- macOS 原生后端尚未实现。
- Linux 仅支持单平面 V4L2 MMAP 设备。
- 不支持 MJPEG 编码或解码。
- 帧数据尚未实现跨订阅者零拷贝共享。
- Linux 后端仍需要真实设备验证具体驱动的格式协商、热拔插和设备重开行为。

## 许可证

根据 `Cargo.toml` 中的许可证声明，本项目使用 `MIT OR Apache-2.0`。

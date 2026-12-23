//! Linux 后端：V4L2 单平面 MMAP 视频采集。
//!
//! - **枚举**：扫描 `/dev/video*`，仅保留支持单平面捕获与 streaming I/O 的设备；
//!   打开和 ioctl 均在 `spawn_blocking` 中执行。
//! - **会话**：每次打开创建一个专用捕获线程，使用四个 MMAP 缓冲和 50ms poll
//!   超时收帧；所有订阅者释放后停止流并关闭设备。
//! - **背压**：帧交付到 [`FRAME_CHANNEL_CAPACITY`] 容量的 `broadcast` channel，
//!   慢订阅者丢旧帧，捕获线程不等待订阅者。
//! - **格式**：只映射文档明确的 FourCC，不启用 libv4lconvert，不静默换格式；
//!   原始像素按驱动行距重排为 [`PixelFormat`] 约定的紧密布局。
//!
//! `v4l 0.14` 的 MMAP stream 在 Drop 中可能因驱动关闭错误而 panic，因此捕获
//! 线程边界使用 `catch_unwind` 兜底，避免 unwind 逃出工作线程。正常关闭仍由
//! stream / device 的 RAII 完成。

#![forbid(unsafe_code)]

use std::fs;
use std::io;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::mpsc as std_mpsc;
use std::time::{Duration, Instant};

use tokio::sync::broadcast;
use v4l::buffer::{Flags as BufferFlags, Metadata, Type as BufferType};
use v4l::capability::{Capabilities, Flags as CapabilityFlags};
use v4l::format::{Format as V4lFormat, FourCC};
use v4l::framesize::FrameSizeEnum;
use v4l::io::mmap::Stream as MmapStream;
use v4l::io::traits::CaptureStream;
use v4l::video::Capture;
use v4l::{Device, Timestamp};

use crate::backend::{Backend, BackendSession, BoxFuture, FRAME_CHANNEL_CAPACITY};
use crate::device::{DeviceId, DeviceInfo, DeviceKind};
use crate::error::{Error, Result};
use crate::frame::{Frame, PixelFormat, Resolution};

const MMAP_BUFFER_COUNT: u32 = 4;
const CAPTURE_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Linux V4L2 后端。
///
/// 当前支持单平面 `VIDEO_CAPTURE + STREAMING` 设备和 MMAP I/O；不支持
/// multi-planar、read/write 或 libv4lconvert 转换路径。
pub struct V4lBackend;

impl Backend for V4lBackend {
    fn enumerate(&self) -> BoxFuture<'_, Result<Vec<DeviceInfo>>> {
        Box::pin(async {
            tokio::task::spawn_blocking(enumerate_devices_blocking)
                .await
                .map_err(join_error)?
        })
    }

    fn open<'a>(&'a self, id: &'a DeviceId) -> BoxFuture<'a, Result<BackendSession>> {
        Box::pin(open_session(id))
    }
}

fn backend_err(message: String) -> Error {
    Error::Backend(message.into())
}

fn join_error(error: tokio::task::JoinError) -> Error {
    backend_err(format!("V4L2 worker task join failed: {error}"))
}

// ---------------------------------------------------------------------------
// 设备枚举与描述
// ---------------------------------------------------------------------------

fn video_node_index(path: &Path) -> Option<u32> {
    let name = path.file_name()?.to_str()?;
    let suffix = name.strip_prefix("video")?;
    if suffix.is_empty() || !suffix.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    suffix.parse().ok()
}

fn classify_device(capabilities: &Capabilities) -> DeviceKind {
    let driver = capabilities.driver.to_ascii_lowercase();
    let card = capabilities.card.to_ascii_lowercase();
    let bus = capabilities.bus.to_ascii_lowercase();
    if ["virtual", "loopback", "dummy"]
        .iter()
        .any(|keyword| driver.contains(keyword) || card.contains(keyword) || bus.contains(keyword))
    {
        DeviceKind::Virtual
    } else if bus.contains("usb") {
        DeviceKind::Usb
    } else {
        DeviceKind::Builtin
    }
}

fn device_info(path: &Path, capabilities: &Capabilities) -> DeviceInfo {
    let id = path.to_string_lossy().into_owned();
    let name = if capabilities.card.trim().is_empty() {
        id.clone()
    } else {
        capabilities.card.trim().to_owned()
    };
    DeviceInfo::new(DeviceId::new(id), name, classify_device(capabilities))
}

fn has_required_capabilities(capabilities: &Capabilities) -> bool {
    capabilities
        .capabilities
        .contains(CapabilityFlags::VIDEO_CAPTURE | CapabilityFlags::STREAMING)
}

fn probe_device(path: &Path) -> Result<Option<DeviceInfo>> {
    let device = Device::with_path(path)
        .map_err(|error| backend_err(format!("failed to open {}: {error}", path.display())))?;
    let capabilities = device.query_caps().map_err(|error| {
        backend_err(format!(
            "VIDIOC_QUERYCAP failed for {}: {error}",
            path.display()
        ))
    })?;
    if !has_required_capabilities(&capabilities) {
        return Ok(None);
    }
    Ok(Some(device_info(path, &capabilities)))
}

fn enumerate_devices_blocking() -> Result<Vec<DeviceInfo>> {
    let entries = match fs::read_dir("/dev") {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(backend_err(format!("failed to read /dev: {error}"))),
    };

    let mut paths: Vec<(u32, PathBuf)> = Vec::new();
    for entry in entries {
        match entry {
            Ok(entry) => {
                let path = entry.path();
                if let Some(index) = video_node_index(&path) {
                    paths.push((index, path));
                }
            }
            Err(error) => tracing::warn!(%error, "skipping unreadable /dev entry"),
        }
    }
    paths.sort_by_key(|(index, _)| *index);

    let mut devices = Vec::new();
    for (_, path) in paths {
        // v4l 0.14 对驱动返回的非 UTF-8 capability 字符串会 unwrap；单个异常
        // 设备不能拖垮整个枚举，也不能让 panic 逃出阻塞工作线程。
        match catch_unwind(AssertUnwindSafe(|| probe_device(&path))) {
            Ok(Ok(Some(device))) => devices.push(device),
            Ok(Ok(None)) => {}
            Ok(Err(error)) => {
                tracing::warn!(%error, path = %path.display(), "skipping unreadable V4L2 device")
            }
            Err(_) => {
                tracing::warn!(path = %path.display(), "skipping V4L2 device after panic in v4l")
            }
        }
    }
    Ok(devices)
}

// ---------------------------------------------------------------------------
// FourCC 与帧布局
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct StreamFormat {
    format: PixelFormat,
    resolution: Resolution,
    stride: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Plane {
    rows: usize,
    row_bytes: usize,
    stride: usize,
}

fn map_fourcc(fourcc: &FourCC) -> Option<PixelFormat> {
    let format = if fourcc.repr == *b"YUYV" {
        PixelFormat::Yuyv
    } else if fourcc.repr == *b"NV12" {
        PixelFormat::Nv12
    } else if fourcc.repr == *b"YU12" {
        PixelFormat::I420
    } else if fourcc.repr == *b"GREY" {
        PixelFormat::Gray8
    } else if fourcc.repr == *b"RGB3" {
        PixelFormat::Rgb24
    } else if fourcc.repr == *b"BGR3" {
        PixelFormat::Bgr24
    } else if fourcc.repr == *b"MJPG" || fourcc.repr == *b"JPEG" {
        PixelFormat::Mjpeg
    } else {
        return None;
    };
    Some(format)
}

fn stream_format(format: &V4lFormat) -> Result<StreamFormat> {
    let pixel_format = map_fourcc(&format.fourcc).ok_or_else(|| {
        backend_err(format!(
            "unsupported V4L2 FourCC {:?}; not converting",
            format.fourcc.repr
        ))
    })?;
    if format.width == 0 || format.height == 0 {
        return Err(backend_err("V4L2 returned a zero-sized frame".into()));
    }
    let stream = StreamFormat {
        format: pixel_format,
        resolution: Resolution::new(format.width, format.height),
        stride: format.stride as usize,
    };
    // 在启动流之前拒绝不完整或无法表示的布局，避免开流后每帧都失败。
    let _ = plane_layout(&stream)?;
    Ok(stream)
}

fn dimensions(resolution: Resolution) -> Result<(usize, usize)> {
    let width = usize::try_from(resolution.width())
        .map_err(|_| backend_err(format!("frame width is too large: {resolution}")))?;
    let height = usize::try_from(resolution.height())
        .map_err(|_| backend_err(format!("frame height is too large: {resolution}")))?;
    Ok((width, height))
}

fn checked_size(size: Option<usize>, description: &str) -> Result<usize> {
    size.ok_or_else(|| backend_err(format!("frame layout overflow: {description}")))
}

fn normalized_stride(stride: usize, row_bytes: usize) -> Result<usize> {
    let stride = if stride == 0 { row_bytes } else { stride };
    if stride < row_bytes {
        return Err(backend_err(format!(
            "V4L2 row stride {stride} is smaller than row size {row_bytes}"
        )));
    }
    Ok(stride)
}

/// 单平面 V4L2 缓冲内各逻辑平面的布局。
///
/// 内核文档规定：NV12 的 UV 行距与 Y 相同；YU12 的两条色度行（含 padding）
/// 与一条 Y 行等长，因此 U/V 行距各为 Y 行距的一半。MJPEG 没有平面语义。
fn plane_layout(format: &StreamFormat) -> Result<Option<Vec<Plane>>> {
    if format.format == PixelFormat::Mjpeg {
        return Ok(None);
    }
    let (width, height) = dimensions(format.resolution)?;
    let half_width = width.div_ceil(2);
    let half_height = height.div_ceil(2);
    let packed = |bytes_per_pixel| -> Result<Vec<Plane>> {
        let row_bytes = checked_size(width.checked_mul(bytes_per_pixel), "packed row byte count")?;
        Ok(vec![Plane {
            rows: height,
            row_bytes,
            stride: normalized_stride(format.stride, row_bytes)?,
        }])
    };

    let planes = match format.format {
        PixelFormat::Rgb24 | PixelFormat::Bgr24 => packed(3)?,
        PixelFormat::Gray8 => packed(1)?,
        PixelFormat::Yuyv => {
            if width % 2 != 0 {
                return Err(backend_err(format!(
                    "YUYV requires an even width, got {}",
                    format.resolution
                )));
            }
            packed(2)?
        }
        PixelFormat::Nv12 => {
            let stride = normalized_stride(format.stride, width)?;
            let uv_row_bytes = checked_size(half_width.checked_mul(2), "NV12 UV row size")?;
            if stride < uv_row_bytes {
                return Err(backend_err(format!(
                    "NV12 stride {stride} is smaller than UV row size {uv_row_bytes}"
                )));
            }
            vec![
                Plane {
                    rows: height,
                    row_bytes: width,
                    stride,
                },
                Plane {
                    rows: half_height,
                    row_bytes: uv_row_bytes,
                    stride,
                },
            ]
        }
        PixelFormat::I420 => {
            let y_stride = normalized_stride(format.stride, width)?;
            if y_stride % 2 != 0 {
                return Err(backend_err(format!(
                    "YU12 Y stride must be even to derive chroma stride, got {y_stride}"
                )));
            }
            let chroma_stride = y_stride / 2;
            if chroma_stride < half_width {
                return Err(backend_err(format!(
                    "YU12 chroma stride {chroma_stride} is smaller than row size {half_width}"
                )));
            }
            vec![
                Plane {
                    rows: height,
                    row_bytes: width,
                    stride: y_stride,
                },
                Plane {
                    rows: half_height,
                    row_bytes: half_width,
                    stride: chroma_stride,
                },
                Plane {
                    rows: half_height,
                    row_bytes: half_width,
                    stride: chroma_stride,
                },
            ]
        }
        PixelFormat::Rgba | PixelFormat::Bgra => {
            return Err(backend_err(format!(
                "no V4L2 FourCC mapping for {:?}",
                format.format
            )));
        }
        PixelFormat::Mjpeg => return Ok(None),
    };
    Ok(Some(planes))
}

fn copy_frame_data(data: &[u8], format: &StreamFormat) -> Result<Vec<u8>> {
    let Some(planes) = plane_layout(format)? else {
        return Ok(data.to_vec());
    };
    let output_len = planes.iter().try_fold(0usize, |total, plane| {
        checked_size(
            plane
                .rows
                .checked_mul(plane.row_bytes)
                .and_then(|size| total.checked_add(size)),
            "tight frame size",
        )
    })?;
    let mut output = Vec::with_capacity(output_len);
    let mut plane_base = 0usize;
    for plane in planes {
        let plane_size = checked_size(plane.rows.checked_mul(plane.stride), "strided plane size")?;
        let plane_end = checked_size(plane_base.checked_add(plane_size), "plane end")?;
        if plane_end > data.len() {
            return Err(backend_err(format!(
                "short V4L2 frame: need at least {plane_end} bytes, got {}",
                data.len()
            )));
        }
        for row in 0..plane.rows {
            let start = plane_base + row * plane.stride;
            output.extend_from_slice(&data[start..start + plane.row_bytes]);
        }
        plane_base = plane_end;
    }
    Ok(output)
}

// ---------------------------------------------------------------------------
// 格式协商
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct FormatCandidate {
    fourcc: FourCC,
    width: u32,
    height: u32,
    pixels: u64,
}

impl FormatCandidate {
    fn new(fourcc: FourCC, width: u32, height: u32) -> Self {
        Self {
            fourcc,
            width,
            height,
            pixels: u64::from(width) * u64::from(height),
        }
    }
}

fn negotiate_format(device: &Device) -> Result<StreamFormat> {
    let current = match device.format() {
        Ok(current) => {
            if let Ok(format) = stream_format(&current) {
                return Ok(format);
            }
            Some(current)
        }
        Err(error) => {
            tracing::debug!(%error, "VIDIOC_G_FMT failed; enumerating native formats");
            None
        }
    };

    let descriptions = device
        .enum_formats()
        .map_err(|error| backend_err(format!("VIDIOC_ENUM_FMT failed: {error}")))?;
    let mut supported_fourccs = Vec::new();
    let mut candidates = Vec::new();
    for description in descriptions {
        if map_fourcc(&description.fourcc).is_none() {
            continue;
        }
        supported_fourccs.push(description.fourcc);
        match device.enum_framesizes(description.fourcc) {
            Ok(sizes) => {
                for size in sizes {
                    match size.size {
                        FrameSizeEnum::Discrete(size) => candidates.push(FormatCandidate::new(
                            description.fourcc,
                            size.width,
                            size.height,
                        )),
                        FrameSizeEnum::Stepwise(size) => candidates.push(FormatCandidate::new(
                            description.fourcc,
                            size.max_width,
                            size.max_height,
                        )),
                    }
                }
            }
            Err(error) => tracing::debug!(
                %error,
                fourcc = %description.fourcc,
                "VIDIOC_ENUM_FRAMESIZES failed"
            ),
        }
    }

    // 某些驱动不支持帧尺寸枚举；此时只在当前分辨率下尝试支持的 FourCC。
    if candidates.is_empty() {
        if let Some(current) = current {
            if current.width > 0 && current.height > 0 {
                candidates.extend(
                    supported_fourccs
                        .into_iter()
                        .map(|fourcc| FormatCandidate::new(fourcc, current.width, current.height)),
                );
            }
        }
    }
    candidates.sort_by_key(|candidate| std::cmp::Reverse(candidate.pixels));

    for candidate in candidates {
        let requested = V4lFormat::new(candidate.width, candidate.height, candidate.fourcc);
        match device.set_format(&requested) {
            Ok(actual) => match stream_format(&actual) {
                Ok(format) => return Ok(format),
                Err(error) => tracing::warn!(
                    %error,
                    fourcc = %candidate.fourcc,
                    "driver returned an unusable negotiated format"
                ),
            },
            Err(error) => tracing::warn!(
                %error,
                fourcc = %candidate.fourcc,
                width = candidate.width,
                height = candidate.height,
                "VIDIOC_S_FMT failed"
            ),
        }
    }

    Err(backend_err(
        "camera exposes no usable YUYV/NV12/YU12/GREY/RGB3/BGR3/MJPG/JPEG format".into(),
    ))
}

// ---------------------------------------------------------------------------
// 捕获线程与帧提取
// ---------------------------------------------------------------------------

fn open_device(id: &DeviceId) -> Result<(Device, DeviceInfo)> {
    let path = Path::new(id.as_str());
    let device = Device::with_path(path).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            Error::DeviceNotFound(id.clone())
        } else {
            Error::DeviceUnavailable(format!("{}: {error}", id))
        }
    })?;
    let capabilities = device
        .query_caps()
        .map_err(|error| Error::DeviceUnavailable(format!("{}: {error}", id)))?;
    if !has_required_capabilities(&capabilities) {
        return Err(Error::DeviceUnavailable(format!(
            "{id}: device lacks single-planar VIDEO_CAPTURE and STREAMING capabilities"
        )));
    }
    let info = device_info(path, &capabilities);
    Ok((device, info))
}

async fn open_session(id: &DeviceId) -> Result<BackendSession> {
    let id = id.clone();
    let (frames_tx, frames_rx) = broadcast::channel(FRAME_CHANNEL_CAPACITY);
    let (ready_tx, ready_rx) = std_mpsc::channel();
    std::thread::Builder::new()
        .name("camera-v4l2-capture".into())
        .spawn(move || capture_thread_main(id, frames_tx, ready_tx))
        .map_err(|error| backend_err(format!("failed to spawn V4L2 capture thread: {error}")))?;

    // open future 被取消时，frames_rx / ready_rx 都会释放；捕获线程通过
    // receiver_count == 0 退出并清理 MMAP 流与文件描述符。
    let device = tokio::task::spawn_blocking(move || ready_rx.recv())
        .await
        .map_err(join_error)?
        .map_err(|_| backend_err("V4L2 capture thread exited before open completed".into()))??;
    Ok(BackendSession {
        device,
        frames: frames_rx,
    })
}

fn capture_thread_main(
    id: DeviceId,
    frames: broadcast::Sender<Frame>,
    ready: std_mpsc::Sender<Result<DeviceInfo>>,
) {
    let outcome = catch_unwind(AssertUnwindSafe(|| capture_thread(&id, &frames, &ready)));
    match outcome {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            let _ = ready.send(Err(error));
        }
        Err(_) => {
            tracing::error!(device = %id, "panic caught at V4L2 capture thread boundary");
            let _ = ready.send(Err(backend_err(
                "V4L2 capture thread panicked inside platform dependency".into(),
            )));
        }
    }
}

fn capture_thread(
    id: &DeviceId,
    frames: &broadcast::Sender<Frame>,
    ready: &std_mpsc::Sender<Result<DeviceInfo>>,
) -> Result<()> {
    let (device, info) = open_device(id)?;
    let format = negotiate_format(&device)?;
    let mut stream = MmapStream::with_buffers(&device, BufferType::VideoCapture, MMAP_BUFFER_COUNT)
        .map_err(|error| {
            Error::DeviceUnavailable(format!("{}: MMAP initialization failed: {error}", id))
        })?;
    stream.set_timeout(CAPTURE_POLL_INTERVAL);
    let epoch = Instant::now();
    tracing::debug!(device = %info.name(), ?format, "V4L2 stream format selected");

    // 与 Windows 后端一致：资源和格式协商成功后即完成 open，首帧错误通过
    // 关闭帧流报告。若 open 已取消，下面的接收者计数检查会立即退出。
    let _ = ready.send(Ok(info.clone()));

    while frames.receiver_count() > 0 {
        match stream.next() {
            Ok((buffer, metadata)) => {
                if metadata.flags.contains(BufferFlags::ERROR) {
                    tracing::debug!(sequence = metadata.sequence, "V4L2 error frame dropped");
                    continue;
                }
                match extract_frame(buffer, metadata, &format, epoch) {
                    Ok(frame) => {
                        if frames.send(frame).is_err() {
                            break;
                        }
                    }
                    Err(error) => {
                        tracing::warn!(%error, "V4L2 frame extraction failed; frame dropped")
                    }
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::TimedOut
                        | io::ErrorKind::WouldBlock
                        | io::ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(error) => {
                tracing::warn!(device = %id, %error, "V4L2 capture stopped");
                break;
            }
        }
    }

    tracing::debug!(device = %info.name(), "V4L2 camera session closed");
    Ok(())
}

fn extract_frame(
    buffer: &[u8],
    metadata: &Metadata,
    format: &StreamFormat,
    epoch: Instant,
) -> Result<Frame> {
    let bytes_used = metadata.bytesused as usize;
    if bytes_used == 0 || bytes_used > buffer.len() {
        return Err(backend_err(format!(
            "invalid V4L2 bytesused {bytes_used}; mapped buffer is {} bytes",
            buffer.len()
        )));
    }
    let data = copy_frame_data(&buffer[..bytes_used], format)?;
    Ok(Frame::new(
        data,
        format.format,
        format.resolution,
        frame_timestamp(metadata, epoch),
    ))
}

fn monotonic_duration(timestamp: Timestamp) -> Option<Duration> {
    let seconds = u64::try_from(timestamp.sec).ok()?;
    let micros = u64::try_from(timestamp.usec).ok()?;
    if micros >= 1_000_000 {
        return None;
    }
    Duration::from_secs(seconds).checked_add(Duration::from_micros(micros))
}

fn frame_timestamp(metadata: &Metadata, epoch: Instant) -> Duration {
    if metadata.flags.contains(BufferFlags::TIMESTAMP_MONOTONIC) {
        if let Some(timestamp) = monotonic_duration(metadata.timestamp) {
            return timestamp;
        }
    }
    epoch.elapsed()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_format(
        pixel_format: PixelFormat,
        width: u32,
        height: u32,
        stride: usize,
    ) -> StreamFormat {
        StreamFormat {
            format: pixel_format,
            resolution: Resolution::new(width, height),
            stride,
        }
    }

    #[test]
    fn fourcc_mapping_is_explicit() {
        for (fourcc, expected) in [
            (b"YUYV", PixelFormat::Yuyv),
            (b"NV12", PixelFormat::Nv12),
            (b"YU12", PixelFormat::I420),
            (b"GREY", PixelFormat::Gray8),
            (b"RGB3", PixelFormat::Rgb24),
            (b"BGR3", PixelFormat::Bgr24),
            (b"MJPG", PixelFormat::Mjpeg),
            (b"JPEG", PixelFormat::Mjpeg),
        ] {
            assert_eq!(map_fourcc(&FourCC::new(fourcc)), Some(expected));
        }
        assert_eq!(map_fourcc(&FourCC::new(b"YV12")), None);
        assert_eq!(map_fourcc(&FourCC::new(b"H264")), None);
    }

    #[test]
    fn device_node_names_are_validated() {
        assert_eq!(video_node_index(Path::new("/dev/video0")), Some(0));
        assert_eq!(video_node_index(Path::new("/dev/video42")), Some(42));
        assert_eq!(video_node_index(Path::new("/dev/video")), None);
        assert_eq!(video_node_index(Path::new("/dev/video0-extra")), None);
        assert_eq!(video_node_index(Path::new("/dev/media0")), None);
    }

    #[test]
    fn nv12_padding_is_removed_from_both_planes() {
        let format = test_format(PixelFormat::Nv12, 4, 2, 6);
        let data = [
            1, 2, 3, 4, 0xee, 0xee, // Y row 0
            5, 6, 7, 8, 0xee, 0xee, // Y row 1
            9, 10, 11, 12, 0xee, 0xee, // UV row
        ];
        let copied = copy_frame_data(&data, &format).expect("NV12 copy");
        assert_eq!(copied, [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);
    }

    #[test]
    fn yu12_padding_uses_half_chroma_stride() {
        let format = test_format(PixelFormat::I420, 4, 2, 8);
        let data = [
            1, 2, 3, 4, 0xee, 0xee, 0xee, 0xee, // Y row 0
            5, 6, 7, 8, 0xee, 0xee, 0xee, 0xee, // Y row 1
            9, 10, 0xee, 0xee, // U row
            11, 12, 0xee, 0xee, // V row
        ];
        let copied = copy_frame_data(&data, &format).expect("YU12 copy");
        assert_eq!(copied, [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);
    }

    #[test]
    fn packed_zero_stride_means_tight_layout() {
        let format = test_format(PixelFormat::Yuyv, 2, 2, 0);
        let data = [1, 2, 3, 4, 5, 6, 7, 8];
        assert_eq!(copy_frame_data(&data, &format).expect("YUYV"), data);
    }

    #[test]
    fn compressed_data_is_copied_verbatim() {
        let format = test_format(PixelFormat::Mjpeg, 640, 480, 0);
        let data = [0xff, 0xd8, 1, 2, 3, 0xff, 0xd9];
        assert_eq!(copy_frame_data(&data, &format).expect("MJPEG"), data);
    }

    #[test]
    fn short_or_inconsistent_buffers_are_rejected() {
        let format = test_format(PixelFormat::Nv12, 4, 2, 6);
        assert!(copy_frame_data(&[0; 17], &format).is_err());
        let invalid = test_format(PixelFormat::I420, 4, 2, 7);
        assert!(plane_layout(&invalid).is_err());
        let odd_yuyv = test_format(PixelFormat::Yuyv, 3, 2, 6);
        assert!(plane_layout(&odd_yuyv).is_err());
    }

    #[test]
    fn monotonic_timestamp_is_validated() {
        assert_eq!(
            monotonic_duration(Timestamp::new(5, 6)),
            Some(Duration::new(5, 6_000))
        );
        assert_eq!(monotonic_duration(Timestamp::new(-1, 0)), None);
        assert_eq!(monotonic_duration(Timestamp::new(0, 1_000_000)), None);
    }

    /// 真机冒烟测试：枚举 + 打开首台设备收一帧。默认忽略，按需
    /// `cargo test -- --ignored v4l_hardware_smoke` 运行。
    #[tokio::test]
    #[ignore = "requires a physical camera"]
    async fn v4l_hardware_smoke() {
        let backend = V4lBackend;
        let devices = backend.enumerate().await.unwrap();
        assert!(!devices.is_empty(), "no camera found on this machine");
        let mut session = backend.open(devices[0].id()).await.unwrap();
        let frame = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match session.frames.recv().await {
                    Ok(frame) => break frame,
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(error) => panic!("frame stream closed: {error}"),
                }
            }
        })
        .await
        .expect("no frame within 5s");
        assert!(!frame.data().is_empty());
    }
}

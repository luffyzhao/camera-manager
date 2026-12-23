//! Windows 后端：MediaFoundation（`IMFSourceReader` 异步回调模式）。
//!
//! 技术选型定稿见 `.ai/rules/backend-windows-tech-selection.md`。架构：
//!
//! - **枚举**：`spawn_blocking` 内完成 COM/MF 初始化与设备枚举，不阻塞 async 上下文。
//! - **会话**：每次 `open` 起一个专用捕获线程（COM MTA + `MFStartup` 配对管理），
//!   线程内创建 `IMFSourceReader`（异步模式 + 禁用转换器），由 MF 工作线程回调
//!   [`FrameCallback`] 交付帧到 `broadcast` channel。
//! - **背压**：`broadcast` 容量 [`FRAME_CHANNEL_CAPACITY`]，缓冲满时**丢最旧帧**，
//!   慢订阅者收 `Lagged` 后从最新帧继续；回调线程绝不阻塞等订阅者。
//! - **取消/释放**：所有订阅者 drop 后捕获线程停止续读、`Flush` 在途回调、
//!   `Shutdown` 媒体源，随后逆序 `MFShutdown` / `CoUninitialize`，设备可立刻被
//!   其他进程重新打开。`open` future 被取消时同样走完整清理路径。
//!
//! 像素格式只映射平台无关的 [`PixelFormat`]（NV12 / YUY2 / I420 / MJPEG），
//! 未知子类型报错而非静默转换；行距（含负 pitch 的自底向上帧）在回调内重排为
//! `PixelFormat` 文档约定的紧密布局。

// 本模块是 crate 内唯一的 unsafe 豁免点（AGENTS.md：unsafe 只允许出现在
// src/backend/**，每处带 SAFETY 注释）；crate 根为 #![deny(unsafe_code)]。
#![allow(unsafe_code)]

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc as std_mpsc;
use std::sync::{mpsc::SyncSender, Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use tokio::sync::broadcast;
use windows::core::{implement, Interface, Ref, GUID, HRESULT, PWSTR};
use windows::Win32::Media::MediaFoundation::{
    IMF2DBuffer, IMFActivate, IMFAttributes, IMFMediaBuffer, IMFMediaEvent, IMFMediaSource,
    IMFMediaType, IMFSample, IMFSourceReader, IMFSourceReaderCallback,
    IMFSourceReaderCallback_Impl, MFCreateAttributes, MFCreateSourceReaderFromMediaSource,
    MFEnumDeviceSources, MFMediaType_Video, MFShutdown, MFStartup, MFVideoFormat_I420,
    MFVideoFormat_IYUV, MFVideoFormat_MJPG, MFVideoFormat_NV12, MFVideoFormat_YUY2,
    MFSTARTUP_NOSOCKET, MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME, MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK, MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE,
    MF_MT_SUBTYPE, MF_READWRITE_DISABLE_CONVERTERS, MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED,
    MF_SOURCE_READERF_ENDOFSTREAM, MF_SOURCE_READERF_ERROR, MF_SOURCE_READER_ASYNC_CALLBACK,
    MF_SOURCE_READER_FIRST_VIDEO_STREAM, MF_VERSION,
};
use windows::Win32::System::Com::{
    CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_DISABLE_OLE1DDE, COINIT_MULTITHREADED,
};

use crate::backend::{Backend, BackendSession, BoxFuture, FRAME_CHANNEL_CAPACITY};
use crate::device::{DeviceId, DeviceInfo, DeviceKind};
use crate::error::{Error, Result};
use crate::frame::{Frame, PixelFormat, Resolution};

/// `MF_SOURCE_READER_FIRST_VIDEO_STREAM`（`0xFFFFFFFC` 的 u32 视图）。
const VIDEO_STREAM: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;

/// Windows MediaFoundation 后端（技术选型：自研 windows-rs + MF，见模块文档）。
///
/// 无状态：每次调用独立完成 COM/MF 初始化；会话资源由各自的捕获线程持有。
pub struct MfBackend;

impl Backend for MfBackend {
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

// ---------------------------------------------------------------------------
// 错误辅助
// ---------------------------------------------------------------------------

fn backend_err(msg: String) -> Error {
    Error::Backend(msg.into())
}

fn win_err(op: &str) -> impl FnOnce(windows::core::Error) -> Error + '_ {
    move |e| backend_err(format!("{op} failed: {e}"))
}

fn join_error(e: tokio::task::JoinError) -> Error {
    backend_err(format!("MF worker task join failed: {e}"))
}

// ---------------------------------------------------------------------------
// COM / MF 生命周期（RAII，配对初始化与释放）
// ---------------------------------------------------------------------------

struct ComGuard;

impl Drop for ComGuard {
    fn drop(&mut self) {
        // SAFETY: 与 guard 创建处成功的 CoInitializeEx 配对，同线程调用。
        unsafe { CoUninitialize() };
    }
}

struct MfGuard;

impl Drop for MfGuard {
    fn drop(&mut self) {
        // SAFETY: 与 guard 创建处成功的 MFStartup 配对。
        if let Err(e) = unsafe { MFShutdown() } {
            tracing::warn!(error = %e, "MFShutdown failed");
        }
    }
}

/// 在当前（阻塞）线程上配对初始化 COM(MTA) + MF，执行 `f` 后逆序释放。
///
/// `f` 返回后其局部 COM 对象先 drop，再 `MFShutdown`，最后 `CoUninitialize`。
fn with_mf<T>(f: impl FnOnce() -> Result<T>) -> Result<T> {
    // SAFETY: 参数为固定的合法组合；返回 S_FALSE（已初始化）同样需要配对
    // CoUninitialize，由 ComGuard 保证。RPC_E_CHANGED_MODE（线程已被初始化为
    // STA）落在 is_err 分支，直接报错而不是混用 apartment。
    let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED | COINIT_DISABLE_OLE1DDE) };
    if hr.is_err() {
        return Err(backend_err(format!("CoInitializeEx(MTA) failed: {hr:?}")));
    }
    let _com = ComGuard;
    // SAFETY: MFStartup 与 MfGuard 的 MFShutdown 配对；MFSTARTUP_NOSOCKET
    // 避免初始化本用不到的 sockets。
    unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) }.map_err(win_err("MFStartup"))?;
    let _mf = MfGuard;
    f()
}

// ---------------------------------------------------------------------------
// 设备枚举
// ---------------------------------------------------------------------------

fn create_attributes(initial_size: u32) -> Result<IMFAttributes> {
    let mut attrs = None;
    // SAFETY: out 参数有效；成功后 attrs 为 Some。
    unsafe { MFCreateAttributes(&mut attrs, initial_size) }
        .map_err(win_err("MFCreateAttributes"))?;
    attrs.ok_or_else(|| backend_err("MFCreateAttributes returned null attributes".into()))
}

/// 枚举视频捕获设备的 `IMFActivate` 数组（原样保留激活器，供 open 复用）。
fn enumerate_activates() -> Result<Vec<IMFActivate>> {
    let attrs = create_attributes(1)?;
    // SAFETY: 两个 GUID 均为 MF 定义的合法属性键/值。
    unsafe {
        attrs.SetGUID(
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
        )
    }
    .map_err(win_err("IMFAttributes::SetGUID(source type)"))?;

    let mut activates_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    // SAFETY: 两个 out 指针有效；成功后 activates_ptr 指向 CoTaskMem 分配的
    // count 元素数组。
    unsafe { MFEnumDeviceSources(&attrs, &mut activates_ptr, &mut count) }
        .map_err(win_err("MFEnumDeviceSources"))?;

    let activates = if activates_ptr.is_null() || count == 0 {
        Vec::new()
    } else {
        // SAFETY: 见上，数组含 count 个已初始化的 Option<IMFActivate>。
        unsafe { std::slice::from_raw_parts(activates_ptr, count as usize) }
            .iter()
            .flatten()
            .cloned()
            .collect()
    };
    if !activates_ptr.is_null() {
        // SAFETY: 释放 MFEnumDeviceSources 分配的数组本身（元素是 COM 智能指针，
        // 拷贝后由各自 Drop 管理，无需逐个释放）。
        unsafe { CoTaskMemFree(Some(activates_ptr.cast())) };
    }
    Ok(activates)
}

fn allocated_string(attrs: &IMFAttributes, key: &GUID) -> Result<String> {
    let mut value = PWSTR::null();
    let mut len = 0u32;
    // SAFETY: out 指针有效；成功后 value 指向 CoTaskMem 分配的 NUL 结尾 UTF-16 串。
    unsafe { attrs.GetAllocatedString(key, &mut value, &mut len) }
        .map_err(win_err("IMFAttributes::GetAllocatedString"))?;
    if value.is_null() {
        return Err(backend_err("device attribute string is null".into()));
    }
    // SAFETY: 见上；读取后随即释放该缓冲区。
    let text = unsafe { value.to_string() }
        .map_err(|e| backend_err(format!("device attribute is not valid UTF-16: {e}")))?;
    // SAFETY: 释放 GetAllocatedString 分配的字符串。
    unsafe { CoTaskMemFree(Some(value.as_ptr().cast())) };
    Ok(text)
}

fn activate_device_info(activate: &IMFActivate) -> Result<DeviceInfo> {
    let name = allocated_string(activate, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME)?;
    let symlink = allocated_string(
        activate,
        &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
    )?;
    let kind = classify_device(&symlink, &name);
    Ok(DeviceInfo::new(DeviceId::new(symlink), name, kind))
}

/// 设备类别启发式：MF 不提供权威的物理类别属性。符号链接含 `SWD`（软件设备）
/// 或名称含 "virtual" 判为虚拟摄像头；含 `USB` 判为 USB 摄像头；其余按内置处理。
fn classify_device(symlink: &str, name: &str) -> DeviceKind {
    let link = symlink.to_ascii_uppercase();
    if link.contains("SWD") || name.to_ascii_lowercase().contains("virtual") {
        DeviceKind::Virtual
    } else if link.contains("USB") {
        DeviceKind::Usb
    } else {
        DeviceKind::Builtin
    }
}

fn enumerate_devices_blocking() -> Result<Vec<DeviceInfo>> {
    with_mf(|| {
        let activates = enumerate_activates()?;
        let mut devices = Vec::new();
        for activate in &activates {
            match activate_device_info(activate) {
                Ok(info) => devices.push(info),
                // 单个设备属性不可读不拖垮整个枚举。
                Err(err) => tracing::warn!(error = %err, "skipping unreadable camera device"),
            }
        }
        Ok(devices)
    })
}

// ---------------------------------------------------------------------------
// 媒体类型 / 像素格式映射
// ---------------------------------------------------------------------------

/// 当前流的平台无关格式描述。
#[derive(Debug, Clone, Copy)]
struct StreamFormat {
    format: PixelFormat,
    resolution: Resolution,
}

/// MF 视频子类型 → 公共像素格式；未支持的子类型返回 `None`（不静默转换）。
// 用相等比较而非 match 常量模式：windows-rs 的 GUID 常量名触发
// non_upper_case_globals lint。
fn map_subtype(subtype: &GUID) -> Option<PixelFormat> {
    let format = if *subtype == MFVideoFormat_NV12 {
        PixelFormat::Nv12
    } else if *subtype == MFVideoFormat_YUY2 {
        PixelFormat::Yuyv
    } else if *subtype == MFVideoFormat_I420 || *subtype == MFVideoFormat_IYUV {
        PixelFormat::I420
    } else if *subtype == MFVideoFormat_MJPG {
        PixelFormat::Mjpeg
    } else {
        return None;
    };
    Some(format)
}

fn read_stream_format(media_type: &IMFMediaType) -> Result<StreamFormat> {
    // SAFETY: media_type 为有效 COM 对象，属性键为 MF 定义常量。
    let major = unsafe { media_type.GetGUID(&MF_MT_MAJOR_TYPE) }
        .map_err(win_err("IMFMediaType::GetGUID(major type)"))?;
    if major != MFMediaType_Video {
        return Err(backend_err("media type is not a video stream".into()));
    }
    // SAFETY: 同上。
    let subtype = unsafe { media_type.GetGUID(&MF_MT_SUBTYPE) }
        .map_err(win_err("IMFMediaType::GetGUID(subtype)"))?;
    let format = map_subtype(&subtype).ok_or_else(|| {
        backend_err(format!(
            "unsupported MF video subtype {subtype:?}; not converting"
        ))
    })?;
    // MF_MT_FRAME_SIZE: 高 32 位宽、低 32 位高。
    // SAFETY: 同上。
    let packed = unsafe { media_type.GetUINT64(&MF_MT_FRAME_SIZE) }
        .map_err(win_err("IMFMediaType::GetUINT64(frame size)"))?;
    let (width, height) = ((packed >> 32) as u32, packed as u32);
    if width == 0 || height == 0 {
        return Err(backend_err("media type has zero-sized frame".into()));
    }
    Ok(StreamFormat {
        format,
        resolution: Resolution::new(width, height),
    })
}

/// 在设备原生媒体类型里挑选支持的最高分辨率类型并设为当前类型。
fn negotiate_native_type(reader: &IMFSourceReader) -> Result<StreamFormat> {
    let mut best: Option<(u64, IMFMediaType, StreamFormat)> = None;
    for index in 0u32.. {
        // 索引越界时 MF 返回 MF_E_NO_MORE_TYPES，即枚举结束。
        let Ok(media_type) = (unsafe { reader.GetNativeMediaType(VIDEO_STREAM, index) }) else {
            break;
        };
        let Ok(format) = read_stream_format(&media_type) else {
            continue;
        };
        let pixels = format.resolution.pixel_count();
        if best
            .as_ref()
            .is_none_or(|(best_pixels, _, _)| pixels > *best_pixels)
        {
            best = Some((pixels, media_type, format));
        }
    }
    let Some((_, media_type, format)) = best else {
        return Err(backend_err(
            "camera exposes no supported video format (NV12/YUY2/I420/MJPEG)".into(),
        ));
    };
    // SAFETY: media_type 来自同一 reader 的原生类型枚举。
    unsafe { reader.SetCurrentMediaType(VIDEO_STREAM, None, &media_type) }
        .map_err(win_err("IMFSourceReader::SetCurrentMediaType"))?;
    Ok(format)
}

// ---------------------------------------------------------------------------
// 帧缓冲重排（带行距 → 紧密布局）
// ---------------------------------------------------------------------------

/// 各平面布局：`(行数, 每行紧密字节数)`；平面顺序与 [`PixelFormat`] 文档一致。
/// 返回 `None` 表示该格式无平面语义（压缩流，走 1D 原样拷贝）。
fn plane_layout(format: &StreamFormat) -> Option<Vec<(usize, usize)>> {
    let width = format.resolution.width() as usize;
    let height = format.resolution.height() as usize;
    let (half_w, half_h) = (width.div_ceil(2), height.div_ceil(2));
    match format.format {
        PixelFormat::Yuyv => Some(vec![(height, width * 2)]),
        PixelFormat::Gray8 => Some(vec![(height, width)]),
        PixelFormat::Nv12 => Some(vec![(height, width), (half_h, half_w * 2)]),
        PixelFormat::I420 => Some(vec![(height, width), (half_h, half_w), (half_h, half_w)]),
        _ => None,
    }
}

/// 把带行距的帧缓冲重排为紧密排列。`ptr` 始终指向**逻辑顶行**（MSDN
/// `IMF2DBuffer::Lock2D` 契约：「top row when the image is presented to the
/// viewer, and might not be the first row in memory」）；`pitch < 0` 表示
/// 自底向上帧，后续行在更低地址（`p + pitch` 为下一行）。
///
/// # Safety
///
/// 调用方必须保证 `(ptr, pitch)` 覆盖 `planes` 全部行、每行 `row_bytes` 字节可读
/// （由成功的 `IMF2DBuffer::Lock2D` 契约保证）。
unsafe fn repack_strided(ptr: *const u8, pitch: i32, planes: &[(usize, usize)]) -> Vec<u8> {
    let row_stride = pitch.unsigned_abs() as usize;
    let total: usize = planes
        .iter()
        .map(|(rows, row_bytes)| rows * row_bytes)
        .sum();
    let mut out = Vec::with_capacity(total);
    let mut base_row = 0usize;
    for &(rows, row_bytes) in planes {
        for row in 0..rows {
            // SAFETY: 见函数级契约。
            let src = unsafe {
                if pitch >= 0 {
                    ptr.add((base_row + row) * row_stride)
                } else {
                    ptr.sub((base_row + row) * row_stride)
                }
            };
            // SAFETY: 见函数级契约。
            out.extend_from_slice(unsafe { std::slice::from_raw_parts(src, row_bytes) });
        }
        base_row += rows;
    }
    out
}

struct BufferUnlockGuard<'a>(&'a IMFMediaBuffer);

impl Drop for BufferUnlockGuard<'_> {
    fn drop(&mut self) {
        // SAFETY: 与创建处成功的 IMFMediaBuffer::Lock 配对。
        if let Err(e) = unsafe { self.0.Unlock() } {
            tracing::warn!(error = %e, "IMFMediaBuffer::Unlock failed");
        }
    }
}

struct Buffer2DUnlockGuard<'a>(&'a IMF2DBuffer);

impl Drop for Buffer2DUnlockGuard<'_> {
    fn drop(&mut self) {
        // SAFETY: 与创建处成功的 IMF2DBuffer::Lock2D 配对。
        if let Err(e) = unsafe { self.0.Unlock2D() } {
            tracing::warn!(error = %e, "IMF2DBuffer::Unlock2D failed");
        }
    }
}

fn copy_buffer(buffer: &IMFMediaBuffer, format: &StreamFormat) -> Result<Vec<u8>> {
    // 原始像素优先走 2D buffer：能拿到真实行距并重排为紧密布局。
    if let Some(planes) = plane_layout(format) {
        // QueryInterface 转换，失败则回退 1D 路径。
        if let Ok(buffer2d) = buffer.cast::<IMF2DBuffer>() {
            let mut ptr = std::ptr::null_mut();
            let mut pitch = 0i32;
            // SAFETY: out 指针有效；成功后 (ptr, pitch) 描述整帧可读内存。
            unsafe { buffer2d.Lock2D(&mut ptr, &mut pitch) }
                .map_err(win_err("IMF2DBuffer::Lock2D"))?;
            let _guard = Buffer2DUnlockGuard(&buffer2d);
            if ptr.is_null() || pitch == 0 {
                return Err(backend_err(
                    "IMF2DBuffer::Lock2D returned null/zero pitch".into(),
                ));
            }
            // SAFETY: Lock2D 成功，guard 保证函数返回前解锁。
            return Ok(unsafe { repack_strided(ptr, pitch, &planes) });
        }
    }

    // 1D 回退：无行距信息，按紧密排列原样拷贝（MJPEG 等压缩流走此路径）。
    let mut ptr = std::ptr::null_mut();
    let mut len = 0u32;
    // SAFETY: out 指针有效；成功后 ptr 指向 len 字节可读内存。
    unsafe { buffer.Lock(&mut ptr, None, Some(&mut len)) }
        .map_err(win_err("IMFMediaBuffer::Lock"))?;
    let _guard = BufferUnlockGuard(buffer);
    if ptr.is_null() {
        return Err(backend_err(
            "IMFMediaBuffer::Lock returned null pointer".into(),
        ));
    }
    // SAFETY: 见上；guard 保证拷贝完成后解锁。
    Ok(unsafe { std::slice::from_raw_parts(ptr, len as usize) }.to_vec())
}

// ---------------------------------------------------------------------------
// MF 异步回调 → broadcast 帧流
// ---------------------------------------------------------------------------

/// 回调与捕获线程共享的状态（`#[implement]` 消耗回调结构体本身，故状态外置）。
struct CallbackShared {
    frames: broadcast::Sender<Frame>,
    /// 会话单调时钟起点（sample 时间戳缺失时的回退基准）。
    epoch: Instant,
    /// 当前流格式（捕获线程在 `CURRENTMEDIATYPECHANGED` 后更新）。
    format: Mutex<Option<StreamFormat>>,
    /// 回调观察到媒体类型变化时置位，由捕获线程读取并清除。
    media_type_changed: AtomicBool,
    /// 回调 → 捕获线程的控制信号（容量 1：`try_send` 失败即代表已有待处理
    /// 消息，忽略不阻塞，回调线程绝不等待）。
    ///
    /// 为什么不把 reader 直接共享给回调：windows-rs 的 COM 接口不实现
    /// `Send`/`Sync`（apartment 规则），而 `IMFSourceReader` 没有注册的
    /// 代理/stub（真机实测 `AgileReference::new` 返回 0x80040155
    /// REGDB_E_IIDNOTREGISTER），无法封送。因此 reader 的一切调用都留在
    /// 创建它的捕获线程，回调只负责提帧与发信号。
    read_request: SyncSender<CallbackMsg>,
}

/// 回调发给捕获线程的消息。
enum CallbackMsg {
    /// 一帧处理完毕，请求续读下一帧。
    NextSample,
    /// 采集终止（流错误/结束/panic）：捕获线程收尾并关闭帧流，
    /// 订阅者经 `broadcast::RecvError::Closed` 感知，而不是无限等帧。
    Stopped,
}

/// `IMFSourceReaderCallback` 实现：MF 工作线程回调 → `broadcast` 帧流。
/// 背压与释放语义见模块文档。
#[implement(IMFSourceReaderCallback)]
struct FrameCallback {
    shared: Arc<CallbackShared>,
}

/// 锁中毒不视为致命：取回数据继续（FFI 回调路径禁止 panic）。
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

impl FrameCallback {
    /// 返回 `true` 表示继续续读下一帧。
    fn on_sample(
        &self,
        hrstatus: HRESULT,
        flags: u32,
        timestamp_100ns: i64,
        sample: Ref<'_, IMFSample>,
    ) -> bool {
        if hrstatus.is_err() || flags & MF_SOURCE_READERF_ERROR.0 as u32 != 0 {
            tracing::warn!(?hrstatus, "MF source reader sample error; capture stopped");
            return false;
        }
        if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
            tracing::debug!("MF stream ended; capture stopped");
            return false;
        }
        if flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32 != 0 {
            self.shared
                .media_type_changed
                .store(true, Ordering::Release);
        }
        // STREAMTICK 等无帧事件：sample 为空，直接续读。
        let Some(sample) = sample.as_ref() else {
            return true;
        };
        match self.extract_frame(sample, timestamp_100ns) {
            Ok(frame) => {
                if self.shared.frames.send(frame).is_err() {
                    tracing::debug!("no frame subscribers left; capture stopped");
                    return false;
                }
            }
            // 单帧提取失败只丢该帧，不终止会话。
            Err(err) => tracing::warn!(error = %err, "frame extraction failed; frame dropped"),
        }
        true
    }

    fn extract_frame(&self, sample: &IMFSample, timestamp_100ns: i64) -> Result<Frame> {
        let format = (*lock(&self.shared.format))
            .ok_or_else(|| backend_err("stream format not initialized".into()))?;
        let timestamp = if timestamp_100ns > 0 {
            // MF sample 时间戳：100ns 单位，以流起点为零点。
            Duration::from_nanos(timestamp_100ns as u64 * 100)
        } else {
            self.shared.epoch.elapsed()
        };
        // SAFETY: sample 为有效 COM 对象。
        let buffer = unsafe { sample.ConvertToContiguousBuffer() }
            .map_err(win_err("IMFSample::ConvertToContiguousBuffer"))?;
        let data = copy_buffer(&buffer, &format)?;
        Ok(Frame::new(
            data,
            format.format,
            format.resolution,
            timestamp,
        ))
    }
}

// windows-rs 0.101 的 #[implement]：接口 trait 实现在宏生成的 `*_Impl` 类型上
// （它 Deref 到 FrameCallback，字段与辅助方法直接可用）。
impl IMFSourceReaderCallback_Impl for FrameCallback_Impl {
    fn OnReadSample(
        &self,
        hrstatus: HRESULT,
        dwstreamindex: u32,
        dwstreamflags: u32,
        lltimestamp: i64,
        psample: Ref<'_, IMFSample>,
    ) -> windows::core::Result<()> {
        let _ = dwstreamindex;
        // FFI 边界绝不 panic（panic 穿过 COM 回调 = UB）：捕获一切 unwind，
        // 记录并停止采集。
        match catch_unwind(AssertUnwindSafe(|| {
            self.on_sample(hrstatus, dwstreamflags, lltimestamp, psample)
        })) {
            // 通知捕获线程续读；channel 满 = 续读已排队，忽略。
            Ok(true) => {
                let _ = self.shared.read_request.try_send(CallbackMsg::NextSample);
            }
            Ok(false) => {
                let _ = self.shared.read_request.try_send(CallbackMsg::Stopped);
            }
            Err(_) => {
                tracing::error!("panic caught at MF callback boundary; capture stopped");
                let _ = self.shared.read_request.try_send(CallbackMsg::Stopped);
            }
        }
        Ok(())
    }

    fn OnFlush(&self, dwstreamindex: u32) -> windows::core::Result<()> {
        let _ = dwstreamindex;
        Ok(())
    }

    fn OnEvent(
        &self,
        dwstreamindex: u32,
        pevent: Ref<'_, IMFMediaEvent>,
    ) -> windows::core::Result<()> {
        let _ = (dwstreamindex, pevent);
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// 会话：open 握手 + 专用捕获线程
// ---------------------------------------------------------------------------

async fn open_session(id: &DeviceId) -> Result<BackendSession> {
    let id = id.clone();
    let (frames_tx, frames_rx) = broadcast::channel(FRAME_CHANNEL_CAPACITY);
    let (ready_tx, ready_rx) = std_mpsc::channel();
    std::thread::Builder::new()
        .name("camera-mf-capture".into())
        .spawn(move || capture_thread_main(id, frames_tx, ready_tx))
        .map_err(|e| backend_err(format!("failed to spawn MF capture thread: {e}")))?;

    // 等捕获线程完成设备打开（阻塞等待放 spawn_blocking，不占 async worker）。
    // 若本 future 被取消：frames_rx 与 ready_rx 一并 drop，捕获线程随后观察到
    // receiver_count == 0，走完整清理路径。
    let device = tokio::task::spawn_blocking(move || ready_rx.recv())
        .await
        .map_err(join_error)?
        .map_err(|_| {
            backend_err("MF capture thread exited before reporting open result".into())
        })??;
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
    let outcome = with_mf(|| {
        let activates = enumerate_activates()?;
        let mut found = None;
        for activate in activates {
            match activate_device_info(&activate) {
                Ok(info) if info.id() == &id => {
                    found = Some((activate, info));
                    break;
                }
                Ok(_) => {}
                Err(err) => tracing::debug!(error = %err, "skipping unreadable camera device"),
            }
        }
        let Some((activate, device)) = found else {
            return Err(Error::DeviceNotFound(id.clone()));
        };

        // SAFETY: activate 来自视频捕获设备枚举。
        let media_source = unsafe { activate.ActivateObject::<IMFMediaSource>() }
            .map_err(|e| Error::DeviceUnavailable(format!("{}: {e}", device.name())))?;

        let (read_tx, read_rx) = std_mpsc::sync_channel(1);
        let shared = Arc::new(CallbackShared {
            frames: frames.clone(),
            epoch: Instant::now(),
            format: Mutex::new(None),
            media_type_changed: AtomicBool::new(false),
            read_request: read_tx,
        });
        let callback: IMFSourceReaderCallback = FrameCallback {
            shared: shared.clone(),
        }
        .into();

        let attrs = create_attributes(2)?;
        // SAFETY: callback 实现 IMFSourceReaderCallback，属性键为 MF 定义常量。
        unsafe { attrs.SetUnknown(&MF_SOURCE_READER_ASYNC_CALLBACK, &callback) }
            .map_err(win_err("IMFAttributes::SetUnknown(async callback)"))?;
        // 禁用转换器：只交付原生支持的格式，不静默转换。
        // SAFETY: 属性键为 MF 定义常量。
        unsafe { attrs.SetUINT32(&MF_READWRITE_DISABLE_CONVERTERS, 1) }
            .map_err(win_err("IMFAttributes::SetUINT32(disable converters)"))?;

        // SAFETY: media_source 已激活，attrs 配置完整。
        let reader = unsafe { MFCreateSourceReaderFromMediaSource(&media_source, &attrs) }
            .map_err(|e| Error::DeviceUnavailable(format!("{}: {e}", device.name())))?;
        // SAFETY: 视频流索引常量合法。
        unsafe { reader.SetStreamSelection(VIDEO_STREAM, true) }
            .map_err(win_err("IMFSourceReader::SetStreamSelection"))?;

        // 当前类型不支持时，在原生类型里协商最高分辨率的支持格式。
        // SAFETY: reader 已选中视频流。
        let current = unsafe { reader.GetCurrentMediaType(VIDEO_STREAM) }
            .map_err(win_err("IMFSourceReader::GetCurrentMediaType"))?;
        let format = match read_stream_format(&current) {
            Ok(format) => format,
            Err(_) => negotiate_native_type(&reader)?,
        };
        tracing::debug!(device = %device.name(), ?format, "MF stream format selected");
        *lock(&shared.format) = Some(format);

        // 首发异步读，之后由回调发信号、本线程续读。
        // SAFETY: 异步回调已配置。
        unsafe { reader.ReadSample(VIDEO_STREAM, 0, None, None, None, None) }
            .map_err(win_err("IMFSourceReader::ReadSample(async)"))?;

        // ready 接收端已 drop 说明 open future 被取消：仍继续走下面循环，
        // receiver_count 已为 0，立即进入清理。
        let _ = ready.send(Ok(device.clone()));

        // 读循环：reader 的一切调用都留在本线程（见 CallbackShared 注释）。
        // 所有订阅者 drop 或回调停止续读（设备拔出/流错误）后退出。
        loop {
            if frames.receiver_count() == 0 {
                break;
            }
            match read_rx.recv_timeout(Duration::from_millis(50)) {
                Ok(CallbackMsg::Stopped) => {
                    tracing::debug!("capture stopped by MF callback");
                    break;
                }
                Ok(CallbackMsg::NextSample) => {
                    if shared.media_type_changed.swap(false, Ordering::AcqRel) {
                        // SAFETY: reader 由本线程持有。
                        let updated = unsafe { reader.GetCurrentMediaType(VIDEO_STREAM) }
                            .map_err(win_err("IMFSourceReader::GetCurrentMediaType"))
                            .and_then(|media_type| read_stream_format(&media_type));
                        match updated {
                            Ok(format) => {
                                tracing::debug!(?format, "MF stream media type changed");
                                *lock(&shared.format) = Some(format);
                            }
                            Err(err) => {
                                tracing::warn!(error = %err, "failed to refresh stream format")
                            }
                        }
                    }
                    if frames.receiver_count() == 0 {
                        break;
                    }
                    // SAFETY: 异步模式下参数全空即合法。
                    if let Err(e) =
                        unsafe { reader.ReadSample(VIDEO_STREAM, 0, None, None, None, None) }
                    {
                        tracing::warn!(error = %e, "async ReadSample re-issue failed; capture stopped");
                        break;
                    }
                }
                Err(std_mpsc::RecvTimeoutError::Timeout) => continue,
                // 回调对象已释放（不会再有帧），正常收尾。
                Err(std_mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }

        // 清理：Flush 丢弃在途回调，再 Shutdown 媒体源。
        // reader / media_source / callback 在闭包返回时 drop（MFShutdown 之前）。
        // SAFETY: reader 仍存活，Flush 为合法关闭序列的一部分。
        if let Err(e) = unsafe { reader.Flush(VIDEO_STREAM) } {
            tracing::warn!(error = %e, "IMFSourceReader::Flush failed during close");
        }
        // SAFETY: Shutdown 释放设备占用，使其他进程可重新打开。
        if let Err(e) = unsafe { media_source.Shutdown() } {
            tracing::warn!(error = %e, "IMFMediaSource::Shutdown failed during close");
        }
        tracing::debug!(device = %device.name(), "MF camera session closed");
        Ok(device)
    });

    // open 阶段失败：把错误回报给 async 侧（已成功回报过时 send 失败，忽略）。
    if let Err(err) = outcome {
        let _ = ready.send(Err(err));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fmt(format: PixelFormat, width: u32, height: u32) -> StreamFormat {
        StreamFormat {
            format,
            resolution: Resolution::new(width, height),
        }
    }

    #[test]
    fn subtype_mapping_covers_supported_formats() {
        assert_eq!(map_subtype(&MFVideoFormat_NV12), Some(PixelFormat::Nv12));
        assert_eq!(map_subtype(&MFVideoFormat_YUY2), Some(PixelFormat::Yuyv));
        assert_eq!(map_subtype(&MFVideoFormat_I420), Some(PixelFormat::I420));
        assert_eq!(map_subtype(&MFVideoFormat_IYUV), Some(PixelFormat::I420));
        assert_eq!(map_subtype(&MFVideoFormat_MJPG), Some(PixelFormat::Mjpeg));
        assert_eq!(map_subtype(&GUID::zeroed()), None);
    }

    #[test]
    fn classify_device_by_symlink_and_name() {
        assert_eq!(
            classify_device("\\\\?\\USB#VID_046D&PID_0825#...", "Logitech C920"),
            DeviceKind::Usb
        );
        assert_eq!(
            classify_device("\\\\?\\SWD#DEVICECONTROLLER#...", "OBS Virtual Camera"),
            DeviceKind::Virtual
        );
        assert_eq!(
            classify_device("\\\\?\\ACPI#INT33CA#...", "Integrated Camera"),
            DeviceKind::Builtin
        );
        assert_eq!(
            classify_device("\\\\?\\PCI#SOMETHING#...", "My Virtual Cam"),
            DeviceKind::Virtual
        );
    }

    #[test]
    fn plane_layout_matches_pixel_format_docs() {
        assert_eq!(
            plane_layout(&fmt(PixelFormat::Yuyv, 4, 2)),
            Some(vec![(2, 8)])
        );
        assert_eq!(
            plane_layout(&fmt(PixelFormat::Nv12, 4, 2)),
            Some(vec![(2, 4), (1, 4)])
        );
        assert_eq!(
            plane_layout(&fmt(PixelFormat::I420, 4, 4)),
            Some(vec![(4, 4), (2, 2), (2, 2)])
        );
        assert_eq!(plane_layout(&fmt(PixelFormat::Mjpeg, 4, 2)), None);
    }

    #[test]
    fn repack_tight_stride_is_plain_copy() {
        // 2x2 YUY2，stride == 每行紧密字节数。
        let data: Vec<u8> = (0..8).collect();
        let planes = plane_layout(&fmt(PixelFormat::Yuyv, 2, 2)).unwrap();
        // SAFETY: data 覆盖 planes 全部行。
        let out = unsafe { repack_strided(data.as_ptr(), 4, &planes) };
        assert_eq!(out, data);
    }

    #[test]
    fn repack_padded_stride_drops_padding() {
        // 2x2 Gray8，stride 4（每行 2 字节数据 + 2 字节 padding）。
        let data: Vec<u8> = vec![1, 2, 0xEE, 0xEE, 3, 4, 0xEE, 0xEE];
        let planes = plane_layout(&fmt(PixelFormat::Gray8, 2, 2)).unwrap();
        // SAFETY: data 覆盖 2 行 × stride 4。
        let out = unsafe { repack_strided(data.as_ptr(), 4, &planes) };
        assert_eq!(out, vec![1, 2, 3, 4]);
    }

    #[test]
    fn repack_negative_pitch_flips_rows() {
        // 自底向上 2x2 Gray8（|pitch| = 2，无 padding）。按 MSDN
        // IMF2DBuffer::Lock2D：返回指针指向**逻辑顶行**（图像呈现方向），
        // 负 pitch 时下一行在更低地址。因此缓冲区内存低→高为：
        // 逻辑第 1 行 [3,4]，逻辑顶行 [1,2]。
        let data: Vec<u8> = vec![3, 4, 1, 2];
        let planes = plane_layout(&fmt(PixelFormat::Gray8, 2, 2)).unwrap();
        // SAFETY: ptr 指向逻辑顶行 data+2，负 pitch 下两行均在 data 内。
        let out = unsafe { repack_strided(data.as_ptr().add(2), -2, &planes) };
        assert_eq!(out, vec![1, 2, 3, 4]);
    }

    #[test]
    fn repack_nv12_planes_stay_contiguous() {
        // 2x2 NV12，Y stride 4（2 数据 + 2 padding），UV stride 4。
        let mut data = vec![1, 2, 0xEE, 0xEE, 3, 4, 0xEE, 0xEE];
        data.extend_from_slice(&[5, 6, 0xEE, 0xEE]); // UV 行
        let planes = plane_layout(&fmt(PixelFormat::Nv12, 2, 2)).unwrap();
        // SAFETY: data 覆盖 3 行 × stride 4。
        let out = unsafe { repack_strided(data.as_ptr(), 4, &planes) };
        assert_eq!(out, vec![1, 2, 3, 4, 5, 6]);
    }

    /// 真机冒烟测试：枚举 + 打开首台设备收一帧。默认忽略，按需
    /// `cargo test -- --ignored mf_hardware_smoke` 运行。
    #[tokio::test]
    #[ignore = "requires a physical camera"]
    async fn mf_hardware_smoke() {
        let backend = MfBackend;
        let devices = backend.enumerate().await.unwrap();
        assert!(!devices.is_empty(), "no camera found on this machine");
        let mut session = backend.open(devices[0].id()).await.unwrap();
        let frame = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                match session.frames.recv().await {
                    Ok(frame) => break frame,
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(e) => panic!("frame stream closed: {e}"),
                }
            }
        })
        .await
        .expect("no frame within 5s");
        assert!(!frame.data().is_empty());
    }
}

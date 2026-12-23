//! 采集示例：枚举摄像头 → 打开第一台 → 收 10 帧并统计实际帧率，
//! 顺带演示多订阅者模型。需要真实摄像头硬件（Windows / MediaFoundation，
//! Linux / V4L2）。
//!
//! 运行：
//!
//! ```text
//! cargo run --example capture
//! ```
//!
//! 看后端 debug 日志（会话开关、丢帧等）：
//!
//! ```text
//! RUST_LOG=camera_manager=debug cargo run --example capture
//! ```

use std::time::Duration;

use camera_manager::session::{self, CameraSession};
use camera_manager::{Error, Result};

/// 收帧数量。
const FRAME_COUNT: usize = 10;

#[tokio::main]
async fn main() -> Result<()> {
    // RUST_LOG 环境变量控制日志级别，默认只显式 println 的内容。
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    let devices = session::enumerate_devices().await?;
    println!("发现 {} 台摄像头:", devices.len());
    for d in &devices {
        println!("  [{}] {} ({:?})", d.id(), d.name(), d.kind());
    }

    let first = devices.first().ok_or(Error::NoDevice)?;
    println!("\n打开: {}", first.name());
    let mut cam = CameraSession::open(first.id()).await?;

    // 第二个订阅者：演示帧流的多订阅者模型（各自独立收帧）。
    let mut second = cam.subscribe();

    let mut first_ts = None;
    let mut last_ts = Duration::ZERO;
    for i in 0..FRAME_COUNT {
        let frame = cam.next_frame().await?;
        println!(
            "帧 {:>2}: {} {:?} @ {:>7.3}s ({} 字节)",
            i,
            frame.resolution(),
            frame.format(),
            frame.timestamp().as_secs_f64(),
            frame.data().len()
        );
        first_ts.get_or_insert(frame.timestamp());
        last_ts = frame.timestamp();
    }

    // 第二订阅者从订阅后一直在积压，首次 recv 会触发 Lagged（丢旧帧）：
    // Lagged 不是错误，报告丢帧数后继续 recv 即可拿到最新帧。
    use tokio::sync::broadcast::error::RecvError;
    let frame = loop {
        match second.recv().await {
            Ok(f) => break f,
            Err(RecvError::Lagged(skipped)) => {
                println!("\n第二订阅者积压丢帧 {} 张（背压策略：丢旧保新）", skipped);
            }
            Err(RecvError::Closed) => {
                return Err(Error::Backend("camera frame stream closed".into()));
            }
        }
    };
    println!(
        "第二订阅者收到最新帧 @ {:.3}s",
        frame.timestamp().as_secs_f64()
    );

    let elapsed = last_ts - first_ts.expect("FRAME_COUNT > 0 保证已收帧");
    println!(
        "实际帧率: {:.1} fps（{} 帧 / {:.3}s）",
        (FRAME_COUNT - 1) as f64 / elapsed.as_secs_f64(),
        FRAME_COUNT,
        elapsed.as_secs_f64()
    );
    Ok(())
}

//! `yuxta record FILE`: captures and encodes the virtual monitor into a raw
//! H.264 file for a set time, then prints what it measured. A development
//! tool for checking capture and encoding without a browser.

use std::io::Write as _;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::Context as _;
use yuxta_core::Config;
use yuxta_encode::{H264, Kind, Settings};

use crate::pipeline;

/// CPU time of every thread of this process so far (`/proc/self/stat`).
fn cpu_seconds() -> f64 {
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
    // Fields after the command name, which may contain spaces, start at its closing parenthesis.
    let fields: Vec<&str> = stat.rsplit_once(')').map(|(_, rest)| rest.split_whitespace().collect()).unwrap_or_default();
    let ticks: f64 = fields.get(11..13).map(|t| t.iter().filter_map(|v| v.parse::<f64>().ok()).sum()).unwrap_or(0.0);
    ticks / rustix::param::clock_ticks_per_second() as f64
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    sorted.get(((sorted.len() as f64 - 1.0) * p).round() as usize).copied().unwrap_or(f64::NAN)
}

pub fn record(config: &Config, file: &Path, seconds: u64, software: bool, memory: bool) -> anyhow::Result<()> {
    let display = crate::desktop::connect()?;
    let monitor = display.create(&config.monitor())?;
    let result = (|| {
        let settings = Settings {
            width: monitor.width,
            height: monitor.height,
            fps: config.refresh_hz,
            bitrate_kbps: config.bitrate_kbps,
            device: yuxta_encode::DEFAULT_DEVICE.into(),
        };
        let mut encoder = if software { H264::open(Kind::X264, &settings)? } else { H264::open_best(&settings)? };
        let capture = pipeline::start(&*display, &monitor, config.refresh_hz, &mut encoder, !memory)?;
        capture.active.store(true, std::sync::atomic::Ordering::Relaxed);
        println!(
            "Recording {} ({}x{}) with {:?}, {}, for {seconds} s into {}.",
            monitor.name,
            monitor.width,
            monitor.height,
            encoder.kind(),
            if capture.gpu { "frames on the GPU" } else { "frames through memory" },
            file.display()
        );
        let mut out = std::io::BufWriter::new(std::fs::File::create(file).with_context(|| format!("creating {}", file.display()))?);
        let (mut encode_ms, mut latency_ms, mut bytes, mut keyframes) = (Vec::new(), Vec::new(), 0usize, 0usize);
        let (start, cpu_start) = (Instant::now(), cpu_seconds());
        while start.elapsed() < Duration::from_secs(seconds) {
            // A still monitor sends nothing: stop on time all the same.
            let left = Duration::from_secs(seconds).saturating_sub(start.elapsed());
            let frame = match capture.frames.recv_timeout(left) {
                Ok(frame) => frame?,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => break,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => anyhow::bail!("the capture thread stopped"),
            };
            let t = Instant::now();
            if let Some(p) = frame.encode(&mut encoder)? {
                encode_ms.push(t.elapsed().as_secs_f64() * 1000.0);
                latency_ms.push(yuxta_core::now_us().saturating_sub(p.presented_us) as f64 / 1000.0);
                bytes += p.data.len();
                keyframes += usize::from(p.keyframe);
                out.write_all(&p.data)?;
            }
            let _ = capture.recycle.send(frame.pixels);
        }
        out.flush()?;
        let (secs, cpu) = (start.elapsed().as_secs_f64(), cpu_seconds() - cpu_start);
        encode_ms.sort_by(f64::total_cmp);
        latency_ms.sort_by(f64::total_cmp);
        let frames = encode_ms.len();
        println!("Frames: {frames} in {secs:.1} s ({:.1} fps), {keyframes} keyframes.", frames as f64 / secs);
        println!(
            "Convert + upload + encode per frame: p50 {:.1} ms, p95 {:.1} ms, max {:.1} ms.",
            percentile(&encode_ms, 0.5),
            percentile(&encode_ms, 0.95),
            percentile(&encode_ms, 1.0)
        );
        println!(
            "Presented on the monitor to encoded: p50 {:.1} ms, p95 {:.1} ms. Frames dropped while the encoder was busy: {}.",
            percentile(&latency_ms, 0.5),
            percentile(&latency_ms, 0.95),
            capture.dropped.load(std::sync::atomic::Ordering::Relaxed)
        );
        println!("Bitrate: {:.1} Mbit/s. CPU: {:.0} % of one core.", bytes as f64 * 8.0 / secs / 1e6, cpu / secs * 100.0);
        Ok(())
    })();
    display.remove(&monitor.name)?;
    result
}

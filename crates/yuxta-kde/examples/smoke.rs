//! Smoke test inside a KDE Plasma session (a nested `kwin_wayland --virtual`
//! will do): makes the virtual monitor, moves the pointer across it through
//! fake input and counts the frames PipeWire delivers. Exits non-zero on
//! failure.

use std::time::{Duration, Instant};

use yuxta_core::{DisplayBackend, InputEvent, MonitorSpec};

fn main() -> anyhow::Result<()> {
    let kde = yuxta_kde::Kde::connect()?;
    let spec = MonitorSpec { name: "YUXTA".into(), width: 1280, height: 800, refresh_hz: 60, position: "auto-right".into() };
    let monitor = kde.create(&spec)?;
    println!("monitor: {monitor:?}");
    assert_eq!((monitor.width, monitor.height), (1280, 800));
    let mut capture = kde.capture(&monitor, 60).unwrap()?;
    let mut input = kde.input(&monitor).unwrap()?;
    let mover = std::thread::spawn(move || {
        for i in 0..200 {
            let t = f64::from(i) / 200.0;
            input.send(InputEvent::Move { x: t, y: 1.0 - t }).unwrap();
            std::thread::sleep(Duration::from_millis(10));
        }
        input.send(InputEvent::Button { button: yuxta_core::Button::Left, pressed: true }).unwrap();
        input.send(InputEvent::Button { button: yuxta_core::Button::Left, pressed: false }).unwrap();
        input.send(InputEvent::Scroll { dx: 0.0, dy: 10.0 }).unwrap();
    });
    let (start, mut frames, mut lit) = (Instant::now(), 0, false);
    while start.elapsed() < Duration::from_secs(2) {
        capture.next_frame(&mut |f| {
            assert_eq!((f.width, f.height), (1280, 800));
            lit |= f.data.iter().any(|&b| b != 0);
            Ok(())
        })?;
        frames += 1;
    }
    mover.join().unwrap();
    println!("frames in 2 s: {frames}, any non-black pixel: {lit}");
    drop(capture);
    kde.remove(&monitor.name)?;
    assert!(!kde.monitors()?.iter().any(|m| m.name == monitor.name), "monitor left behind");
    anyhow::ensure!(frames > 20, "too few frames: {frames}");
    println!("KDE smoke test passed");
    Ok(())
}

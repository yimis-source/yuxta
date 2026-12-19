//! Smoke test of X11 capture and touch on any X server (Xwayland will do):
//! opens a window, repaints it, captures its rectangle through MIT-SHM and
//! moves the pointer over it through XTEST. Making the monitor itself needs
//! a real X server with a free output, so it is not covered here.

use std::time::{Duration, Instant};

use x11rb::connection::Connection as _;
use x11rb::protocol::xproto::{ConnectionExt as _, CreateGCAux, CreateWindowAux, EventMask, Rectangle, WindowClass};
use yuxta_core::{CaptureBackend, InputBackend, InputEvent, Monitor};

fn main() -> anyhow::Result<()> {
    let (conn, screen) = x11rb::connect(None)?;
    let root = conn.setup().roots[screen].root;
    let (w, h) = (320u16, 200u16);
    let win = conn.generate_id()?;
    conn.create_window(
        0,
        win,
        root,
        0,
        0,
        w,
        h,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &CreateWindowAux::new().override_redirect(1).event_mask(EventMask::EXPOSURE),
    )?;
    conn.map_window(win)?;
    let gc = conn.generate_id()?;
    conn.create_gc(gc, win, &CreateGCAux::new())?;
    conn.flush()?;
    std::thread::sleep(Duration::from_millis(300));
    let geo = conn.translate_coordinates(win, root, 0, 0)?.reply()?;
    let monitor = Monitor { name: "TEST".into(), x: i32::from(geo.dst_x), y: i32::from(geo.dst_y), width: u32::from(w), height: u32::from(h) };
    println!("window at {},{}", monitor.x, monitor.y);
    let mut capture = yuxta_x11::ShmCapture::connect(&monitor, 60)?;
    let painter = std::thread::spawn(move || -> anyhow::Result<()> {
        for i in 0..120u32 {
            let colour = if i % 2 == 0 { 0x00ff_0000 } else { 0x0000_00ff };
            conn.change_gc(gc, &x11rb::protocol::xproto::ChangeGCAux::new().foreground(colour))?;
            conn.poly_fill_rectangle(win, gc, &[Rectangle { x: 0, y: 0, width: w, height: h }])?;
            conn.flush()?;
            std::thread::sleep(Duration::from_millis(16));
        }
        Ok(())
    });
    let (start, mut frames, mut reds, mut blues) = (Instant::now(), 0, 0, 0);
    while start.elapsed() < Duration::from_millis(1500) {
        capture.next_frame(&mut |f| {
            // Xrgb8888: B, G, R, X in memory; look at the middle pixel.
            let at = (f.height as usize / 2) * f.stride as usize + f.width as usize / 2 * 4;
            match (f.data[at], f.data[at + 2]) {
                (0, 255) => reds += 1,
                (255, 0) => blues += 1,
                _ => {}
            }
            Ok(())
        })?;
        frames += 1;
    }
    painter.join().unwrap()?;
    println!("frames: {frames}, red: {reds}, blue: {blues}");
    let mut input = yuxta_x11::XTest::connect(&monitor)?;
    input.send(InputEvent::Move { x: 0.5, y: 0.5 })?;
    std::thread::sleep(Duration::from_millis(100));
    let (conn, _) = x11rb::connect(None)?;
    let p = conn.query_pointer(root)?.reply()?;
    let want = (monitor.x + 160, monitor.y + 100);
    println!("pointer at {},{}, want about {want:?}", p.root_x, p.root_y);
    anyhow::ensure!(frames > 20 && reds > 0 && blues > 0, "capture did not follow the window");
    anyhow::ensure!((i32::from(p.root_x) - want.0).abs() <= 1 && (i32::from(p.root_y) - want.1).abs() <= 1, "XTEST did not move the pointer");
    println!("X11 smoke test passed");
    Ok(())
}

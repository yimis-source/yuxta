//! Local KWin 6 controls. A transient script runs on the user's session bus.

use std::io::Write;
use std::process::Command;

use anyhow::{Context as _, bail, ensure};
use yuxta_core::ipc::{Operation, dbus_call};
use zbus::blocking::{Connection, Proxy};

const BUS: &str = "org.kde.KWin";

fn script(source: &str) -> anyhow::Result<String> {
    let mut file = tempfile::Builder::new().prefix("yuxta-").suffix(".js").tempfile()?;
    file.write_all(source.as_bytes())?;
    let path = file.path().to_str().context("KWin needs a UTF-8 script path")?;
    let connection = Connection::session()?;
    let scripting = Proxy::new(&connection, BUS, "/Scripting", "org.kde.kwin.Scripting")?;
    let id: i32 = scripting.call("loadScript", &(path, path))?;
    ensure!(id >= 0, "KWin refused the script");
    let run = Proxy::new(&connection, BUS, format!("/Scripting/Script{id}"), "org.kde.kwin.Script").and_then(|p| p.call::<_, _, ()>("run", &()));
    // Even a script that failed to run must be unregistered before unlink.
    let unloaded = scripting.call::<_, _, bool>("unloadScript", &(path,));
    run.context("running a KWin script")?;
    ensure!(unloaded?, "KWin did not unload the script");
    Ok("ok".into())
}

fn kscreen(args: &[String]) -> anyhow::Result<String> {
    let result = Command::new("kscreen-doctor").args(args).output().context("running kscreen-doctor (install libkscreen)")?;
    ensure!(result.status.success(), "kscreen-doctor: {}", String::from_utf8_lossy(&result.stderr));
    Ok(String::from_utf8_lossy(&result.stdout).trim().into())
}

pub fn execute(operation: &Operation) -> anyhow::Result<String> {
    const ROTATIONS: [&str; 8] = ["normal", "left", "inverted", "right", "flipped", "flipped90", "flipped180", "flipped270"];
    operation.validate()?;
    match operation {
        Operation::MoveWindow(output) => script(&format!(
            r#"
            const screen = workspace.screens.find(s => s.name === "{output}");
            if (!screen || !workspace.activeWindow) throw new Error("Missing output or active window");
            workspace.sendClientToScreen(workspace.activeWindow, screen);
        "#
        )),
        Operation::Workspace(output, name) => script(&format!(
            r#"
            const screen = workspace.screens.find(s => s.name === "{output}");
            const desktop = workspace.desktops.find(d => d.name === "{name}" || d.id === "{name}") || workspace.desktops[Number("{name}") - 1];
            if (!screen || !desktop) throw new Error("Missing output or desktop");
            if (!workspace.setCurrentDesktopForScreen) throw new Error("KWin lacks per-screen desktops");
            workspace.setCurrentDesktopForScreen(desktop, screen);
        "#
        )),
        Operation::Scale(output, factor) => kscreen(&[format!("output.{output}.scale.{factor}")]),
        Operation::Transform(output, n) => kscreen(&[format!("output.{output}.rotation.{}", ROTATIONS[*n as usize])]),
        Operation::Native(args) => match args.split_first() {
            Some((cmd, rest)) if cmd == "dbus" => dbus_call(BUS, rest),
            Some((cmd, rest)) if cmd == "kscreen" => kscreen(rest),
            Some((cmd, [source])) if cmd == "script" => script(source),
            _ => bail!("expected dbus OBJECT_PATH INTERFACE.METHOD [ARGS...], kscreen ARGS... or script JAVASCRIPT"),
        },
    }
}

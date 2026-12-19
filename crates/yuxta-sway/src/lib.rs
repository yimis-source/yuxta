//! Sway: the virtual monitor through `swaymsg`. Capture and touch need
//! nothing here: Sway offers the same wlr-screencopy and wlr-virtual-pointer
//! that Hyprland does.

use std::process::Command;

use anyhow::{Context as _, bail};
use yuxta_core::{DisplayBackend, Monitor, MonitorSpec};

/// Whether this process runs inside a Sway session.
pub fn in_session() -> bool {
    std::env::var_os("SWAYSOCK").is_some_and(|v| !v.is_empty())
}

/// Runs `swaymsg` and returns its standard output.
pub fn swaymsg(args: &[&str]) -> anyhow::Result<String> {
    let out = Command::new("swaymsg").args(args).output().context("running swaymsg (is Sway installed?)")?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !out.status.success() {
        bail!("swaymsg {}: {}{}", args.join(" "), text, String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(text)
}

/// The running Sway's version, such as `1.10`.
pub fn version() -> anyhow::Result<String> {
    let json: serde_json::Value = serde_json::from_str(&swaymsg(&["-t", "get_version"])?).context("reading swaymsg's version")?;
    json["human_readable"].as_str().map(str::to_string).context("swaymsg reported no version")
}

/// The virtual monitor on Sway: `create_output` makes a headless output,
/// which Sway names itself (`HEADLESS-1`), then `output` sets its mode and
/// position. `unplug` removes it.
pub struct Sway;

impl Sway {
    pub fn connect() -> anyhow::Result<Self> {
        if !in_session() {
            bail!("not running in a Sway session; start yuxta from a terminal inside Sway");
        }
        Ok(Self)
    }
}

impl DisplayBackend for Sway {
    fn create(&self, spec: &MonitorSpec) -> anyhow::Result<Monitor> {
        let before = self.monitors()?;
        swaymsg(&["create_output"])?;
        let name = self
            .monitors()?
            .into_iter()
            .map(|m| m.name)
            .find(|n| n.starts_with("HEADLESS-") && !before.iter().any(|m| &m.name == n))
            .context("Sway created no headless output")?;
        let (x, y) = yuxta_core::position(&spec.position, spec.width, spec.height, &before);
        let mode = format!("{}x{}@{}Hz", spec.width, spec.height, spec.refresh_hz);
        let set = swaymsg(&["output", &name, "mode", "--custom", &mode, "position", &x.to_string(), &y.to_string(), "scale", "1"]);
        let found = set.and_then(|_| self.monitors()?.into_iter().find(|m| m.name == name).context("the virtual monitor vanished"));
        if found.is_err() {
            let _ = self.remove(&name);
        }
        found
    }

    fn remove(&self, name: &str) -> anyhow::Result<()> {
        if self.monitors()?.iter().any(|m| m.name == name) {
            swaymsg(&["output", name, "unplug"])?;
        }
        Ok(())
    }

    fn monitors(&self) -> anyhow::Result<Vec<Monitor>> {
        parse_outputs(&swaymsg(&["-t", "get_outputs", "--raw"])?)
    }
}

/// `swaymsg -t get_outputs` as [`Monitor`]s: position from `rect`, size in
/// pixels of the mode. Disabled outputs are left out.
pub fn parse_outputs(json: &str) -> anyhow::Result<Vec<Monitor>> {
    let list: Vec<serde_json::Value> = serde_json::from_str(json).context("reading swaymsg's output list")?;
    list.iter()
        .filter(|o| o["active"].as_bool().unwrap_or(true))
        .map(|o| {
            let int = |v: &serde_json::Value, k: &str| v[k].as_i64().with_context(|| format!("output without {k}"));
            let mode = &o["current_mode"];
            Ok(Monitor {
                name: o["name"].as_str().context("output without a name")?.to_string(),
                x: int(&o["rect"], "x")? as i32,
                y: int(&o["rect"], "y")? as i32,
                width: int(mode, "width")? as u32,
                height: int(mode, "height")? as u32,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(name: &str, x: i32, y: i32, width: u32, height: u32) -> Monitor {
        Monitor { name: name.into(), x, y, width, height }
    }

    #[test]
    fn outputs_are_read_and_inactive_ones_skipped() {
        let json = r#"[
            {"name":"eDP-1","active":true,"rect":{"x":0,"y":0,"width":1280,"height":800},"current_mode":{"width":2560,"height":1600,"refresh":60000}},
            {"name":"HDMI-A-1","active":false,"rect":{"x":0,"y":0,"width":0,"height":0},"current_mode":{}},
            {"name":"HEADLESS-1","active":true,"rect":{"x":1280,"y":0,"width":2000,"height":1200},"current_mode":{"width":2000,"height":1200,"refresh":60000}}
        ]"#;
        assert_eq!(parse_outputs(json).unwrap(), vec![m("eDP-1", 0, 0, 2560, 1600), m("HEADLESS-1", 1280, 0, 2000, 1200)]);
        assert!(parse_outputs(r#"[{"name":"X","active":true}]"#).is_err());
    }
}

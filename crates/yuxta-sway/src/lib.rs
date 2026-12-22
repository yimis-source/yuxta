//! Sway: the virtual monitor through `swaymsg`. Capture and touch need
//! nothing here: Sway offers the same wlr-screencopy and wlr-virtual-pointer
//! that Hyprland does.

use std::process::Command;

use anyhow::{Context as _, bail};
use yuxta_core::ipc::Operation;
use yuxta_core::{DisplayBackend, Monitor, MonitorSpec};

/// Whether this process runs inside a Sway session.
pub fn in_session() -> bool {
    std::env::var_os("SWAYSOCK").is_some_and(|v| !v.is_empty())
}

/// Runs `swaymsg` and returns its standard output.
///
/// Commands (as opposed to `-t` queries) are passed as a single positional
/// argument: split argv would let swaymsg's own option parser eat command
/// flags such as `--custom`, failing on every Sway version.
pub fn swaymsg(args: &[&str]) -> anyhow::Result<String> {
    let joined = args.join(" ");
    let one = [joined.as_str()];
    let argv: &[&str] = if args.first().is_some_and(|a| !a.starts_with('-')) && args.len() > 1 { &one } else { args };
    let out = Command::new("swaymsg").args(argv).output().context("running swaymsg (is Sway installed?)")?;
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

fn ipc_command(op: &Operation) -> anyhow::Result<Vec<String>> {
    op.validate()?;
    const TRANSFORMS: [&str; 8] = ["normal", "90", "180", "270", "flipped", "flipped-90", "flipped-180", "flipped-270"];
    Ok(match op {
        Operation::Native(args) => args.clone(),
        Operation::MoveWindow(output) => vec![format!("move container to output {output}")],
        Operation::Workspace(output, workspace) => vec![format!("workspace {workspace}; move workspace to output {output}")],
        Operation::Scale(output, factor) => vec![format!("output {output} scale {factor}")],
        Operation::Transform(output, n) => vec![format!("output {output} transform {}", TRANSFORMS[*n as usize])],
    })
}

impl DisplayBackend for Sway {
    fn ipc(&self, operation: &Operation) -> anyhow::Result<String> {
        let args = ipc_command(operation)?;
        if matches!(operation, Operation::Native(_)) && args.iter().any(|arg| arg == "--monitor" || arg == "-m") {
            // A subscription may never finish. Stream events to the caller.
            let status = Command::new("swaymsg").args(&args).status().context("monitoring Sway events")?;
            anyhow::ensure!(status.success(), "swaymsg exited with {status}");
            return Ok(String::new());
        }
        swaymsg(&args.iter().map(String::as_str).collect::<Vec<_>>())
    }

    fn create(&self, spec: &MonitorSpec) -> anyhow::Result<Monitor> {
        // Sway positions are logical coordinates. A scaled or rotated
        // monitor can occupy a different rectangle from its capture mode.
        let before = parse_geometry(&swaymsg(&["-t", "get_outputs", "--raw"])?, "rect")?;
        swaymsg(&["create_output"])?;
        let name = new_headless(&before, self.monitors()?)?;
        let (x, y) = yuxta_core::position(&spec.position, spec.width, spec.height, &before);
        let mode = format!("{}x{}@{}Hz", spec.width, spec.height, spec.refresh_hz);
        let set = swaymsg(&["output", &name, "mode", "--custom", &mode, "position", &x.to_string(), &y.to_string(), "scale", "1"]);
        let found = set.and_then(|_| self.monitors()?.into_iter().find(|m| m.name == name).context("the virtual monitor vanished"));
        if let Err(e) = &found {
            self.remove(&name).with_context(|| format!("{e:#}; also failed to clean up {name}"))?;
        }
        found
    }

    fn remove(&self, name: &str) -> anyhow::Result<()> {
        if is_headless(name) && self.monitors()?.iter().any(|m| m.name == name) {
            // `unplug` exists since Sway 1.8; 1.7 only accepts `disable`,
            // and even then its headless outputs stay active, so verify.
            if let Err(unplug) = swaymsg(&["output", name, "unplug"]) {
                swaymsg(&["output", name, "disable"]).with_context(|| format!("{unplug}; output {name} disable failed too"))?;
            }
            if self.monitors()?.iter().any(|m| m.name == name) {
                bail!("Sway did not remove {name}. Restart Sway to clear it. Hot removal requires Sway 1.8+.");
            }
        }
        Ok(())
    }

    fn monitors(&self) -> anyhow::Result<Vec<Monitor>> {
        parse_outputs(&swaymsg(&["-t", "get_outputs", "--raw"])?)
    }
}

fn is_headless(name: &str) -> bool {
    name.strip_prefix("HEADLESS-").is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// Never configure or unplug a pre-existing extension, even if the
/// compositor returns outputs in a different order after creation.
fn new_headless(before: &[Monitor], after: Vec<Monitor>) -> anyhow::Result<String> {
    let mut new = after.into_iter().map(|m| m.name).filter(|n| is_headless(n) && !before.iter().any(|m| &m.name == n));
    let name = new.next().context("Sway created no headless output")?;
    anyhow::ensure!(new.next().is_none(), "multiple headless outputs appeared together, cannot identify Yuxta's output");
    Ok(name)
}

/// `swaymsg -t get_outputs` as [`Monitor`]s: position from `rect`, size in
/// pixels of the mode. Disabled outputs are left out.
pub fn parse_outputs(json: &str) -> anyhow::Result<Vec<Monitor>> {
    parse_geometry(json, "current_mode")
}

fn parse_geometry(json: &str, size_field: &str) -> anyhow::Result<Vec<Monitor>> {
    let list: Vec<serde_json::Value> = serde_json::from_str(json).context("reading swaymsg's output list")?;
    list.iter()
        .filter(|o| o["active"].as_bool().unwrap_or(true))
        .map(|o| {
            let int = |v: &serde_json::Value, k: &str| v[k].as_i64().with_context(|| format!("output without {k}"));
            let mode = &o[size_field];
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
    fn builds_sway_commands() {
        assert_eq!(ipc_command(&Operation::Transform("DP-1".into(), 5)).unwrap(), ["output DP-1 transform flipped-90"]);
        assert_eq!(ipc_command(&Operation::Workspace("DP-2".into(), "2".into())).unwrap(), ["workspace 2; move workspace to output DP-2"]);
        assert!(ipc_command(&Operation::Transform("DP-1".into(), 8)).is_err());
    }

    #[test]
    fn second_output_is_distinct_from_existing_headless_monitors() {
        let first = m("HEADLESS-3", 0, 0, 800, 600);
        let second = m("HEADLESS-4", 800, 0, 800, 600);
        let before = std::slice::from_ref(&first);
        assert_eq!(new_headless(before, vec![first.clone(), second.clone()]).unwrap(), second.name);
        assert!(new_headless(before, vec![first.clone()]).is_err());
        assert!(new_headless(&[], vec![first, second]).is_err());
        assert!(!is_headless("DP-1"));
    }

    #[test]
    fn outputs_are_read_and_inactive_ones_skipped() {
        let json = r#"[
            {"name":"eDP-1","active":true,"rect":{"x":0,"y":0,"width":1280,"height":800},"current_mode":{"width":2560,"height":1600,"refresh":60000}},
            {"name":"HDMI-A-1","active":false,"rect":{"x":0,"y":0,"width":0,"height":0},"current_mode":{}},
            {"name":"HEADLESS-1","active":true,"rect":{"x":1280,"y":0,"width":2000,"height":1200},"current_mode":{"width":2000,"height":1200,"refresh":60000}}
        ]"#;
        assert_eq!(parse_outputs(json).unwrap(), vec![m("eDP-1", 0, 0, 2560, 1600), m("HEADLESS-1", 1280, 0, 2000, 1200)]);
        let layout = parse_geometry(json, "rect").unwrap();
        assert_eq!(yuxta_core::position("auto-down", 800, 600, &layout), (0, 1200));
        assert!(parse_outputs(r#"[{"name":"X","active":true}]"#).is_err());
    }
}

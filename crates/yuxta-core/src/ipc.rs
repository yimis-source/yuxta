//! Local compositor controls. Never expose native commands over the device protocol.

use crate::Monitor;
use anyhow::{Context as _, bail, ensure};

/// With no explicit selection, prefer a physical connector. In nested sessions
/// only virtual outputs may exist, and can still be selected by name.
pub fn select(monitors: Vec<Monitor>, output: Option<&str>) -> anyhow::Result<Monitor> {
    let active = |m: &&Monitor| m.width > 0 && m.height > 0;
    if let Some(name) = output {
        return monitors.iter().filter(active).find(|m| m.name == name).cloned().with_context(|| {
            format!("no active output named {name}; available: {}", monitors.iter().filter(active).map(|m| m.name.as_str()).collect::<Vec<_>>().join(", "))
        });
    }
    monitors
        .iter()
        .filter(active)
        .find(|m| !["HEADLESS-", "Virtual-", "Virtual_", "VIRTUAL-", "YUXTA"].iter().any(|prefix| m.name.starts_with(prefix)))
        .cloned()
        .context("no physical output found; specify the active output by name")
}

#[derive(Debug, Clone, PartialEq)]
pub enum Operation {
    MoveWindow(String),
    Workspace(String, String),
    Scale(String, f64),
    Transform(String, u8),
    /// Backend-specific arguments, passed without a shell.
    Native(Vec<String>),
}

impl Operation {
    pub fn parse(args: &[String]) -> anyhow::Result<Self> {
        let op = match args {
            [cmd, output] if cmd == "move-window" => Self::MoveWindow(output.clone()),
            [cmd, output, name] if cmd == "workspace" => Self::Workspace(output.clone(), name.clone()),
            [cmd, output, factor] if cmd == "scale" => Self::Scale(output.clone(), factor.parse().context("expected a scale factor")?),
            [cmd, output, number] if cmd == "transform" => Self::Transform(output.clone(), number.parse().context("expected a transform number (0..7)")?),
            [cmd, args @ ..] if cmd == "native" => Self::Native(args.to_vec()),
            _ => bail!("expected move-window OUTPUT, workspace OUTPUT NAME, scale OUTPUT FACTOR, transform OUTPUT N or native ARGS..."),
        };
        op.validate()?;
        Ok(op)
    }

    /// Typed operations interpolate identifiers into Lua, JS, or a compositor
    /// command. Reject delimiters even for callers constructing variants directly.
    pub fn validate(&self) -> anyhow::Result<()> {
        let identifier = |s: &str| {
            ensure!(
                !s.is_empty() && !s.starts_with('-') && s.bytes().all(|b| b.is_ascii_alphanumeric() || b".-_:".contains(&b)),
                "invalid IPC identifier {s:?}"
            );
            Ok(())
        };
        match self {
            Self::MoveWindow(output) => identifier(output),
            Self::Workspace(output, name) => {
                identifier(output)?;
                identifier(name)
            }
            Self::Scale(output, factor) => {
                ensure!(factor.is_finite() && *factor > 0.0, "expected a positive scale");
                identifier(output)
            }
            Self::Transform(output, number) => {
                ensure!(*number < 8, "transform must be 0..7");
                identifier(output)
            }
            Self::Native(args) => {
                ensure!(!args.is_empty(), "native requires compositor arguments");
                Ok(())
            }
        }
    }
}

/// Forward a one-shot call to a compositor's well-known session bus name.
/// Operations that rely on a long-lived connection need a backend proxy.
pub fn dbus_call(destination: &str, args: &[String]) -> anyhow::Result<String> {
    let [path, method, rest @ ..] = args else { bail!("expected OBJECT_PATH INTERFACE.METHOD [ARGS...]") };
    let output = std::process::Command::new("gdbus")
        .args(["call", "--session", "--dest", destination, "--object-path", path, "--method", method, "--"])
        .args(rest)
        .output()
        .context("running gdbus")?;
    ensure!(output.status.success(), "gdbus: {}", String::from_utf8_lossy(&output.stderr).trim());
    Ok(String::from_utf8_lossy(&output.stdout).trim().into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_skips_disabled_and_known_virtual_outputs() {
        let monitors =
            [("YUXTA", 100), ("DP-3", 0), ("DP-4", 2560)].map(|(name, width)| Monitor { name: name.into(), x: -100, y: 0, width, height: 1080 }).to_vec();
        assert_eq!(select(monitors.clone(), None).unwrap().name, "DP-4");
        assert_eq!(select(monitors.clone(), Some("DP-4")).unwrap().x, -100);
        assert!(select(monitors.clone(), Some("DP-3")).is_err());
        assert!(select(monitors, Some("DP-5")).is_err());
    }

    #[test]
    fn typed_commands_do_not_accept_command_fragments() {
        assert!(Operation::MoveWindow("DP-1;exit".into()).validate().is_err());
        assert!(Operation::Workspace("DP-1".into(), "a\"".into()).validate().is_err());
        assert!(Operation::Scale("DP-1".into(), f64::NAN).validate().is_err());
        assert!(Operation::Transform("DP-1".into(), 8).validate().is_err());
        assert_eq!(
            Operation::parse(&["workspace".into(), "DP-1".into(), "name:code".into()]).unwrap(),
            Operation::Workspace("DP-1".into(), "name:code".into())
        );
    }
}

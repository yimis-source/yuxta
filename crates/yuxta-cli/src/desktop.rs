//! Which desktop yuxta runs in, told by the variables each one sets, and the
//! backend that makes the virtual monitor there.

use anyhow::bail;
use yuxta_core::DisplayBackend;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Desktop {
    Hyprland,
    Sway,
    Kde,
    Gnome,
    X11,
}

impl Desktop {
    /// Check before provisioning, including when the GUI overrides a
    /// pending first-device profile. Avoid creating an unremovable sibling.
    pub fn check_switch(self, target: &str) -> anyhow::Result<()> {
        if self == Self::Sway {
            if target == "extend2"
                && let Ok(version) = yuxta_sway::version()
            {
                let mut parts = version.split('.');
                if parts.next() == Some("1") && parts.next().and_then(|v| v.parse::<u32>().ok()).is_some_and(|v| v < 8) {
                    bail!("Sway {version} cannot reliably remove headless outputs. Extend 2 requires Sway 1.8+.");
                }
            }
            return Ok(());
        }
        if self == Self::Hyprland || (self == Self::Kde && target == "extend2") {
            return Ok(());
        }
        if target == "extend2" {
            bail!("{} supports one Yuxta output only. Extend 2 requires Hyprland, KDE Plasma or Sway 1.8+.", self.name());
        }
        let start = if target == "mirror" { "Mirror" } else { "Default mode" };
        let reason = if self == Self::X11 { "Capture uses a fixed screen rectangle" } else { "Capture and input share a single desktop session" };
        bail!("{reason} on {}. Stop this session, select {start} and start again to switch sources.", self.name())
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Hyprland => "Hyprland",
            Self::Sway => "Sway",
            Self::Kde => "KDE Plasma",
            Self::Gnome => "GNOME",
            Self::X11 => "X11 (experimental)",
        }
    }
}

/// The desktop this process runs in, if yuxta supports it. The compositor's
/// own socket variables come first: they are exact, while
/// `XDG_CURRENT_DESKTOP` can be inherited from elsewhere.
pub fn detect() -> Option<Desktop> {
    // An X11 session of KDE or GNOME also names its desktop: the session type comes first.
    if std::env::var("XDG_SESSION_TYPE").is_ok_and(|t| t == "x11") {
        Some(Desktop::X11)
    } else if yuxta_hyprland::in_session() {
        Some(Desktop::Hyprland)
    } else if yuxta_sway::in_session() {
        Some(Desktop::Sway)
    } else if yuxta_kde::in_session() {
        Some(Desktop::Kde)
    } else if yuxta_gnome::in_session() {
        Some(Desktop::Gnome)
    } else if yuxta_x11::in_session() {
        Some(Desktop::X11)
    } else {
        None
    }
}

pub const SUPPORTED: &str = "Hyprland, Sway, KDE Plasma or GNOME on Wayland, or X11 (experimental)";

/// The backend for the desktop yuxta runs in.
pub fn connect() -> anyhow::Result<Box<dyn DisplayBackend>> {
    Ok(match detect() {
        Some(Desktop::Hyprland) => Box::new(yuxta_hyprland::Hyprland::connect()?),
        Some(Desktop::Sway) => Box::new(yuxta_sway::Sway::connect()?),
        Some(Desktop::Kde) => Box::new(yuxta_kde::Kde::connect()?),
        Some(Desktop::Gnome) => Box::new(yuxta_gnome::Gnome::connect()?),
        Some(Desktop::X11) => Box::new(yuxta_x11::X11::connect()?),
        None => bail!("no supported desktop found; start yuxta from a terminal inside {SUPPORTED}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinguish_restart_from_unavailable_dual_mode() {
        for desktop in [Desktop::Gnome, Desktop::X11] {
            assert!(desktop.check_switch("mirror").unwrap_err().to_string().contains("Stop this session"));
            assert!(desktop.check_switch("extend2").unwrap_err().to_string().contains("one Yuxta output"));
        }
        assert!(Desktop::Hyprland.check_switch("extend2").is_ok());
        assert!(Desktop::Kde.check_switch("extend2").is_ok());
        assert!(Desktop::Kde.check_switch("extend").unwrap_err().to_string().contains("Stop this session"));
    }
}

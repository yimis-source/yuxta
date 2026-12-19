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

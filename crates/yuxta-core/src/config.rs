//! `~/.config/yuxta/config.toml`: every key optional, flags win over it.

use std::path::PathBuf;

use anyhow::Context as _;
use serde::Deserialize;

use crate::MonitorSpec;
use crate::automation::{Hooks, Profile};

/// Name the virtual monitor gets unless configured.
pub const DEFAULT_MONITOR: &str = "YUXTA";
/// Port the web server listens on unless configured.
pub const DEFAULT_PORT: u16 = 7420;
/// Seconds without a device before `yuxta up` stops by itself, once one
/// has connected; 0 never stops.
pub const DEFAULT_DISCONNECT_TIMEOUT_S: u32 = 300;
/// Video bitrate unless configured: enough for 2000x1200 text at 60 fps.
pub const DEFAULT_BITRATE_KBPS: u32 = 20_000;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub monitor_name: String,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    pub position: String,
    pub bitrate_kbps: u32,
    pub port: u16,
    pub max_devices: usize,
    pub profiles: Vec<Profile>,
    pub hooks: Hooks,
    pub audio: bool,
    pub discovery: bool,
    pub disconnect_timeout_s: u32,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            monitor_name: DEFAULT_MONITOR.to_string(),
            width: 2000,
            height: 1200,
            refresh_hz: 60,
            position: "auto-right".to_string(),
            bitrate_kbps: DEFAULT_BITRATE_KBPS,
            port: DEFAULT_PORT,
            max_devices: 1,
            profiles: Vec::new(),
            hooks: Hooks::default(),
            audio: false,
            discovery: false,
            disconnect_timeout_s: DEFAULT_DISCONNECT_TIMEOUT_S,
        }
    }
}

impl Config {
    /// `$XDG_CONFIG_HOME/yuxta/config.toml`, else under `~/.config`.
    pub fn path() -> Option<PathBuf> {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
        Some(base.join("yuxta").join("config.toml"))
    }

    /// The config file, or the defaults when there is none.
    pub fn load() -> anyhow::Result<Self> {
        let Some(path) = Self::path() else { return Ok(Self::default()) };
        match std::fs::read_to_string(&path) {
            Ok(text) => Self::parse(&text).with_context(|| format!("reading {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    pub fn parse(text: &str) -> anyhow::Result<Self> {
        let config: Self = toml::from_str(text)?;
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.monitor_name.is_empty() && self.monitor_name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
            "monitor_name may only use letters, digits, '-' and '_'"
        );
        anyhow::ensure!((320..=7680).contains(&self.width) && (240..=4320).contains(&self.height), "resolution must be between 320x240 and 7680x4320");
        anyhow::ensure!((1..=240).contains(&self.refresh_hz), "refresh_hz must be between 1 and 240");
        anyhow::ensure!((500..=200_000).contains(&self.bitrate_kbps), "bitrate_kbps must be between 500 and 200000");
        anyhow::ensure!(
            !self.position.is_empty() && self.position.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'),
            "position must be one word, such as auto-right or 1920x0"
        );
        anyhow::ensure!((1..=64).contains(&self.max_devices), "max_devices must be between 1 and 64");
        for p in &self.profiles {
            p.apply(self).validate().with_context(|| format!("invalid profile {:?}", p.name))?;
        }
        Ok(())
    }

    pub fn monitor(&self) -> MonitorSpec {
        MonitorSpec { name: self.monitor_name.clone(), width: self.width, height: self.height, refresh_hz: self.refresh_hz, position: self.position.clone() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_file_gives_defaults_and_keys_override_them() {
        assert_eq!(Config::parse("").unwrap(), Config::default());
        let c = Config::parse("width = 1280\nheight = 800\nport = 9000").unwrap();
        assert_eq!((c.width, c.height, c.port, c.refresh_hz), (1280, 800, 9000, 60));
    }

    #[test]
    fn bad_values_are_refused() {
        assert!(Config::parse("colour = 1").is_err(), "unknown key");
        assert!(Config::parse("width = 10").is_err());
        assert!(Config::parse("monitor_name = \"A,B\"").is_err(), "would break the hyprctl rule");
        assert!(Config::parse("position = \"auto-right,1\"").is_err());
        assert!(Config::parse("position = \"a\\\" })\"").is_err(), "would break out of the Lua string");
    }
}

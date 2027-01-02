//! Profiles select initial settings and preferred viewer routes. Only trusted local config supplies commands.
use crate::Config;
use serde::Deserialize;
use std::process::Command;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    #[default]
    Extend,
    Mirror,
}

impl Mode {
    pub fn name(self) -> &'static str {
        match self {
            Self::Extend => "extend",
            Self::Mirror => "mirror",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Encoder {
    #[default]
    Auto,
    Vaapi,
    X264,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Profile {
    pub name: String,
    pub device: String,
    pub mode: Mode,
    /// A mirror connector name or the preferred extension ("1" or "2").
    pub output: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub refresh_hz: Option<u32>,
    pub position: Option<String>,
    pub bitrate_kbps: Option<u32>,
    pub encoder: Encoder,
}

impl Profile {
    pub fn apply(&self, config: &Config) -> Config {
        let mut c = config.clone();
        c.profiles.clear();
        c.width = self.width.unwrap_or(c.width);
        c.height = self.height.unwrap_or(c.height);
        c.refresh_hz = self.refresh_hz.unwrap_or(c.refresh_hz);
        c.bitrate_kbps = self.bitrate_kbps.unwrap_or(c.bitrate_kbps);
        if let Some(position) = &self.position {
            c.position.clone_from(position);
        }
        c
    }
}

impl Config {
    pub fn profile(&self, device: &str) -> Profile {
        let device = device.to_lowercase();
        self.profiles.iter().find(|p| device.contains(&p.device.to_lowercase())).cloned().unwrap_or_default()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Hooks {
    pub on_device_connect: Vec<String>,
    pub on_device_disconnect: Vec<String>,
    pub on_session_up: Vec<String>,
    pub on_session_down: Vec<String>,
    pub on_error: Vec<String>,
    pub on_idle: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct Context {
    pub device: String,
    pub id: u64,
    pub mode: Mode,
    pub monitor: String,
    pub profile: String,
    pub width: u32,
    pub height: u32,
    pub error: String,
}

#[derive(Clone, Copy, Debug)]
pub enum Event {
    DeviceConnect,
    DeviceDisconnect,
    SessionUp,
    SessionDown,
    Error,
    Idle,
}

impl Context {
    fn command(&self, event: &str, script: &str) -> Command {
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", script])
            .stdin(std::process::Stdio::null())
            .env("YUXTA_EVENT", event)
            .env("YUXTA_DEVICE", &self.device)
            .env("YUXTA_DEVICE_ID", self.id.to_string())
            .env("YUXTA_MODE", self.mode.name())
            .env("YUXTA_MONITOR", &self.monitor)
            .env("YUXTA_PROFILE", &self.profile)
            .env("YUXTA_WIDTH", self.width.to_string())
            .env("YUXTA_HEIGHT", self.height.to_string())
            .env("YUXTA_RESOLUTION", format!("{}x{}", self.width, self.height))
            .env("YUXTA_ERROR", &self.error);
        command
    }
}

/// Commands run in event order on one worker, separate from capture and input.
pub struct Runner {
    tx: Option<std::sync::mpsc::SyncSender<(Event, Context)>>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl Runner {
    pub fn new(hooks: Hooks) -> anyhow::Result<Self> {
        let (tx, rx) = std::sync::mpsc::sync_channel::<(Event, Context)>(128);
        let worker = std::thread::Builder::new().name("yuxta-hooks".into()).spawn(move || {
            for (event, context) in rx {
                let (name, scripts) = match event {
                    Event::DeviceConnect => ("device_connect", &hooks.on_device_connect),
                    Event::DeviceDisconnect => ("device_disconnect", &hooks.on_device_disconnect),
                    Event::SessionUp => ("session_up", &hooks.on_session_up),
                    Event::SessionDown => ("session_down", &hooks.on_session_down),
                    Event::Error => ("error", &hooks.on_error),
                    Event::Idle => ("idle", &hooks.on_idle),
                };
                for script in scripts {
                    match context.command(name, script).status() {
                        Ok(status) if status.success() => {}
                        Ok(status) => eprintln!("yuxta: {name} hook exited with {status}"),
                        Err(e) => eprintln!("yuxta: {name} hook failed: {e}"),
                    }
                }
            }
        })?;
        Ok(Self { tx: Some(tx), worker: Some(worker) })
    }

    pub fn emit(&self, event: Event, context: &Context) {
        if let Some(tx) = &self.tx
            && tx.try_send((event, context.clone())).is_err()
        {
            eprintln!("yuxta: hook queue full or closed, skipping {event:?}");
        }
    }
}

impl Drop for Runner {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(worker) = self.worker.take() {
            let start = Instant::now();
            while !worker.is_finished() && start.elapsed() < Duration::from_secs(3) {
                std::thread::sleep(Duration::from_millis(10));
            }
            if worker.is_finished() {
                let _ = worker.join();
            }
        }
    }
}

#[derive(Default)]
pub struct IdleTimer(Option<Instant>);
impl IdleTimer {
    pub fn update(&mut self, now: Instant, empty: bool, seconds: u32) {
        self.0 = if empty && seconds > 0 { now.checked_add(Duration::from_secs(seconds.into())) } else { None };
    }
    pub fn expired(&self, now: Instant) -> bool {
        self.0.is_some_and(|deadline| now >= deadline)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ordered_profiles_inherit_and_validate() {
        let c = Config::parse(
            r#"
            height=888
            [[profiles]]
            device="pad"
            width=1234
            mode="mirror"
            [[profiles]]
            device="ipad"
            width=800
        "#,
        )
        .unwrap();
        let p = c.profile("My iPad");
        assert_eq!(p.mode, Mode::Mirror);
        let applied = p.apply(&c);
        assert_eq!((applied.width, applied.height), (1234, 888));
        assert_eq!(c.profile("phone"), Profile::default());
        assert!(Config::parse("[[profiles]]\nwidth=1").is_err());
        assert!(Config::parse("max_devices=0").is_err());
    }
    #[test]
    fn hook_expansion_is_literal() {
        let c = Context { device: "$(echo bad) ' \"".into(), mode: Mode::Mirror, width: 640, height: 480, ..Default::default() };
        let out = c.command("device_connect", r#"printf '%s' "$YUXTA_DEVICE/$YUXTA_MODE/$YUXTA_RESOLUTION/$YUXTA_EVENT""#).output().unwrap();
        assert_eq!(String::from_utf8(out.stdout).unwrap(), format!("{}/mirror/640x480/device_connect", c.device));
    }
    #[test]
    fn idle_is_cancelled_by_reconnect() {
        let mut timer = IdleTimer::default();
        let now = Instant::now();
        let later = now + Duration::from_secs(3);
        timer.update(now, true, 3);
        assert!(!timer.expired(now));
        assert!(timer.expired(later));
        timer.update(now, false, 3);
        assert!(!timer.expired(later));
        timer.update(now, true, 0);
        assert!(!timer.expired(later));
    }
}

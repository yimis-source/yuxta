//! Optional session resources. Stop subprocesses and release our reverse mapping on exit.
use anyhow::{Context as _, ensure};
use std::io::Read as _;
use std::process::{Child, Command, Stdio};
use yuxta_core::{MediaSink, Transport};
use yuxta_transport::Server;

pub struct Service(Child);
impl Service {
    pub fn status(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        self.0.try_wait()
    }
}
impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

pub fn advertise(port: u16) -> anyhow::Result<Service> {
    let name = format!("Yuxta ({})", std::fs::read_to_string("/etc/hostname").unwrap_or_default().trim());
    let child = Command::new("avahi-publish-service")
        .args([&name, "_yuxta._tcp", &port.to_string(), "v=1", "tls=1"])
        .spawn()
        .context("install avahi-utils and start avahi-daemon for discovery")?;
    Ok(Service(child))
}

pub fn audio(server: Server) -> anyhow::Result<Service> {
    let mut process = Service(
        Command::new("parec")
            .args(["--device=@DEFAULT_MONITOR@", "--raw", "--format=s16le", "--rate=48000", "--channels=2", "--latency-msec=10"])
            .stdout(Stdio::piped())
            .spawn()
            .context("install pulseaudio-utils and start PulseAudio or pipewire-pulse for audio")?,
    );
    let mut stream = process.0.stdout.take().context("opening audio pipe")?;
    std::thread::Builder::new().name("yuxta-audio".into()).spawn(move || {
        let mut pcm = [0; yuxta_core::protocol::PCM_BYTES];
        while stream.read_exact(&mut pcm).is_ok() {
            if server.has_client() {
                server.send_audio(yuxta_core::now_us(), &pcm);
            }
        }
    })?;
    Ok(process)
}

fn device(list: &str) -> anyhow::Result<&str> {
    let mut devices = list.lines().filter_map(|line| line.split_once('\t'));
    let (serial, state) =
        devices.next().context("no Android device: connect a USB data cable, enable Developer options and USB debugging, then check adb devices")?;
    ensure!(devices.next().is_none(), "multiple Android devices: connect just one and check adb devices");
    ensure!(state.trim() == "device", "adb reports {state}: unlock the device, accept the USB debugging prompt and check adb devices");
    Ok(serial)
}

pub struct Reverse {
    serial: String,
    socket: String,
}
impl Reverse {
    pub fn open(port: u16) -> anyhow::Result<Self> {
        let list = Command::new("adb").arg("devices").output().context("install Android SDK platform-tools (adb) for --usb")?;
        ensure!(list.status.success(), "adb devices: {}", String::from_utf8_lossy(&list.stderr));
        let serial = device(std::str::from_utf8(&list.stdout)?)?.to_owned();
        let socket = format!("tcp:{port}");
        let output = Command::new("adb").args(["-s", &serial, "reverse", "--no-rebind", &socket, &socket]).output()?;
        ensure!(output.status.success(), "adb reverse failed: {}. Check adb reverse --list or choose another --port", String::from_utf8_lossy(&output.stderr));
        Ok(Self { serial, socket })
    }
}

impl Drop for Reverse {
    fn drop(&mut self) {
        let _ = Command::new("adb").args(["-s", &self.serial, "reverse", "--remove", &self.socket]).status();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn requires_exactly_one_authorized_device() {
        assert!(device("List of devices attached\n\n").is_err());
        assert!(device("xx\tunauthorized\n").is_err());
        assert!(device("xx\tdevice\nyy\tdevice").is_err());
        assert_eq!(device("List of devices attached\nxx\tdevice\n\n").unwrap(), "xx");
    }
}

//! `yuxta doctor`: every check says what it found and, when it fails, how to
//! fix it. Nothing here changes the system.

use std::net::{IpAddr, Ipv4Addr, TcpListener, UdpSocket};
use std::path::PathBuf;
use std::process::{Command, ExitCode};

use yuxta_core::Config;
use yuxta_hyprland::ConfigApi;

use crate::desktop::Desktop;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Status {
    Ok,
    Warn,
    Fail,
}

struct Check {
    name: &'static str,
    status: Status,
    found: String,
    fix: Option<String>,
}

fn ok(name: &'static str, found: impl Into<String>) -> Check {
    Check { name, status: Status::Ok, found: found.into(), fix: None }
}

fn warn(name: &'static str, found: impl Into<String>, fix: impl Into<String>) -> Check {
    Check { name, status: Status::Warn, found: found.into(), fix: Some(fix.into()) }
}

fn fail(name: &'static str, found: impl Into<String>, fix: impl Into<String>) -> Check {
    Check { name, status: Status::Fail, found: found.into(), fix: Some(fix.into()) }
}

pub fn run() -> ExitCode {
    let config = match Config::load() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("yuxta: {e:#}");
            return ExitCode::FAILURE;
        }
    };
    let desktop = crate::desktop::detect();
    let checks = [desktop_checks(desktop), wayland(desktop), vaapi(), firewall(config.port, local_address()), port(config.port), lan_address()];
    let checks: Vec<Check> = checks.into_iter().flatten().collect();
    let width = checks.iter().map(|c| c.name.len()).max().unwrap_or(0);
    for c in &checks {
        let tag = match c.status {
            Status::Ok => "ok  ",
            Status::Warn => "warn",
            Status::Fail => "FAIL",
        };
        println!("[{tag}] {:width$}  {}", c.name, c.found);
        if let Some(fix) = &c.fix {
            println!("       {:width$}  fix: {fix}", "");
        }
    }
    let failed = checks.iter().filter(|c| c.status == Status::Fail).count();
    let warned = checks.iter().filter(|c| c.status == Status::Warn).count();
    println!();
    match (failed, warned) {
        (0, 0) => println!("Everything yuxta needs is in place."),
        (0, w) => println!("Ready, with {w} warning(s)."),
        (f, _) => println!("{f} check(s) failed: fix them before `yuxta up`."),
    }
    if failed == 0 { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}

fn desktop_checks(desktop: Option<Desktop>) -> Vec<Check> {
    match desktop {
        Some(Desktop::Hyprland) => hyprland(),
        Some(Desktop::Sway) => vec![match yuxta_sway::version() {
            Ok(v) => ok("Sway", v),
            Err(e) => fail("Sway", format!("{e:#}"), "check that swaymsg works: `swaymsg -t get_version`"),
        }],
        Some(d @ (Desktop::Kde | Desktop::Gnome)) => vec![ok("Desktop", d.name()), pipewire()],
        Some(Desktop::X11) => vec![x11()],
        None => vec![fail("Desktop", "no supported desktop found", format!("start yuxta from a terminal inside {}", crate::desktop::SUPPORTED))],
    }
}

/// X11 needs a video output with nothing plugged in, switched on by xrandr.
fn x11() -> Check {
    match yuxta_x11::xrandr(&["--query"]).map(|t| yuxta_x11::parse_query(&t)) {
        Err(e) => fail("X11 (experimental)", format!("{e:#}"), "install xrandr: `sudo pacman -S xorg-xrandr`"),
        Ok(outputs) => match outputs.iter().find(|o| !o.connected && o.geometry.is_none()) {
            Some(free) => warn(
                "X11 (experimental)",
                format!("free output {} for the virtual monitor", free.name),
                "if `yuxta up` cannot switch it on, the graphics driver does not allow it (amdgpu and intel do; modesetting and NVIDIA usually not)",
            ),
            None => fail(
                "X11 (experimental)",
                "every video output is in use",
                "X11 cannot make a monitor out of nothing; unplug a monitor, or use a Wayland session",
            ),
        },
    }
}

/// KDE Plasma and GNOME hand frames out through PipeWire.
fn pipewire() -> Check {
    let socket = std::env::var_os("XDG_RUNTIME_DIR").map(|d| PathBuf::from(d).join("pipewire-0"));
    if socket.is_some_and(|s| s.exists()) {
        ok("PipeWire", "running")
    } else {
        fail("PipeWire", "not running", "start it: `systemctl --user enable --now pipewire`")
    }
}

fn hyprland() -> Vec<Check> {
    let version = match yuxta_hyprland::version() {
        Ok(v) => v,
        Err(e) => return vec![fail("Hyprland", format!("{e:#}"), "check that hyprctl works: `hyprctl version`")],
    };
    let api = match yuxta_hyprland::config_api() {
        Ok(ConfigApi::Lua) => ok("Hyprland config", "Lua (monitor rules through `hyprctl eval`)"),
        Ok(ConfigApi::Keyword) => ok("Hyprland config", "classic (monitor rules through `hyprctl keyword`)"),
        Err(e) => fail("Hyprland config", format!("{e:#}"), "check that hyprctl works: `hyprctl version`"),
    };
    let headless = match yuxta_hyprland::major_minor(&version) {
        Some(v) if v >= TESTED_HYPRLAND => ok("Hyprland", version),
        Some(_) => warn(
            "Hyprland",
            format!("{version} is older than {}.{}, the oldest version yuxta is tested on", TESTED_HYPRLAND.0, TESTED_HYPRLAND.1),
            "update Hyprland if `yuxta up` fails: `sudo pacman -Syu hyprland`",
        ),
        None => warn("Hyprland", format!("unrecognised version {version}"), "yuxta will try anyway; report it if `yuxta up` fails"),
    };
    vec![headless, api]
}

/// Oldest Hyprland yuxta has been tested on; older ones may work.
const TESTED_HYPRLAND: (u32, u32) = (0, 57);

/// What yuxta asks of a wlroots-style compositor: capture of one output and
/// a pointer tied to one output.
const PROTOCOLS: [(&str, &str, &str); 2] = [
    ("Screen capture", "zwlr_screencopy_manager_v1", "it captures the virtual monitor"),
    ("Virtual pointer", "zwlr_virtual_pointer_manager_v1", "it drives touch on the virtual monitor"),
];

/// What yuxta asks of KWin: the virtual monitor with its stream, and input.
/// KWin hides both from programs without a desktop file that lists them.
const KWIN_PROTOCOLS: [(&str, &str, &str); 2] = [
    ("Virtual monitor", "zkde_screencast_unstable_v1", "it makes and streams the virtual monitor"),
    ("Touch input", "org_kde_kwin_fake_input", "it drives touch on the virtual monitor"),
];

struct Registry;

impl wayland_client::Dispatch<wayland_client::protocol::wl_registry::WlRegistry, wayland_client::globals::GlobalListContents> for Registry {
    fn event(
        _: &mut Self,
        _: &wayland_client::protocol::wl_registry::WlRegistry,
        _: wayland_client::protocol::wl_registry::Event,
        _: &wayland_client::globals::GlobalListContents,
        _: &wayland_client::Connection,
        _: &wayland_client::QueueHandle<Self>,
    ) {
    }
}

fn wayland(desktop: Option<Desktop>) -> Vec<Check> {
    let (protocols, fix) = match desktop {
        Some(Desktop::Kde) => (&KWIN_PROTOCOLS, "run `yuxta up` once so it writes its desktop file, then log out and back in"),
        Some(Desktop::Gnome | Desktop::X11) => return Vec::new(),
        Some(d) => (&PROTOCOLS, if d == Desktop::Sway { "update Sway" } else { "update Hyprland" }),
        None => (&PROTOCOLS, "use a supported desktop"),
    };
    let globals = wayland_client::Connection::connect_to_env()
        .map_err(anyhow::Error::from)
        .and_then(|c| Ok(wayland_client::globals::registry_queue_init::<Registry>(&c)?.0.contents().clone_list()));
    let globals = match globals {
        Ok(g) => g,
        Err(e) => return vec![fail("Wayland", format!("cannot connect ({e})"), "run yuxta inside your Wayland session")],
    };
    protocols
        .iter()
        .map(|(name, interface, why)| match globals.iter().find(|g| g.interface == *interface) {
            Some(g) => ok(name, format!("{interface} version {}", g.version)),
            None => fail(name, format!("the compositor does not offer {interface}"), format!("yuxta needs it, {why}: {fix}")),
        })
        .collect()
}

fn vaapi() -> Vec<Check> {
    let nodes: Vec<PathBuf> = std::fs::read_dir("/dev/dri")
        .map(|d| d.flatten().map(|e| e.path()).filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("renderD"))).collect())
        .unwrap_or_default();
    let Some(node) = nodes.iter().find(|p| std::fs::OpenOptions::new().read(true).write(true).open(p).is_ok()) else {
        return vec![fail(
            "GPU render node",
            "no usable /dev/dri/renderD* device",
            "check your GPU driver; your user must be able to open /dev/dri/renderD128",
        )];
    };
    let render = ok("GPU render node", node.display().to_string());
    let encode = match Command::new("vainfo").args(["--display", "drm", "--device"]).arg(node).output() {
        Err(_) => warn("VA-API H.264 encoding", "vainfo not installed, cannot check", "install it to check: `sudo pacman -S libva-utils`"),
        Ok(out) => {
            let text = String::from_utf8_lossy(&out.stdout);
            let driver = text.lines().find_map(|l| l.split_once("Driver version:").map(|(_, d)| d.trim().to_string())).unwrap_or_default();
            if h264_encode(&text) {
                ok("VA-API H.264 encoding", if driver.is_empty() { "supported".to_string() } else { format!("supported ({driver})") })
            } else {
                warn(
                    "VA-API H.264 encoding",
                    "the GPU driver offers no H.264 encoder",
                    "install the VA-API driver for your GPU (AMD and Intel: `sudo pacman -S libva-mesa-driver` or `intel-media-driver`); yuxta falls back to software encoding",
                )
            }
        }
    };
    vec![render, encode]
}

/// Whether `vainfo` lists an H.264 profile with an encode entry point.
fn h264_encode(vainfo: &str) -> bool {
    vainfo.lines().any(|l| l.contains("VAProfileH264") && (l.contains("VAEntrypointEncSlice") || l.contains("VAEntrypointEncSliceLP")))
}

fn firewall(port: u16, lan: Option<IpAddr>) -> Vec<Check> {
    let from = match lan {
        Some(IpAddr::V4(ip)) => {
            let [a, b, c, _] = ip.octets();
            format!("{a}.{b}.{c}.0/24")
        }
        _ => "192.168.0.0/16".to_string(),
    };
    let active: Vec<&str> = ["firewalld", "ufw", "nftables", "iptables"]
        .into_iter()
        .filter(|unit| Command::new("systemctl").args(["is-active", "--quiet", unit]).status().is_ok_and(|s| s.success()))
        .collect();
    vec![match active.first() {
        None => ok("Firewall", "no active firewall service"),
        Some(&"firewalld") => warn("Firewall", "firewalld is active", format!("allow the port: `sudo firewall-cmd --add-port={port}/tcp`")),
        Some(&"ufw") => warn(
            "Firewall",
            "ufw is active; its rules need root to read, so whether the port is open is unknown",
            format!("if the device cannot connect, allow the port on your network only: `sudo ufw allow from {from} to any port {port} proto tcp`"),
        ),
        Some(unit) => warn("Firewall", format!("{unit} is active"), format!("make sure TCP port {port} is open to your local network")),
    }]
}

fn port(port: u16) -> Vec<Check> {
    vec![match TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)) {
        Ok(_) => ok("Port", format!("TCP {port} is free")),
        Err(e) => fail("Port", format!("TCP {port} is taken ({e})"), "set another one in ~/.config/yuxta/config.toml: `port = 7421`"),
    }]
}

/// The address the default route leaves from. Connecting a UDP socket only
/// picks a route: nothing is sent.
pub fn local_address() -> Option<IpAddr> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket.connect((Ipv4Addr::new(192, 0, 2, 1), 9)).ok()?;
    socket.local_addr().ok().map(|a| a.ip())
}

fn lan_address() -> Vec<Check> {
    vec![match local_address() {
        Some(IpAddr::V4(ip)) if ip.is_private() => ok("Local network address", ip.to_string()),
        Some(ip) => warn(
            "Local network address",
            format!("{ip} is not a private address"),
            "connect the PC and the tablet to the same home network; yuxta never listens on the internet",
        ),
        None => fail("Local network address", "no network route", "connect the PC to your local network"),
    }]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vainfo_h264_encoding_is_recognised() {
        let amd = "      VAProfileH264High               :\tVAEntrypointVLD\n      VAProfileH264High               :\tVAEntrypointEncSlice\n";
        assert!(h264_encode(amd));
        assert!(!h264_encode("      VAProfileH264High               :\tVAEntrypointVLD\n"), "decode only");
        assert!(!h264_encode("      VAProfileHEVCMain               :\tVAEntrypointEncSlice\n"), "HEVC only");
    }
}

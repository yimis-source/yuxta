mod control;
mod desktop;
mod doctor;
mod gui;
mod pipeline;
mod record;
mod services;
mod session;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand};
use yuxta_core::Config;

#[derive(Parser)]
#[command(name = "yuxta", version, about = "Your tablet, to one side: any device with a browser as an extended monitor")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Create the virtual monitor, start streaming in the background and show the URL and QR code
    Up {
        /// Stay in this terminal until Ctrl+C instead of running in the background
        #[arg(long)]
        foreground: bool,
        #[command(flatten)]
        args: UpArgs,
    },
    /// Duplicate an active output without changing the desktop layout
    Mirror {
        output: Option<String>,
        #[arg(long)]
        foreground: bool,
        #[command(flatten)]
        args: UpArgs,
    },
    /// Start a USB-only session using adb reverse
    Adb {
        #[arg(long)]
        foreground: bool,
        #[command(flatten)]
        args: UpArgs,
    },
    /// Local desktop controls: move-window, workspace, scale, transform, native
    Ipc {
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Stop streaming and remove the virtual monitor
    Down,
    /// Show the running session's address and QR code to connect a device
    Pair,
    /// Check the environment, dependencies, GPU, compositor and network
    Doctor,
    /// Show the active session, connected devices and latency
    Status,
    /// Open a control page in the browser: start, stop, QR code and checks, no terminal needed
    Gui,
    /// Development: record the virtual monitor into a raw H.264 file and print measurements
    #[command(hide = true)]
    Record {
        file: PathBuf,
        #[arg(long, default_value_t = 10)]
        seconds: u64,
        /// Use x264 instead of VA-API
        #[arg(long)]
        software: bool,
        /// Copy frames through memory even when they could stay on the GPU
        #[arg(long)]
        memory: bool,
        #[command(flatten)]
        monitor: UpArgs,
    },
}

/// Flags that override `~/.config/yuxta/config.toml` for one session.
#[derive(Args)]
struct UpArgs {
    /// Listen on loopback only and forward via adb reverse
    #[arg(long)]
    usb: bool,
    /// Number of simultaneous viewers
    #[arg(long)]
    max_devices: Option<usize>,
    /// Forward the default audio sink via parec
    #[arg(long)]
    audio: bool,
    /// Advertise the LAN session via Avahi
    #[arg(long)]
    discovery: bool,
    /// Name of the virtual monitor
    #[arg(long)]
    name: Option<String>,
    /// Width in pixels
    #[arg(long)]
    width: Option<u32>,
    /// Height in pixels
    #[arg(long)]
    height: Option<u32>,
    /// Refresh rate in Hz
    #[arg(long)]
    refresh: Option<u32>,
    /// Position next to your monitors: auto-right, auto-left, or XxY such as 1920x0
    #[arg(long)]
    position: Option<String>,
    /// Video bitrate in kbit/s
    #[arg(long)]
    bitrate: Option<u32>,
    /// Port of the web server
    #[arg(long)]
    port: Option<u16>,
    /// Stop after this many seconds without a device, once one has connected (0: never)
    #[arg(long)]
    disconnect_timeout: Option<u32>,
}

impl UpArgs {
    fn apply(self, mut c: Config) -> anyhow::Result<Config> {
        for profile in &mut c.profiles {
            profile.width = self.width.or(profile.width);
            profile.height = self.height.or(profile.height);
            profile.refresh_hz = self.refresh.or(profile.refresh_hz);
            profile.bitrate_kbps = self.bitrate.or(profile.bitrate_kbps);
            if self.position.is_some() {
                profile.position.clone_from(&self.position);
            }
        }
        c.max_devices = self.max_devices.unwrap_or(c.max_devices);
        c.audio |= self.audio;
        c.discovery |= self.discovery;
        c.monitor_name = self.name.unwrap_or(c.monitor_name);
        c.width = self.width.unwrap_or(c.width);
        c.height = self.height.unwrap_or(c.height);
        c.refresh_hz = self.refresh.unwrap_or(c.refresh_hz);
        c.position = self.position.unwrap_or(c.position);
        c.bitrate_kbps = self.bitrate.unwrap_or(c.bitrate_kbps);
        c.port = self.port.unwrap_or(c.port);
        c.disconnect_timeout_s = self.disconnect_timeout.unwrap_or(c.disconnect_timeout_s);
        c.validate()?;
        Ok(c)
    }
}

fn report(result: anyhow::Result<()>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("yuxta: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match cli.command {
        Command::Doctor => doctor::run(),
        Command::Up { foreground, args } => report(start(foreground, args, session::Start::Configured)),
        Command::Mirror { foreground, args, output } => report(start(foreground, args, session::Start::Mirror(output))),
        Command::Adb { foreground, mut args } => {
            args.usb = true;
            report(start(foreground, args, session::Start::Configured))
        }
        Command::Ipc { args } => report((|| {
            let op = yuxta_core::ipc::Operation::parse(&args)?;
            println!("{}", desktop::connect()?.ipc(&op)?);
            Ok(())
        })()),
        Command::Record { file, seconds, software, memory, monitor } => {
            report(Config::load().and_then(|c| monitor.apply(c)).and_then(|c| record::record(&c, &file, seconds, software, memory)))
        }
        Command::Down => report(Config::load().and_then(|c| session::down(&c))),
        Command::Pair => report(session::pair()),
        Command::Status => report(session::status()),
        Command::Gui => report(gui::run()),
    }
}

fn start(foreground: bool, args: UpArgs, start: session::Start) -> anyhow::Result<()> {
    let usb = args.usb;
    let config = args.apply(Config::load()?)?;
    if foreground { session::up(&config, start, usb) } else { session::up_background() }
}

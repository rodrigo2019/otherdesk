//! Otherdesk without the window: a way to run a second copy on the same
//! machine, or on a computer where you'd rather use a terminal.

#[path = "../../otherdesk-app/src/home_lock.rs"]
mod home_lock;

use std::collections::HashMap;
use std::io::BufRead;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use otherdesk_core::{
    Acceleration, Adaptive, Chroma, Computer, DesktopId, DeviceId, DriveState, Event, FrameRate, InternetStatus, Link,
    Node, NodeConfig, OwnMonitors, RemoteUpdate, Settings, Status, StreamProfile, StreamQuality, StreamSettings,
    Streaming, UpdateReply, VideoCodec, Wake, computer_name, default_home, human_bytes, megabits, millis, service,
    system_screens, virtual_display, wake_paired,
};

#[derive(Parser)]
#[command(name = "otherdesk", version, about = "Turn a virtual desktop into another computer")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Find computers on the network, pair with them and stay connected.
    /// Type `help` once it's running.
    Run {
        /// Port to listen on (default 47480, or any free one if that's taken).
        #[arg(long)]
        port: Option<u16>,
        /// Name to show other computers (default: this computer's name).
        #[arg(long)]
        name: Option<String>,
        /// Don't share this computer's clipboard.
        #[arg(long)]
        no_clipboard: bool,
        /// Reachable only from this computer, without discovery: for trying
        /// two copies side by side (`connect 127.0.0.1:PORT`).
        #[arg(long, hide = true)]
        local: bool,
    },
    /// The Windows service that lets paired computers see and use this one
    /// locked, on the sign-in screen and on UAC prompts too.
    Service {
        #[command(subcommand)]
        action: ServiceAction,
    },
    /// The virtual display (Windows, x64), for showing this computer at the
    /// exact size of the screen it is watched on.
    VirtualDisplay {
        #[command(subcommand)]
        action: VirtualDisplayAction,
    },
    /// Wake a paired computer up (Wake-on-LAN), by name.
    Wake {
        /// Its name, or how it starts.
        computer: String,
    },
    /// What the service runs on the computer's screen, as SYSTEM.
    #[command(hide = true)]
    ScreenHost {
        /// The Otherdesk folder of the person who installed the service.
        #[arg(long)]
        home: PathBuf,
        #[arg(long)]
        port: Option<u16>,
    },
}

#[derive(Subcommand)]
enum VirtualDisplayAction {
    /// Install its driver; needs an administrator's prompt.
    Install {
        /// The driver's `.inf` file.
        inf: PathBuf,
    },
    /// Turn it off and remove its driver; needs an administrator's prompt.
    Uninstall,
    /// Turn it off, if something left it on, and the monitors back on;
    /// needs an administrator's prompt.
    Off,
    /// Whether it is installed and on.
    Status,
}

#[derive(Subcommand)]
enum ServiceAction {
    /// Install it (or update it to this version) and start it; needs an
    /// administrator's prompt.
    Install {
        /// Whose Otherdesk folder it uses (default: yours).
        #[arg(long)]
        home: Option<PathBuf>,
    },
    /// Stop and remove it; needs an administrator's prompt.
    Uninstall,
    /// Whether it is installed and running.
    Status,
    /// What Windows runs.
    #[command(hide = true)]
    Run {
        #[arg(long)]
        home: PathBuf,
    },
}

const HELP: &str = "\
commands:
  list               computers found and paired, numbered
  pair N             start pairing with computer N
  confirm N          the code matches on both screens
  reject N           decline or cancel pairing with N
  unpair N           forget computer N
  connect IP:PORT    pair with a computer discovery can't see
  files on|off       share copied files and folders, or only text and images
  limit SIZE|none    largest copy of files to send or accept, like 500MB or 2GB
  desktops           this computer's virtual desktops, numbered
  desktop new N      make a desktop that shows computer N's screen
  desktop D N        make desktop D show computer N's screen
  desktop D none     make desktop D a normal desktop again
  desktop D remove   remove desktop D
  screen on|off      let paired computers see this one's screen
  drives on|off      let paired computers open this one's files (all of them)
  sound on|off       let paired computers that see this screen hear this one's sound
  open N             open computer N's files in Explorer
  wake N             wake computer N up (Wake-on-LAN)
  update N           have computer N update to the newest Otherdesk, even one on
                     another version that can't connect
  profile P          video only: automatic, productivity, smooth or gaming (Game input is separate)
  quality Q          auto, motion, best, balanced, saver or lossless
  fps F              frame rate limit: auto, 30, 60, 90 or 120, where supported
  chroma C           color detail: auto, 4:4:4 or 4:2:0
  acceleration A     auto or off for troubleshooting
  delay 1|2|3        pictures on their way at once: 1 shows each soonest, 3 is smoothest
  codec C            the codec to ask for: auto, h264, hevc or av1
  resolution match|virtual|keep  switch the other computer's monitor to suit this screen while
                     shown here, show it on a virtual display of this screen's size, or neither
  monitors unchanged|secondary|off  with the virtual display, the other computer's own
                     monitors: as always, on but not the main one, or off
  hear on|off        play the other computer's sound here while its screen shows
  stats on|off       keep the connection's stats in a corner of the other computer's screen
  diagnostics        show live stream details and any fallback
  internet URL|n0|off  reach paired computers over the internet through the relay at URL
                     (relay.example.com), number 0's public test servers, or not
  settings           show the settings
  quit";

fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Run { port, name, no_clipboard, local } => run(port, name, no_clipboard, local),
        Command::Service { action } => service_command(action),
        Command::VirtualDisplay { action } => virtual_display_command(action),
        Command::Wake { computer } => match wake_paired(&default_home(), &computer) {
            Ok(woken) => {
                println!("sent {} the packets that wake it up", woken.name);
                if !woken.on_its_network {
                    println!("{AWAY}");
                }
                Ok(())
            }
            Err(otherdesk_core::Error::NotFound) => {
                bail!("no paired computer is called `{computer}` (or more than one starts that way)")
            }
            Err(e) => Err(e).with_context(|| format!("can't wake {computer}")),
        },
        Command::ScreenHost { home, port } => screen_host(home, port),
    }
}

fn virtual_display_command(action: VirtualDisplayAction) -> Result<()> {
    use virtual_display::State;
    let state = virtual_display::state().context("could not look for the virtual display")?;
    match action {
        VirtualDisplayAction::Install { inf } => match state {
            // Setup may ask again.
            State::Off | State::On => println!("already installed"),
            State::NotInstalled | State::SomeoneElses => {
                virtual_display::install(&inf).context("could not install the virtual display")?;
                println!("installed");
            }
        },
        VirtualDisplayAction::Uninstall => match state {
            State::NotInstalled => println!("not installed"),
            State::SomeoneElses => println!("left alone: another program installed it"),
            State::Off | State::On => {
                virtual_display::uninstall().context("could not remove the virtual display")?;
                println!("removed");
            }
        },
        VirtualDisplayAction::Off => {
            let was_on = virtual_display::put_monitors_back().context("could not turn the virtual display off")?;
            println!("{}", if was_on { "turned off" } else { "it wasn't on" });
        }
        VirtualDisplayAction::Status => println!(
            "virtual display: {}",
            match state {
                State::NotInstalled => "not installed",
                State::SomeoneElses => "installed by another program, which Otherdesk leaves alone",
                State::Off => "installed, off",
                State::On => "on",
            }
        ),
    }
    Ok(())
}

fn service_command(action: ServiceAction) -> Result<()> {
    match action {
        ServiceAction::Install { home } => {
            let home = home.unwrap_or_else(default_home);
            service::install(&home).context("could not install the service (run it as administrator)")?;
            println!("installed and started; it uses {}", home.display());
        }
        ServiceAction::Uninstall => {
            service::uninstall().context("could not remove the service (run it as administrator)")?;
            println!("removed");
        }
        ServiceAction::Status => {
            let state = match (service::installed(), service::running()) {
                (_, true) => "installed and running",
                (true, false) => "installed, not running",
                (false, _) => "not installed",
            };
            println!("service: {state}");
            if let Some(dir) = service::log_dir() {
                println!("  logs in {}", dir.display());
            }
        }
        ServiceAction::Run { home } => service::run(home)?,
    }
    Ok(())
}

/// Shows this computer's screen to paired computers until stopped (the
/// service ends it).
fn screen_host(home: PathBuf, port: Option<u16>) -> Result<()> {
    let for_updates = home.clone();
    let config = NodeConfig {
        name: computer_name(),
        home: home.clone(),
        port,
        discovery: false,
        local_only: false,
        clipboard: None,
        screens: Some(system_screens().context("this computer's screen can't be shared")?),
        desktops: None,
        mounter: None,
        // A paired computer asking for the newest Otherdesk: as SYSTEM,
        // setup runs with nobody there to let it.
        updater: Some(Arc::new(move |who: &str| reply(otherdesk_update::unattended::update(&for_updates), who))),
    };
    // A screen host that ended without its goodbyes left it on.
    match virtual_display::put_monitors_back() {
        Ok(true) => eprintln!("turned off a virtual display left on"),
        Ok(false) => {}
        Err(e) => eprintln!("the virtual display: {e}"),
    }
    let node = Node::start_screen_host(config).context("could not start the screen host")?;
    eprintln!("screen host for {} listening on port {}", home.display(), node.port());
    // Setup closed the person's Otherdesk to update it: it comes back.
    otherdesk_update::unattended::relaunch_app_if_asked();
    loop {
        std::thread::park();
    }
}

fn run(port: Option<u16>, name: Option<String>, no_clipboard: bool, local: bool) -> Result<()> {
    let mut config = NodeConfig { port, local_only: local, ..NodeConfig::default() };
    if let Some(name) = name {
        config.name = name;
    }
    if no_clipboard {
        config.clipboard = None;
    }
    let home = config.home.clone();
    // Two copies on one folder would overwrite each other's settings.
    let _held = home_lock::hold(&home).map_err(|home_lock::InUse| {
        anyhow::anyhow!(
            "Otherdesk is already running with the data in {}.\nQuit it first (right-click its icon in the system tray), or set OTHERDESK_HOME to another folder to run a second copy beside it",
            home.display()
        )
    })?;

    let node_slot: Arc<OnceLock<Node>> = Arc::new(OnceLock::new());
    let last: Arc<Mutex<Seen>> = Arc::default();
    let notify = {
        let node_slot = node_slot.clone();
        move |event: Event| {
            let Some(node) = node_slot.get() else { return };
            match event {
                Event::PairingRequested { name, .. } => {
                    println!("{name} wants to pair: type `list`, then `confirm N` if the codes match")
                }
                Event::Changed => report_changes(node, &last),
            }
        }
    };
    let node = Node::start(config, notify).context("could not start Otherdesk")?;
    let _ = node_slot.set(node.clone());

    let me = node.snapshot().me;
    println!("{} ({}) listening on port {}", me.name, me.id, me.port);
    for ip in &me.addresses {
        println!("  address {}", SocketAddr::new(*ip, me.port));
    }
    println!("  data in {}", home.display());
    if !me.clipboard {
        println!("  clipboard not shared");
    }
    println!("type `help` for commands");

    for line in std::io::stdin().lock().lines() {
        let line = line?;
        let mut words = line.split_whitespace();
        let result = match (words.next(), words.next()) {
            (Some("desktops"), _) => {
                desktops(&node);
                Ok(())
            }
            (Some("desktop"), Some("new")) => match words.next() {
                Some(n) => pick(&node, n).and_then(|c| {
                    node.make_desktop(c)?;
                    desktops(&node);
                    Ok(())
                }),
                None => Err(anyhow::anyhow!("expected `desktop new N`")),
            },
            (Some("desktop"), Some(d)) => pick_desktop(&node, d).and_then(|desktop| {
                let computer = match words.next() {
                    Some("remove") => {
                        node.remove_desktop(&desktop)?;
                        println!("removed");
                        return Ok(());
                    }
                    Some("none") => None,
                    Some(n) => Some(pick(&node, n)?),
                    None => bail!("expected `desktop D N` or `desktop D none`"),
                };
                node.set_desktop(&desktop, computer)?;
                desktops(&node);
                Ok(())
            }),
            (Some("screen"), Some(on)) => match on {
                "on" | "off" => {
                    let new = Settings { share_screen: on == "on", ..node.settings() };
                    node.set_settings(new).map(|()| settings(&node)).map_err(Into::into)
                }
                _ => Err(anyhow::anyhow!("expected `screen on` or `screen off`")),
            },
            (Some("drives"), Some(on)) => match on {
                "on" | "off" => {
                    let new = Settings { share_drives: on == "on", ..node.settings() };
                    node.set_settings(new).map(|()| settings(&node)).map_err(Into::into)
                }
                _ => Err(anyhow::anyhow!("expected `drives on` or `drives off`")),
            },
            (Some("sound"), Some(on)) => match on {
                "on" | "off" => {
                    let new = Settings { share_sound: on == "on", ..node.settings() };
                    node.set_settings(new).map(|()| settings(&node)).map_err(Into::into)
                }
                _ => Err(anyhow::anyhow!("expected `sound on` or `sound off`")),
            },
            (Some("open"), Some(n)) => pick(&node, n).and_then(|id| Ok(node.show_drive(id)?)),
            (Some("update"), Some(n)) => pick(&node, n).and_then(|id| {
                println!("asking it to update…");
                match node.update_remote(id)? {
                    UpdateReply::Started { from, to } => {
                        println!("updating from {from} to {to}: it comes back in a minute or two")
                    }
                    UpdateReply::UpToDate { version } => println!("it already runs the newest Otherdesk, {version}"),
                    UpdateReply::Refused(why) => println!("it won't update: {why}"),
                }
                Ok(())
            }),
            (Some("wake"), Some(n)) => pick(&node, n).and_then(|id| {
                let away = node.snapshot().computers.iter().any(|c| c.id == id && c.wake == Wake::Away);
                node.wake(id)?;
                println!("sent the packets that wake it up");
                if away {
                    println!("{AWAY}");
                }
                Ok(())
            }),
            (Some("diagnostics"), None) => {
                diagnostics(&node);
                Ok(())
            }
            (
                Some(
                    what @ ("profile" | "quality" | "fps" | "chroma" | "acceleration" | "delay" | "codec"
                    | "resolution" | "monitors" | "hear" | "stats"),
                ),
                Some(value),
            ) => {
                let now = node.settings();
                stream_setting(now.stream, what, value).and_then(|stream| {
                    node.set_settings(Settings { stream, ..now })?;
                    settings(&node);
                    Ok(())
                })
            }
            (None, _) => Ok(()),
            (Some("help"), _) => {
                println!("{HELP}");
                Ok(())
            }
            (Some("list"), _) => {
                list(&node);
                Ok(())
            }
            (Some("pair"), Some(n)) => pick(&node, n).and_then(|id| Ok(node.pair(id)?)),
            (Some("confirm"), Some(n)) => pick(&node, n).map(|id| node.confirm(id)),
            (Some("reject"), Some(n)) => pick(&node, n).map(|id| node.reject(id)),
            (Some("unpair"), Some(n)) => pick(&node, n).and_then(|id| Ok(node.unpair(id)?)),
            (Some("connect"), Some(addr)) => {
                addr.parse().map(|a| node.pair_address(a)).context("expected IP:PORT, like 192.168.0.12:47480")
            }
            (Some("files"), Some(on)) => match on {
                "on" | "off" => {
                    let new = Settings { share_files: on == "on", ..node.settings() };
                    node.set_settings(new).map(|()| settings(&node)).map_err(Into::into)
                }
                _ => Err(anyhow::anyhow!("expected `files on` or `files off`")),
            },
            (Some("limit"), Some(size)) => parse_size(size)
                .and_then(|max| Ok(node.set_settings(Settings { max_files_bytes: max, ..node.settings() })?))
                .map(|()| settings(&node)),
            (Some("internet"), Some(server)) => {
                let internet = match server {
                    "off" => None,
                    server => Some(server.to_owned()),
                };
                node.set_settings(Settings { internet, ..node.settings() })
                    .map(|()| settings(&node))
                    .map_err(Into::into)
            }
            (Some("settings"), _) => {
                settings(&node);
                Ok(())
            }
            (Some("quit"), _) => break,
            _ => Err(anyhow::anyhow!("unknown command; type `help`")),
        };
        if let Err(e) = result {
            println!("{e:#}");
        }
    }
    node.shutdown();
    Ok(())
}

fn settings(node: &Node) {
    let s = node.settings();
    println!("files: {}", if s.share_files { "on" } else { "off" });
    println!("limit: {}", s.max_files_bytes.map_or("none".into(), human_bytes));
    println!("screen: {}", if s.share_screen { "shared with paired computers" } else { "not shared" });
    println!("drives: {}", if s.share_drives { "paired computers may open them" } else { "not shared" });
    println!("sound: {}", if s.share_sound { "heard with the screen" } else { "not shared" });
    let quality = match s.stream.quality {
        StreamQuality::Max if s.stream.adaptive == Adaptive::Detail => "auto",
        StreamQuality::Max if s.stream.adaptive == Adaptive::Motion => "motion",
        StreamQuality::Max => "best",
        StreamQuality::Balanced => "balanced",
        StreamQuality::Saver => "saver",
        StreamQuality::Lossless => "lossless",
    };
    let codec = match s.stream.codec {
        None => "auto",
        Some(VideoCodec::H264) => "h264",
        Some(VideoCodec::Hevc) => "hevc",
        Some(VideoCodec::Av1) => "av1",
        Some(VideoCodec::Lossless) => "lossless",
    };
    let resolution = match (s.stream.virtual_display, s.stream.match_resolution) {
        (true, _) => "virtual",
        (false, true) => "match",
        (false, false) => "keep",
    };
    let monitors = match s.stream.own_monitors {
        OwnMonitors::Unchanged => "unchanged",
        OwnMonitors::Secondary => "secondary",
        OwnMonitors::Off => "off",
    };
    let hear = if s.stream.sound { "on" } else { "off" };
    let stats = if s.stream.overlay { "on" } else { "off" };
    println!(
        "streaming here: quality {quality}, delay {}, codec {codec}, resolution {resolution}, their monitors {monitors}, sound {hear}, stats {stats}",
        s.stream.in_flight
    );
    println!("{}", video_preferences(s.stream));
    let server = s.internet.as_deref().unwrap_or("off");
    match node.snapshot().me.internet {
        InternetStatus::Off => println!("internet: off (local network only)"),
        InternetStatus::Connecting => println!("internet: {server}, connecting to the relay…"),
        InternetStatus::Online => println!("internet: {server}, reachable by paired computers"),
        InternetStatus::Failed(why) => println!("internet: {server}, not working: {why}"),
        InternetStatus::Unreachable(why) => println!("internet: {server}, not working: {why} (it keeps trying)"),
    }
}

fn diagnostics(node: &Node) {
    let mut active = false;
    for c in node.snapshot().computers {
        if let Some(stream) = c.streaming {
            active = true;
            println!("{}: {}", c.name, stream_summary(&stream));
            if let Some(l) = c.latency {
                println!("  connection round trip: {} (jitter {})", millis(l.round_trip), millis(l.jitter));
            }
        }
    }
    if !active {
        println!("no screen is streaming here");
    }
}

fn stream_summary(s: &Streaming) -> String {
    let mut parts = vec![megabits(s.bits_per_second), format!("{:.1} fps shown", s.pictures_per_second)];
    if let Some(target) = s.target_fps {
        parts.push(format!("{target} fps target"));
    }
    if let Some((w, h, _)) = s.picture {
        parts.push(format!("{w}x{h}"));
    }
    if let Some(codec) = s.format.map(|f| f.codec).or_else(|| s.picture.map(|(_, _, c)| c)) {
        parts.push(format!("{codec:?}"));
        if codec != VideoCodec::Lossless {
            if let Some(f) = s.format {
                parts.push(if f.full_chroma { "4:4:4 (2 streams)" } else { "4:2:0 (1 stream)" }.into());
            }
            parts.push(format!("host encoder {:?}, local decoder {:?}", s.encoder, s.decoder));
        }
    }
    if let Some(why) = s.fallback {
        parts.push(format!("fallback: {why}"));
    }
    if let Some(why) = s.limited_by {
        parts.push(format!("limited by {why}"));
    }
    if let Some(l) = s.latency {
        parts.push(format!("stream round trip including queues: {}", millis(l.round_trip)));
    }
    if let Some(n) = s.in_flight {
        parts.push(format!("{n} in flight"));
    }
    parts.push(format!("{} received, {} decoded, {} skipped locally", s.received, s.decoded, s.skipped));
    for (label, time) in [
        ("host encode p95", s.encode_p95),
        ("local decode p95", s.decode_p95),
        ("local receipt to Present p95", s.display_p95),
        ("local frame interval p95", s.interval_p95),
        ("local frame interval p99", s.interval_p99),
    ] {
        if let Some(t) = time {
            parts.push(format!("{label}: {}", millis(t)));
        }
    }
    parts.join(", ")
}

fn video_preferences(stream: StreamSettings) -> String {
    let profile = match stream.profile {
        StreamProfile::Automatic => "automatic",
        StreamProfile::Productivity => "productivity",
        StreamProfile::Smooth => "smooth",
        StreamProfile::Gaming => "gaming",
    };
    let fps = match stream.fps {
        FrameRate::Auto => "auto",
        FrameRate::Fps30 => "30",
        FrameRate::Fps60 => "60",
        FrameRate::Fps90 => "90",
        FrameRate::Fps120 => "120",
    };
    let chroma = match stream.chroma {
        Chroma::Auto => "auto",
        Chroma::Full => "4:4:4",
        Chroma::Subsampled => "4:2:0",
    };
    let acceleration = match stream.acceleration {
        Acceleration::Auto => "auto",
        Acceleration::Disabled => "off",
    };
    format!("video preferences: profile {profile}, fps {fps}, chroma {chroma}, acceleration {acceleration}")
}

/// Change one preference without replacing the others with defaults.
fn stream_setting(mut stream: StreamSettings, what: &str, value: &str) -> Result<StreamSettings> {
    match (what, value) {
        ("profile", "automatic" | "auto") => stream.set_profile(StreamProfile::Automatic),
        ("profile", "productivity") => stream.set_profile(StreamProfile::Productivity),
        ("profile", "smooth") => stream.set_profile(StreamProfile::Smooth),
        ("profile", "gaming") => stream.set_profile(StreamProfile::Gaming),
        ("fps", "auto") => stream.fps = FrameRate::Auto,
        ("fps", "30") => stream.fps = FrameRate::Fps30,
        ("fps", "60") => stream.fps = FrameRate::Fps60,
        ("fps", "90") => stream.fps = FrameRate::Fps90,
        ("fps", "120") => stream.fps = FrameRate::Fps120,
        ("chroma", "auto") => stream.chroma = Chroma::Auto,
        ("chroma", "444" | "4:4:4") => stream.chroma = Chroma::Full,
        ("chroma", "420" | "4:2:0") => stream.chroma = Chroma::Subsampled,
        ("acceleration", "auto") => stream.acceleration = Acceleration::Auto,
        ("acceleration", "off") => stream.acceleration = Acceleration::Disabled,
        ("quality", "auto" | "motion" | "best" | "max" | "lan") => stream.quality = StreamQuality::Max,
        ("quality", "balanced") => stream.quality = StreamQuality::Balanced,
        ("quality", "saver") => stream.quality = StreamQuality::Saver,
        ("quality", "lossless") => stream.quality = StreamQuality::Lossless,
        ("delay", "1" | "2" | "3") => stream.in_flight = value.parse()?,
        ("codec", "auto") => stream.codec = None,
        ("codec", "h264") => stream.codec = Some(VideoCodec::H264),
        ("codec", "hevc") => stream.codec = Some(VideoCodec::Hevc),
        ("codec", "av1") => stream.codec = Some(VideoCodec::Av1),
        // Keeps what to do where there is no virtual display.
        ("resolution", "virtual") => stream.virtual_display = true,
        ("resolution", "match" | "keep") => {
            stream.virtual_display = false;
            stream.match_resolution = value == "match";
        }
        ("monitors", "unchanged") => stream.own_monitors = OwnMonitors::Unchanged,
        ("monitors", "secondary") => stream.own_monitors = OwnMonitors::Secondary,
        ("monitors", "off") => stream.own_monitors = OwnMonitors::Off,
        ("hear", "on" | "off") => stream.sound = value == "on",
        ("stats", "on" | "off") => stream.overlay = value == "on",
        ("hear", _) => bail!("expected `hear on` or `hear off`"),
        ("stats", _) => bail!("expected `stats on` or `stats off`"),
        ("profile", _) => bail!("expected `profile automatic`, `productivity`, `smooth` or `gaming`"),
        ("fps", _) => bail!("expected `fps auto`, `30`, `60`, `90` or `120`"),
        ("chroma", _) => bail!("expected `chroma auto`, `4:4:4` or `4:2:0`"),
        ("acceleration", _) => bail!("expected `acceleration auto` or `acceleration off`"),
        ("quality", _) => bail!("expected `quality auto`, `motion`, `best`, `balanced`, `saver` or `lossless`"),
        ("delay", _) => bail!("expected `delay 1`, `delay 2` or `delay 3`"),
        ("resolution", _) => bail!("expected `resolution match`, `virtual` or `keep`"),
        ("monitors", _) => bail!("expected `monitors unchanged`, `secondary` or `off`"),
        _ => bail!("expected `codec auto`, `codec h264`, `codec hevc` or `codec av1`"),
    }
    if what == "quality" {
        stream.adaptive = match value {
            "auto" => Adaptive::Detail,
            "motion" => Adaptive::Motion,
            _ => Adaptive::Off,
        };
    }
    Ok(stream)
}

fn desktops(node: &Node) {
    let snapshot = node.snapshot();
    if snapshot.desktops.is_empty() {
        println!("no virtual desktops here (Windows only, for now)");
    }
    for (i, d) in snapshot.desktops.iter().enumerate() {
        let shows = d.computer.map(|id| {
            let name = snapshot.computers.iter().find(|c| c.id == id).map_or(id.short(), |c| c.name.clone());
            format!("shows {name}")
        });
        let current = if d.current { " (showing now)" } else { "" };
        println!("{:>3}  {:<24} {}{current}", i + 1, d.name, shows.unwrap_or_default());
    }
}

fn pick_desktop(node: &Node, n: &str) -> Result<DesktopId> {
    let list = node.snapshot().desktops;
    let i: usize = n.parse().context("expected a number from `desktops`")?;
    match list.get(i.wrapping_sub(1)) {
        Some(d) => Ok(d.id.clone()),
        None => bail!("no desktop {i}; type `desktops`"),
    }
}

/// "500MB", "2 GB", "none".
fn parse_size(s: &str) -> Result<Option<u64>> {
    let s = s.trim().to_ascii_uppercase();
    if s == "NONE" {
        return Ok(None);
    }
    let split = s.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let num: f64 = num.parse().context("expected a size like 500MB or 2GB, or `none`")?;
    let unit = match unit.trim() {
        "" | "B" => 1u64,
        "KB" | "K" => 1 << 10,
        "MB" | "M" => 1 << 20,
        "GB" | "G" => 1 << 30,
        "TB" | "T" => 1 << 40,
        _ => bail!("unknown unit; use KB, MB, GB or TB"),
    };
    Ok(Some((num * unit as f64) as u64))
}

fn list(node: &Node) {
    let computers = node.snapshot().computers;
    if computers.is_empty() {
        println!("no computers yet");
    }
    for (i, c) in computers.iter().enumerate() {
        println!("{:>3}  {:<24} {}", i + 1, c.name, describe(c));
    }
}

fn pick(node: &Node, n: &str) -> Result<DeviceId> {
    let computers = node.snapshot().computers;
    let i: usize = n.parse().context("expected a number from `list`")?;
    match computers.get(i.wrapping_sub(1)) {
        Some(c) => Ok(c.id),
        None => bail!("no computer {i}; type `list`"),
    }
}

/// What a computer asked to update answers, from what updating said.
fn reply(updated: Result<Option<otherdesk_update::Release>, otherdesk_update::Error>, who: &str) -> UpdateReply {
    let reply = match updated {
        Ok(Some(release)) => UpdateReply::Started { from: otherdesk_core::VERSION.into(), to: release.version },
        Ok(None) => UpdateReply::UpToDate { version: otherdesk_core::VERSION.into() },
        Err(e) => UpdateReply::Refused(e.to_string()),
    };
    eprintln!("{who} asked for the newest Otherdesk: {reply:?}");
    reply
}

/// Why packets sent from away may not wake a computer.
const AWAY: &str = "this computer isn't on its network, though: the packets that wake a computer \
                    reach it only from there, not over the internet";

fn describe(c: &Computer) -> String {
    match c.status {
        Status::Found => format!("on the network ({})", addrs(c)),
        Status::Connecting => "connecting…".into(),
        Status::Pairing { code, confirmed_here, confirmed_there } => format!(
            "pairing, code {code}{}",
            match (confirmed_here, confirmed_there) {
                (false, false) => "",
                (true, false) => " (confirmed here, waiting for the other computer)",
                (false, true) => " (confirmed there, waiting for you)",
                (true, true) => "",
            }
        ),
        Status::Connected => {
            let connected = match c.link {
                None => "paired, connected",
                Some(Link::Local) => "paired, connected on the local network",
                Some(Link::Ipv6) => "paired, connected over the internet, direct over IPv6",
                Some(Link::Ipv4) => "paired, connected over the internet, direct over IPv4",
                Some(Link::Relay) => "paired, connected over the internet, through the relay",
            };
            let connected = match (c.quality(), c.latency) {
                (Some(q), Some(l)) => format!(
                    "{connected}, {} there and back ({} connection)",
                    otherdesk_core::millis(l.round_trip),
                    q.word().to_lowercase()
                ),
                _ => connected.to_owned(),
            };
            match &c.drive {
                None => connected,
                Some(DriveState::Opening) => format!("{connected}, adding its files to Explorer…"),
                Some(DriveState::Ready(path)) => format!("{connected}, its files in {path}"),
                Some(DriveState::Failed(why)) => format!("{connected}, its files can't be shown: {why}"),
            }
        }
        Status::Paired if c.version.as_ref().is_some_and(|v| !v.compatible()) => {
            let runs = c.version.as_ref().and_then(|v| v.app.clone()).unwrap_or_else(|| "another version".into());
            format!(
                "paired, runs Otherdesk {runs} and this is {}: to connect, update both to the same version (`update N` updates the other computer){}",
                otherdesk_core::VERSION,
                update_words(&c.update)
            )
        }
        Status::Paired => match c.wake {
            Wake::Ready => "paired, not connected (`wake N` wakes it)".into(),
            Wake::Away => "paired, not connected (it can be woken up only from its own network)".into(),
            Wake::Waking => "paired, not connected, waking up…".into(),
            Wake::NoAnswer => "paired, not connected, didn't wake up (`wake N` tries again)".into(),
            Wake::Unknown => "paired, not connected".into(),
        },
    }
}

/// How asking it to update went, after a comma, if it was asked.
fn update_words(update: &RemoteUpdate) -> String {
    match update {
        RemoteUpdate::Idle => String::new(),
        RemoteUpdate::Asking => ", asking it to update…".into(),
        RemoteUpdate::Answered(UpdateReply::Started { to, .. }) => format!(", updating to {to}…"),
        RemoteUpdate::Answered(UpdateReply::UpToDate { version }) => {
            format!(", it already runs the newest ({version})")
        }
        RemoteUpdate::Answered(UpdateReply::Refused(why)) | RemoteUpdate::Failed(why) => {
            format!(", couldn't update it: {why}")
        }
    }
}

fn addrs(c: &Computer) -> String {
    c.addresses.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ")
}

/// What `report_changes` printed last.
#[derive(Default)]
struct Seen {
    computers: HashMap<DeviceId, Computer>,
    clipboard_at: Option<Instant>,
    watched_by: Vec<String>,
    browsed_by: Vec<String>,
}

/// Prints a line for each computer whose status changed since last time, and
/// for each copy shared.
fn report_changes(node: &Node, seen: &Mutex<Seen>) {
    let snapshot = node.snapshot();
    let now: HashMap<DeviceId, Computer> = snapshot.computers.into_iter().map(|c| (c.id, c)).collect();
    let mut seen = seen.lock().unwrap_or_else(|e| e.into_inner());
    for (id, c) in &now {
        if seen.computers.get(id).map(|old| (old.status, &old.drive)) != Some((c.status, &c.drive)) {
            println!("{}: {}", c.name, describe(c));
        }
    }
    for (id, old) in seen.computers.iter() {
        if !now.contains_key(id) {
            println!("{}: gone", old.name);
        }
    }
    seen.computers = now;
    if seen.watched_by != snapshot.watched_by {
        match snapshot.watched_by.is_empty() {
            true => println!("screen: nobody is watching"),
            false => println!("screen: watched by {}", snapshot.watched_by.join(", ")),
        }
        seen.watched_by = snapshot.watched_by;
    }
    if seen.browsed_by != snapshot.browsed_by {
        match snapshot.browsed_by.is_empty() {
            true => println!("drives: nobody has them open"),
            false => println!("drives: open on {}", snapshot.browsed_by.join(", ")),
        }
        seen.browsed_by = snapshot.browsed_by;
    }
    if let Some(clip) = snapshot.clipboard
        && seen.clipboard_at != Some(clip.at)
    {
        seen.clipboard_at = Some(clip.at);
        match (clip.from, clip.refused) {
            (Some(from), None) => println!("clipboard: {} from {from}", clip.what),
            (None, None) => println!("clipboard: sent {} to {}", clip.what, clip.to.join(", ")),
            (Some(from), Some(why)) => println!("clipboard: did not paste {} from {from}: {why}", clip.what),
            (None, Some(why)) => println!("clipboard: did not send {}: {why}", clip.what),
        }
    }
}

#[cfg(test)]
mod streaming_tests {
    use super::*;
    use otherdesk_core::{Engine, VideoFormat};

    #[test]
    fn profile_changes_keep_explicit_preferences() {
        let mut settings = StreamSettings::default();
        for (name, value) in [
            ("quality", "lossless"),
            ("fps", "120"),
            ("chroma", "4:2:0"),
            ("acceleration", "off"),
            ("codec", "hevc"),
            ("resolution", "keep"),
            ("resolution", "virtual"),
            ("monitors", "unchanged"),
            ("hear", "off"),
            ("stats", "on"),
        ] {
            settings = stream_setting(settings, name, value).unwrap();
        }
        assert_eq!(settings.quality, StreamQuality::Lossless);
        for (name, profile, adaptive, delay) in [
            ("gaming", StreamProfile::Gaming, Adaptive::Motion, 1),
            ("smooth", StreamProfile::Smooth, Adaptive::Motion, 2),
            ("productivity", StreamProfile::Productivity, Adaptive::Detail, 2),
            ("automatic", StreamProfile::Automatic, Adaptive::Detail, 2),
        ] {
            settings = stream_setting(settings, "profile", name).unwrap();
            assert_eq!(settings.profile, profile);
            assert_eq!(
                (settings.quality, settings.adaptive, settings.in_flight),
                (StreamQuality::Max, adaptive, delay)
            );
            assert_eq!(settings.codec, Some(VideoCodec::Hevc));
            assert!(!settings.match_resolution && !settings.sound && settings.overlay);
            assert!(settings.virtual_display);
            assert_eq!(settings.own_monitors, OwnMonitors::Unchanged);
            assert!(
                video_preferences(settings)
                    .contains(&format!("profile {name}, fps 120, chroma 4:2:0, acceleration off"))
            );
        }
    }

    #[test]
    fn old_quality_commands_keep_manual_delay() {
        let before = stream_setting(StreamSettings::default(), "delay", "3").unwrap();
        for (value, quality, adaptive) in [
            ("best", StreamQuality::Max, Adaptive::Off),
            ("max", StreamQuality::Max, Adaptive::Off),
            ("lan", StreamQuality::Max, Adaptive::Off),
            ("motion", StreamQuality::Max, Adaptive::Motion),
            ("auto", StreamQuality::Max, Adaptive::Detail),
            ("balanced", StreamQuality::Balanced, Adaptive::Off),
            ("saver", StreamQuality::Saver, Adaptive::Off),
            ("lossless", StreamQuality::Lossless, Adaptive::Off),
        ] {
            assert_eq!(
                stream_setting(before, "quality", value).unwrap(),
                StreamSettings { quality, adaptive, ..before }
            );
        }
    }

    #[test]
    fn advanced_options_are_bounded_and_reset_independently() {
        let initial = StreamSettings::default();
        for (name, value) in [
            ("fps", "30"),
            ("fps", "60"),
            ("fps", "90"),
            ("fps", "120"),
            ("chroma", "4:4:4"),
            ("chroma", "420"),
            ("acceleration", "off"),
        ] {
            let chosen = stream_setting(initial, name, value).unwrap();
            assert_ne!(chosen, initial);
            assert_eq!(stream_setting(chosen, name, "auto").unwrap(), initial);
        }
        for (name, value) in [("fps", "144"), ("chroma", "422"), ("acceleration", "force"), ("profile", "game")] {
            assert!(stream_setting(initial, name, value).unwrap_err().to_string().contains(name));
        }
    }

    #[test]
    fn diagnostics_report_measurements_not_requested_values() {
        let sample = Streaming {
            format: Some(VideoFormat { codec: VideoCodec::H264, full_chroma: false }),
            encoder: Engine::Hardware,
            decoder: Engine::Software,
            pictures_per_second: 52.5,
            target_fps: Some(60),
            fallback: Some("preferred codec unavailable"),
            ..Streaming::default()
        };
        let summary = stream_summary(&sample);
        for value in [
            "52.5 fps shown",
            "60 fps target",
            "4:2:0 (1 stream)",
            "Hardware",
            "Software",
            "preferred codec unavailable",
        ] {
            assert!(summary.contains(value), "{summary}");
        }
        let waiting = stream_summary(&Streaming::default());
        assert!(!waiting.contains("target") && !waiting.contains("4:2:0") && !waiting.contains("p95"));
    }
}

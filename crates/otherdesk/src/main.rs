//! Otherdesk without the window: a way to run a second copy on the same
//! machine, or on a computer where you'd rather use a terminal.

use std::collections::HashMap;
use std::io::BufRead;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use otherdesk_core::{Computer, DeviceId, Event, Node, NodeConfig, Status};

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
  quit";

fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Run { port, name } => run(port, name),
    }
}

fn run(port: Option<u16>, name: Option<String>) -> Result<()> {
    let mut config = NodeConfig { port, ..NodeConfig::default() };
    if let Some(name) = name {
        config.name = name;
    }
    let home = config.home.clone();

    let node_slot: Arc<OnceLock<Node>> = Arc::new(OnceLock::new());
    let last: Arc<Mutex<HashMap<DeviceId, Computer>>> = Arc::default();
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
    println!("type `help` for commands");

    for line in std::io::stdin().lock().lines() {
        let line = line?;
        let mut words = line.split_whitespace();
        let result = match (words.next(), words.next()) {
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
        Status::Connected => "paired, connected".into(),
        Status::Paired => "paired, not connected".into(),
    }
}

fn addrs(c: &Computer) -> String {
    c.addresses.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ")
}

/// Prints a line for each computer whose status changed since last time.
fn report_changes(node: &Node, last: &Mutex<HashMap<DeviceId, Computer>>) {
    let now: HashMap<DeviceId, Computer> = node.snapshot().computers.into_iter().map(|c| (c.id, c)).collect();
    let mut last = last.lock().unwrap_or_else(|e| e.into_inner());
    for (id, c) in &now {
        if last.get(id).map(|old| old.status) != Some(c.status) {
            println!("{}: {}", c.name, describe(c));
        }
    }
    for (id, old) in last.iter() {
        if !now.contains_key(id) {
            println!("{}: gone", old.name);
        }
    }
    *last = now;
}

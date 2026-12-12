//! Network commands: identity, discovery, pairing and staying online.

use std::collections::HashSet;
use std::error::Error;
use std::io::Write;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use deskmesh_core::{Kvm, KvmEvent, KvmOptions, Layout, Mode};
use deskmesh_net::{
    DEFAULT_PORT, Identity, Node, NodeConfig, NodeEvent, PairingPrompt, TrustStore,
};
use deskmesh_proto::{DeviceInfo, Edge, Refusal, Screen, Session};
use tokio::sync::mpsc;

pub type Result<T> = std::result::Result<T, Box<dyn Error>>;

pub const USAGE: &str = "\
Network commands:
  id                   Show this device's name, ID and config folder
  peers                List paired devices
  discover [SECONDS]   List DeskMesh devices on this network (default 5)
  run                  Stay online: accept pairing, keep paired devices connected
  pair <ADDRESS>       Pair with the device at ADDRESS (IP or IP:PORT), then stay online
  forget <ID>          Remove a paired device (the first digits of its ID are enough)
  nettest <ADDRESS>    Automatic connection test against a device running
                       'deskmesh run --test-auto-accept'
  kvmtest <ADDRESS>    Automatic keyboard and mouse test against that device
  cliptest <ADDRESS>   Automatic clipboard test against that device

Options:
  --port N             UDP port (default 47031, or DESKMESH_PORT)
  --exit-after SECS    Stop after this many seconds
  --no-discovery       Don't advertise or look for devices
  --right DEVICE       The paired DEVICE (name or ID) is to the right of this
                       computer; also --left, --top, --bottom. Saved for next time.
  --no-kvm             Connect only; don't share the keyboard and mouse
  --test-auto-accept   Accept every pairing code without asking. For testing only.";

pub struct Options {
    pub port: u16,
    pub exit_after: Option<Duration>,
    pub discovery: bool,
    pub auto_accept: bool,
    pub kvm: bool,
    pub layout: Vec<(Edge, String)>,
}

impl Options {
    pub fn defaults() -> Self {
        Self {
            port: std::env::var("DESKMESH_PORT")
                .ok()
                .and_then(|p| p.parse().ok())
                .unwrap_or(DEFAULT_PORT),
            exit_after: None,
            discovery: std::env::var_os("DESKMESH_NO_DISCOVERY").is_none(),
            auto_accept: false,
            kvm: true,
            layout: Vec::new(),
        }
    }
}

fn parse(args: &[&str]) -> Result<(Vec<String>, Options)> {
    let mut options = Options::defaults();
    let mut rest = Vec::new();
    let mut args = args.iter();
    while let Some(&arg) = args.next() {
        match arg {
            "--port" => options.port = args.next().ok_or("--port needs a number")?.parse()?,
            "--exit-after" => {
                let secs = args
                    .next()
                    .ok_or("--exit-after needs a number of seconds")?
                    .parse()?;
                options.exit_after = Some(Duration::from_secs(secs));
            }
            "--no-discovery" => options.discovery = false,
            "--test-auto-accept" => options.auto_accept = true,
            "--no-kvm" => options.kvm = false,
            "--left" | "--right" | "--top" | "--bottom" => {
                let edge = match arg {
                    "--left" => Edge::Left,
                    "--right" => Edge::Right,
                    "--top" => Edge::Top,
                    _ => Edge::Bottom,
                };
                let device = args
                    .next()
                    .ok_or(format!("{arg} needs a device name or ID"))?;
                options.layout.push((edge, device.to_string()));
            }
            _ => rest.push(arg.to_string()),
        }
    }
    Ok((rest, options))
}

pub fn run(command: &str, args: &[&str]) -> Result<()> {
    let (rest, options) = parse(args)?;
    let rest: Vec<&str> = rest.iter().map(String::as_str).collect();
    let runtime = tokio::runtime::Runtime::new()?;
    runtime.block_on(async {
        match (command, rest.as_slice()) {
            ("id", []) => show_id(),
            ("peers", []) => show_peers(),
            ("forget", [prefix]) => forget(prefix),
            ("discover", []) => discover(5).await,
            ("discover", [secs]) => discover(secs.parse()?).await,
            ("run", []) => stay_online(&options, None).await,
            ("pair", [address]) => stay_online(&options, Some(resolve(address).await?)).await,
            ("nettest", [address]) => crate::nettest::run(resolve(address).await?, &options).await,
            ("cliptest", [address]) => {
                crate::cliptest::run(resolve(address).await?, &options).await
            }
            ("kvmtest", [address]) => {
                crate::kvmtest::run(resolve(address).await?, &options, false).await
            }
            ("kvmtest", [address, "--expect-refusal"]) => {
                crate::kvmtest::run(resolve(address).await?, &options, true).await
            }
            _ => Err(format!("wrong arguments for '{command}'\n\n{USAGE}").into()),
        }
    })
}

pub fn device_info() -> DeviceInfo {
    let screens = deskmesh_platform::screens()
        .unwrap_or_default()
        .into_iter()
        .map(|s| Screen {
            x: s.x,
            y: s.y,
            width: s.width,
            height: s.height,
            scale: s.scale,
            primary: s.primary,
        })
        .collect();
    DeviceInfo {
        name: device_name(),
        os: deskmesh_platform::os_name().to_string(),
        app_version: env!("CARGO_PKG_VERSION").to_string(),
        screens,
    }
}

fn device_name() -> String {
    if let Ok(name) = std::env::var("DESKMESH_NAME") {
        return name;
    }
    if let Some(name) = crate::settings::Settings::load().name {
        return name;
    }
    let host = gethostname::gethostname();
    let name = host.to_string_lossy();
    let name = name.trim().trim_end_matches(".local");
    if name.is_empty() {
        "DeskMesh device".to_string()
    } else {
        name.to_string()
    }
}

pub fn node_config(options: &Options) -> NodeConfig {
    NodeConfig {
        dir: deskmesh_net::config_dir(),
        port: options.port,
        device: device_info(),
        discovery: options.discovery,
    }
}

/// Accepts "1.2.3.4", "1.2.3.4:5000" or "host-name[:port]".
pub async fn resolve(address: &str) -> Result<SocketAddr> {
    let has_port = address
        .rsplit_once(':')
        .is_some_and(|(_, port)| port.parse::<u16>().is_ok());
    let full = if has_port {
        address.to_string()
    } else {
        format!("{address}:{DEFAULT_PORT}")
    };
    tokio::net::lookup_host(&full)
        .await?
        .find(SocketAddr::is_ipv4)
        .ok_or_else(|| format!("could not find {address}").into())
}

fn show_id() -> Result<()> {
    let dir = deskmesh_net::config_dir();
    let identity = Identity::load_or_create(&dir)?;
    println!("Name:          {}", device_name());
    println!("Device ID:     {}", identity.id.to_hex());
    println!("Short ID:      {}", identity.id);
    println!("Config folder: {}", dir.display());
    Ok(())
}

fn show_peers() -> Result<()> {
    let store = TrustStore::load(&TrustStore::path_in(&deskmesh_net::config_dir()))?;
    if store.peers.is_empty() {
        println!("No paired devices.");
    }
    for peer in &store.peers {
        let addresses: Vec<String> = peer.addresses.iter().map(ToString::to_string).collect();
        println!(
            "{}  {} ({})  {}",
            peer.id,
            peer.name,
            peer.os,
            addresses.join(", ")
        );
    }
    Ok(())
}

fn forget(prefix: &str) -> Result<()> {
    let path = TrustStore::path_in(&deskmesh_net::config_dir());
    let mut store = TrustStore::load(&path)?;
    let wanted = prefix.replace(' ', "").to_uppercase();
    let matches: Vec<_> = store
        .peers
        .iter()
        .filter(|p| p.id.to_hex().starts_with(&wanted))
        .map(|p| p.id)
        .collect();
    match matches.as_slice() {
        [id] => {
            let peer = store.remove(id).expect("matched peer exists");
            store.save(&path)?;
            println!(
                "Forgot {} ({}). A running DeskMesh picks this up after a restart.",
                peer.name, peer.id
            );
            Ok(())
        }
        [] => Err(format!("no paired device has an ID starting with {prefix}").into()),
        _ => Err(format!("more than one paired device matches {prefix}; give more digits").into()),
    }
}

async fn discover(seconds: u64) -> Result<()> {
    let options = Options {
        port: 0,
        exit_after: None,
        discovery: true,
        auto_accept: false,
        kvm: false,
        layout: Vec::new(),
    };
    let (node, mut events) = Node::start(node_config(&options))?;
    println!("Looking for DeskMesh devices for {seconds} s...");
    let mut seen = HashSet::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(seconds);
    while let Ok(Some(event)) = tokio::time::timeout_at(deadline, events.recv()).await {
        if let NodeEvent::Discovered { found, paired } = event
            && seen.insert(found.id)
        {
            let addresses: Vec<String> = found.addresses.iter().map(ToString::to_string).collect();
            println!(
                "{}  {} ({})  {}{}",
                found.id,
                found.name,
                found.os,
                addresses.join(", "),
                if paired { "  [paired]" } else { "" }
            );
        }
    }
    if seen.is_empty() {
        println!(
            "None found. Check that DeskMesh runs on the other device and both are on the same network."
        );
    }
    node.finish().await;
    Ok(())
}

/// Runs until Ctrl+C or `--exit-after`, printing what happens. With
/// `pair_with`, pairs with that device first.
async fn stay_online(options: &Options, pair_with: Option<SocketAddr>) -> Result<()> {
    let (node, events) = Node::start(node_config(options))?;
    let started = Instant::now();
    println!(
        "DeskMesh is running as \"{}\" ({}). Press Ctrl+C to stop.",
        device_name(),
        node.id()
    );
    if let Some(addr) = pair_with {
        let pairing = node.clone();
        tokio::spawn(async move {
            match pairing.pair(addr).await {
                Ok(peer) => println!("Paired with {} ({}).", peer.name, peer.id),
                Err(e) => println!("Pairing with {addr} failed: {e}"),
            }
        });
    }

    let layout = apply_layout(&node, &options.layout)?;
    let (kvm, mut events) = start_sharing(&node, events, layout, options.kvm, options.auto_accept)?;
    let layout_path = Layout::path_in(&deskmesh_net::config_dir());
    let my_name = device_info().name;

    let deadline = options.exit_after.map(|d| tokio::time::Instant::now() + d);
    let mut seen = HashSet::new();
    loop {
        tokio::select! {
            event = events.recv() => match event {
                Some(KvmEvent::Node(event)) => {
                    if let NodeEvent::Connected { id, device, .. } = &event {
                        let mut layout = Layout::load(&layout_path, node.id(), &my_name)?;
                        if layout.include(*id, &device.name) {
                            layout.save(&layout_path)?;
                            if let Some(kvm) = &kvm {
                                kvm.set_layout(layout.edges(&node.id()));
                            }
                            share_layout(&node, &layout);
                        } else {
                            send_layout(&node, id, &layout);
                        }
                    }
                    print_event(event, started, options.auto_accept, &mut seen);
                }
                Some(KvmEvent::PeerArrangement { version, places, .. }) => {
                    let mut layout = Layout::load(&layout_path, node.id(), &my_name)?;
                    if layout.adopt(version, &places) {
                        settle_layout(&node, &mut layout, &my_name);
                        layout.save(&layout_path)?;
                        if let Some(kvm) = &kvm {
                            kvm.set_layout(layout.edges(&node.id()));
                        }
                        share_layout(&node, &layout);
                        println!("[{:7.2}s] layout updated by the other computer", started.elapsed().as_secs_f64());
                    }
                }
                Some(KvmEvent::PeerPlacement { version, places, .. }) => {
                    let mut layout = Layout::load(&layout_path, node.id(), &my_name)?;
                    if layout.adopt_details(version, &places) {
                        layout.save(&layout_path)?;
                        share_layout(&node, &layout);
                    }
                }
                // Only the window draws and lines up screens at real size.
                Some(KvmEvent::Desk { .. } | KvmEvent::PeerSize { .. }) => {}
                Some(KvmEvent::Mode(mode)) => print_mode(&node, mode, started),
                Some(KvmEvent::PeerStatus(id, status)) => println!("status of {id}: {status:?}"),
                Some(KvmEvent::Notice(Some(text))) => println!("[{:7.2}s] NOTICE {text}", started.elapsed().as_secs_f64()),
                Some(KvmEvent::Info(text) | KvmEvent::Log(text)) => println!("[{:7.2}s] {text}", started.elapsed().as_secs_f64()),
                Some(KvmEvent::ClipboardStatus(..)) => {}
                Some(KvmEvent::Notice(None)) => println!("[{:7.2}s] notice cleared", started.elapsed().as_secs_f64()),
                None => break,
            },
            () = sleep_until(deadline) => break,
            _ = tokio::signal::ctrl_c() => break,
        }
    }
    node.finish().await;
    Ok(())
}

/// Starts keyboard and mouse sharing, or, if it is turned off or not
/// permitted, just passes the network events through.
pub fn start_sharing(
    node: &Node,
    events: mpsc::UnboundedReceiver<NodeEvent>,
    layout: std::collections::HashMap<Edge, deskmesh_net::DeviceId>,
    enabled: bool,
    test_mode: bool,
) -> Result<(Option<Kvm>, mpsc::UnboundedReceiver<KvmEvent>)> {
    if enabled && deskmesh_platform::permissions().all_granted() {
        let settings = crate::settings::Settings::load();
        let options = KvmOptions {
            layout,
            include_injected: false,
            clipboard: true,
            test_mode,
            swap_ctrl_cmd: settings.swap_ctrl_cmd,
            pointer_speed: settings.pointer_speed(),
            edge_delay: if test_mode {
                Duration::ZERO
            } else {
                settings.edge_delay()
            },
            reverse_scroll: settings.reverse_scroll,
            arrival_guard: if test_mode {
                Duration::ZERO
            } else {
                deskmesh_core::ARRIVAL_GUARD
            },
        };
        let (kvm, out) = Kvm::start(node.clone(), events, options)?;
        return Ok((Some(kvm), out));
    }
    if enabled {
        println!(
            "Keyboard and mouse sharing is off: DeskMesh needs Accessibility and Input \
             Monitoring permission. Run 'deskmesh spike permissions'."
        );
    }
    let (tx, out) = mpsc::unbounded_channel();
    let mut events = events;
    let node = node.clone();
    tokio::spawn(async move {
        while let Some(event) = events.recv().await {
            if let NodeEvent::Session {
                id,
                msg: Session::Arrangement { version, places },
            } = &event
            {
                let _ = tx.send(KvmEvent::PeerArrangement {
                    id: *id,
                    version: *version,
                    places: places.clone(),
                });
                continue;
            }
            // Nothing here can act on another computer's input, so say so
            // rather than let that computer's pointer vanish.
            if let NodeEvent::Session {
                id,
                msg: Session::Enter { .. } | Session::Jump { .. },
            } = &event
            {
                let granted = deskmesh_platform::permissions();
                let reason = if !enabled {
                    Refusal::Paused
                } else if cfg!(target_os = "linux") {
                    Refusal::UnsupportedDesktop
                } else {
                    Refusal::NoPermission {
                        accessibility_missing: !granted.accessibility,
                        input_monitoring_missing: !granted.input_monitoring,
                    }
                };
                node.send(id, Session::Refused { reason });
                continue;
            }
            let _ = tx.send(KvmEvent::Node(event));
        }
    });
    Ok((None, out))
}

/// Sends one peer the map of where every computer sits.
pub fn send_layout(node: &Node, id: &deskmesh_net::DeviceId, layout: &Layout) {
    node.send(
        id,
        Session::Arrangement {
            version: layout.version,
            places: layout.to_wire(),
        },
    );
    node.send(
        id,
        Session::Placement {
            version: layout.version,
            places: layout.details_to_wire(),
        },
    );
}

/// Tells one peer how big this computer's desktop really is.
pub fn send_size(
    node: &Node,
    id: &deskmesh_net::DeviceId,
    (width_mm, height_mm, measured): (f64, f64, bool),
) {
    node.send(
        id,
        Session::Size {
            width_mm: width_mm as f32,
            height_mm: height_mm as f32,
            measured,
        },
    );
}

/// Sends the map to every connected computer. They pass on what is new to them,
/// so this also reaches computers not connected to this one.
pub fn share_layout(node: &Node, layout: &Layout) {
    for connection in node.connections() {
        send_layout(node, &connection.id, layout);
    }
}

/// A map from elsewhere may not know about this computer or the ones paired
/// with it, even if they're offline, so they join it.
pub fn settle_layout(node: &Node, layout: &mut Layout, my_name: &str) {
    layout.include(node.id(), my_name);
    for peer in node.peers() {
        layout.include(peer.id, &peer.name);
    }
}

/// Saves any `--left/--right/--top/--bottom` choices and returns the
/// layout to use.
pub fn apply_layout(
    node: &Node,
    choices: &[(Edge, String)],
) -> Result<std::collections::HashMap<Edge, deskmesh_net::DeviceId>> {
    let path = Layout::path_in(&deskmesh_net::config_dir());
    let mut layout = Layout::load(&path, node.id(), &device_info().name)?;
    let peers = node.peers();
    for (edge, wanted) in choices {
        let digits = wanted.replace(' ', "").to_uppercase();
        let matches: Vec<_> = peers
            .iter()
            .filter(|p| p.name.eq_ignore_ascii_case(wanted) || p.id.to_hex().starts_with(&digits))
            .collect();
        let [peer] = matches.as_slice() else {
            let names: Vec<String> = peers
                .iter()
                .map(|p| format!("{} ({})", p.name, p.id))
                .collect();
            return Err(format!(
                "\"{wanted}\" matches {} paired devices. Paired: {}",
                matches.len(),
                if names.is_empty() {
                    "none".to_string()
                } else {
                    names.join(", ")
                }
            )
            .into());
        };
        layout.set_beside(node.id(), *edge, peer.id, &peer.name);
        println!("Layout: {} is {}.", peer.name, edge_words(*edge));
    }
    if !choices.is_empty() {
        layout.save(&path)?;
    }
    Ok(layout.edges(&node.id()))
}

fn edge_words(edge: Edge) -> &'static str {
    match edge {
        Edge::Left => "to the left",
        Edge::Right => "to the right",
        Edge::Top => "above",
        Edge::Bottom => "below",
    }
}

fn print_mode(node: &Node, mode: Mode, started: Instant) {
    let t = started.elapsed().as_secs_f64();
    let name = |id: deskmesh_net::DeviceId| {
        node.peers()
            .into_iter()
            .find(|p| p.id == id)
            .map_or_else(|| id.to_string(), |p| p.name)
    };
    match mode {
        Mode::Local => println!("[{t:7.2}s] using this computer's own keyboard and mouse"),
        Mode::Sending(id) => println!("[{t:7.2}s] now controlling {}", name(id)),
        Mode::Receiving(id) => println!("[{t:7.2}s] {} is controlling this computer", name(id)),
    }
}

async fn sleep_until(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

fn print_event(
    event: NodeEvent,
    started: Instant,
    auto_accept: bool,
    seen: &mut HashSet<deskmesh_net::DeviceId>,
) {
    let t = started.elapsed().as_secs_f64();
    match event {
        // Machine-readable so tests can find the port.
        NodeEvent::Listening { addr, .. } => println!("LISTENING {addr}"),
        NodeEvent::Discovered { found, paired } => {
            if seen.insert(found.id) {
                let state = if paired { "paired" } else { "not paired" };
                println!(
                    "[{t:7.2}s] found {} ({}, {state}) at {:?}",
                    found.name, found.os, found.addresses
                );
            }
        }
        NodeEvent::Connected { id, device, addr } => {
            println!("[{t:7.2}s] CONNECTED {} ({id}) at {addr}", device.name);
        }
        NodeEvent::Disconnected { id, name, reason } => {
            println!("[{t:7.2}s] DISCONNECTED {name} ({id}): {reason}");
        }
        NodeEvent::PairingRequest(prompt) => {
            tokio::spawn(answer(prompt, auto_accept));
        }
        NodeEvent::Paired { peer } => println!("[{t:7.2}s] PAIRED {} ({})", peer.name, peer.id),
        NodeEvent::Warning(message) => println!("[{t:7.2}s] warning: {message}"),
        NodeEvent::Forgotten { id } => println!("[{t:7.2}s] FORGOTTEN by {id}"),
        NodeEvent::Lost { id } => println!("[{t:7.2}s] gone: {id}"),
        NodeEvent::Session { .. }
        | NodeEvent::Motion { .. }
        | NodeEvent::Clipboard { .. }
        | NodeEvent::Video { .. } => {}
    }
}

async fn answer(prompt: PairingPrompt, auto_accept: bool) {
    let direction = if prompt.incoming {
        "wants to pair"
    } else {
        "pairing"
    };
    println!(
        "\n{} ({}) {direction}. Pairing code: {}",
        prompt.device.name, prompt.device.os, prompt.code
    );
    if auto_accept {
        println!("--test-auto-accept is on, so the code is accepted without asking.");
        prompt.answer(true);
        return;
    }
    print!("Does {} show the same code? [y/N] ", prompt.device.name);
    let _ = std::io::stdout().flush();
    let line = tokio::task::spawn_blocking(|| {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line).map(|_| line)
    })
    .await;
    let yes = matches!(line, Ok(Ok(ref l)) if matches!(l.trim(), "y" | "Y" | "yes" | "Yes"));
    prompt.answer(yes);
}

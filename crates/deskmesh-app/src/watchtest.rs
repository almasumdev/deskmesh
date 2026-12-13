//! `deskmesh watch-test DIR [WINDOW]`: captures this computer's main screen,
//! or one window, for a few seconds, compresses and decompresses every
//! picture, and saves the last one as a PNG, with timings. Opens no window.
//! `deskmesh watch-test windows` prints the windows that could be watched.
//! With `software` in place of a window, OpenH264 compresses even where the
//! video hardware could.

use std::error::Error;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use deskmesh_watch::{
    Capture, CaptureOptions, CaptureTarget, Settings, VideoDecoder, VideoEncoder,
};

const RUN_FOR: Duration = Duration::from_secs(4);
const NO_PERMISSION: &str =
    "no permission to record the screen (macOS: Privacy & Security, Screen Recording)";

/// Prints what the Watch page on another computer would list.
pub fn list() -> Result<(), Box<dyn Error>> {
    if !deskmesh_watch::capture::has_permission() {
        return Err(NO_PERMISSION.into());
    }
    for w in deskmesh_watch::list_windows()? {
        println!(
            "{:>10}  {}×{}  {} · {}",
            w.id, w.width, w.height, w.app, w.title
        );
    }
    Ok(())
}

/// `window` is a window's number, or words in its app or title.
pub fn run(dir: &str, window: Option<&str>, software: bool) -> Result<(), Box<dyn Error>> {
    if !deskmesh_watch::capture::has_permission() {
        return Err(NO_PERMISSION.into());
    }
    let screens = deskmesh_platform::screens()?;
    let screen = screens
        .iter()
        .find(|s| s.primary)
        .or(screens.first())
        .ok_or("no screen")?;
    let target = match window {
        None => CaptureTarget::Screen {
            origin: (screen.x, screen.y),
        },
        Some(wanted) => {
            let wanted = wanted.to_lowercase();
            let found = deskmesh_watch::list_windows()?
                .into_iter()
                .find(|w| {
                    w.id.to_string() == wanted
                        || w.app.to_lowercase().contains(&wanted)
                        || w.title.to_lowercase().contains(&wanted)
                })
                .ok_or("no such window (see `deskmesh watch-test windows`)")?;
            println!("watching {} · {} ({})", found.app, found.title, found.id);
            CaptureTarget::Window(found.id)
        }
    };
    let options = CaptureOptions {
        target,
        scale: screens.iter().map(|s| s.scale).fold(1.0, f64::max),
        max_size: (1920, 1080),
        fps: 30,
        show_pointer: true,
    };
    let (tx, rx) = mpsc::sync_channel(2);
    let capture = Capture::start(
        &options,
        Box::new(move |picture| {
            let _ = tx.try_send((Instant::now(), picture));
        }),
    )?;
    let settings = Settings {
        bitrate: 6_000_000,
        fps: 30.0,
    };
    let mut encoder = if software {
        VideoEncoder::software(settings)?
    } else {
        VideoEncoder::new(settings)?
    };
    let mut decoder = VideoDecoder::new()?;
    let (mut frames, mut bytes, mut encode_time, mut decode_time) =
        (0u32, 0usize, Duration::ZERO, Duration::ZERO);
    let mut last = None;
    let start = Instant::now();
    while start.elapsed() < RUN_FOR {
        let Ok((_, picture)) = rx.recv_timeout(Duration::from_millis(500)) else {
            continue;
        };
        let t = Instant::now();
        let Some(encoded) = encoder.encode(&picture, frames == 0)? else {
            continue;
        };
        encode_time += t.elapsed();
        bytes += encoded.data.len();
        let t = Instant::now();
        if let Some(rgb) = decoder.decode(&encoded.data)? {
            last = Some(rgb);
        }
        decode_time += t.elapsed();
        frames += 1;
    }
    drop(capture);
    let rgb = last.ok_or("no pictures came (the screen may not have changed)")?;
    std::fs::create_dir_all(dir)?;
    let path = std::path::Path::new(dir).join("watch-test.png");
    let mut png = png::Encoder::new(
        std::io::BufWriter::new(std::fs::File::create(&path)?),
        rgb.width as u32,
        rgb.height as u32,
    );
    png.set_color(png::ColorType::Rgb);
    png.set_depth(png::BitDepth::Eight);
    png.write_header()?.write_image_data(&rgb.pixels)?;
    let n = frames.max(1);
    println!(
        "{frames} pictures of {}×{} in {:.1} s; {} encode {:.1} ms, decode {:.1} ms each; {:.2} Mb/s; saved {}",
        rgb.width,
        rgb.height,
        RUN_FOR.as_secs_f64(),
        encoder.kind(),
        encode_time.as_secs_f64() * 1000.0 / f64::from(n),
        decode_time.as_secs_f64() * 1000.0 / f64::from(n),
        bytes as f64 * 8.0 / RUN_FOR.as_secs_f64() / 1e6,
        path.display()
    );
    Ok(())
}

/// `deskmesh watch-test net`: two DeskMesh nodes on this computer, one
/// watching the other's main screen over the network for a few seconds.
pub fn run_net() -> Result<(), Box<dyn Error>> {
    tokio::runtime::Runtime::new()?.block_on(net_async())
}

async fn net_async() -> Result<(), Box<dyn Error>> {
    use std::net::SocketAddr;
    use std::sync::{Arc, Mutex};

    use deskmesh_net::{Node, NodeConfig, NodeEvent};

    use crate::watch::{Target, ViewerUpdate, WatchHub, quality_for};

    if !deskmesh_watch::capture::has_permission() {
        return Err("no permission to record the screen".into());
    }
    let root = std::env::temp_dir().join(format!("deskmesh-watchtest-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let device = crate::netcmd::device_info();
    let primary = device.screens.iter().position(|s| s.primary).unwrap_or(0) as u32;

    #[derive(Default)]
    struct Seen {
        pictures: u32,
        size: (u32, u32),
        stats: Vec<String>,
        ended: Option<String>,
        first_at: Option<Duration>,
    }
    let seen = Arc::new(Mutex::new(Seen::default()));
    let started = Instant::now();
    let mut hubs = Vec::new();
    let mut nodes = Vec::new();
    for name in ["watcher", "watched"] {
        let (node, mut events) = Node::start(NodeConfig {
            dir: root.join(name),
            port: 0,
            device: device.clone(),
            discovery: false,
        })?;
        let seen = Arc::clone(&seen);
        let hub = WatchHub::new(
            node.clone(),
            device.screens.clone(),
            Arc::new(move |_, update| {
                let mut seen = seen.lock().unwrap();
                match update {
                    ViewerUpdate::Picture(buffer) => {
                        seen.pictures += 1;
                        seen.size = (buffer.width(), buffer.height());
                        seen.first_at.get_or_insert(started.elapsed());
                    }
                    ViewerUpdate::Stats {
                        fps,
                        kbps,
                        round_trip,
                    } => seen
                        .stats
                        .push(format!("{fps:.0} fps {kbps} kb/s {round_trip:?}")),
                    ViewerUpdate::Ended(reason) => seen.ended = Some(reason),
                }
            }),
        );
        let events_hub = Arc::clone(&hub);
        tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                match event {
                    NodeEvent::PairingRequest(prompt) => prompt.answer(true),
                    other => {
                        let _ = events_hub.on_event(other);
                    }
                }
            }
        });
        hubs.push(hub);
        nodes.push(node);
    }
    let (watcher, watched) = (&nodes[0], &nodes[1]);
    let addr = SocketAddr::from(([127, 0, 0, 1], watched.local_addr()?.port()));
    watcher.pair(addr).await?;
    let t = Instant::now();
    while !watcher.is_connected(&watched.id()) && t.elapsed() < Duration::from_secs(5) {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    if !watcher.can_watch(&watched.id()) {
        return Err("connected, but Watch isn't offered".into());
    }
    hubs[0].ask_for_windows(&watched.id());
    let t = Instant::now();
    while hubs[0].windows_of(&watched.id()).is_none() && t.elapsed() < Duration::from_secs(5) {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let windows = hubs[0]
        .windows_of(&watched.id())
        .ok_or("the window list didn't come")?;
    println!("{} windows listed in {:?}", windows.len(), t.elapsed());
    let asked = started.elapsed();
    let watch = hubs[0].watch(
        watched.id(),
        Target::Screen(primary),
        quality_for(30, 6000, true),
    );
    tokio::time::sleep(Duration::from_secs(3)).await;
    hubs[0].set_quality(watch, quality_for(15, 2000, false));
    tokio::time::sleep(Duration::from_secs(3)).await;
    hubs[0].stop(watch);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let screen_pictures = seen.lock().unwrap().pictures;

    // Then the first window listed, if any.
    let window = windows.first().map(|w| {
        let watch = hubs[0].watch(
            watched.id(),
            Target::Window(w.id),
            quality_for(30, 4000, false),
        );
        (watch, format!("{} · {}", w.app, w.title))
    });
    if let Some((watch, _)) = &window {
        tokio::time::sleep(Duration::from_secs(2)).await;
        hubs[0].stop(*watch);
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    for node in &nodes {
        node.finish().await;
    }
    let _ = std::fs::remove_dir_all(&root);
    let seen = seen.lock().unwrap();
    println!(
        "{screen_pictures} pictures of the screen, first {:?} after asking; ended: {:?}",
        seen.first_at.map(|t| t.saturating_sub(asked)),
        seen.ended
    );
    for line in &seen.stats {
        println!("  {line}");
    }
    if let Some((_, name)) = &window {
        println!(
            "{} pictures of the window {name}, the last {}×{}",
            seen.pictures - screen_pictures,
            seen.size.0,
            seen.size.1,
        );
    }
    if screen_pictures == 0 {
        return Err("no pictures arrived".into());
    }
    if window.is_some() && seen.pictures == screen_pictures {
        return Err("no pictures of the window arrived".into());
    }
    Ok(())
}

/// `deskmesh watch-test viewer DIR`: opens a real Watch window on this
/// computer, watching its own main screen through a second node in this
/// process, then resizes and zooms it by script and saves a screenshot of the
/// whole desktop after each step, with the window's size. About 20 seconds.
pub fn run_viewer(dir: &str) -> Result<(), Box<dyn Error>> {
    use std::net::SocketAddr;
    use std::sync::Arc;

    use deskmesh_net::{Node, NodeConfig, NodeEvent};
    use slint::ComponentHandle;

    use crate::watch::{Target, WatchHub};

    if !deskmesh_watch::capture::has_permission() {
        return Err("no permission to record the screen".into());
    }
    std::fs::create_dir_all(dir)?;
    let runtime = tokio::runtime::Runtime::new()?;
    let root = std::env::temp_dir().join(format!("deskmesh-viewertest-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let device = crate::netcmd::device_info();
    let primary = device.screens.iter().position(|s| s.primary).unwrap_or(0);
    let picture = device
        .screens
        .get(primary)
        .map(|s| ((s.width * s.scale) as u32, (s.height * s.scale) as u32));
    let watched_id = runtime.block_on(async {
        let mut nodes = Vec::new();
        for name in ["watcher", "watched"] {
            let (node, mut events) = Node::start(NodeConfig {
                dir: root.join(name),
                port: 0,
                device: device.clone(),
                discovery: false,
            })?;
            let hub = if name == "watcher" {
                crate::viewers::start(node.clone(), device.screens.clone())
            } else {
                WatchHub::new(node.clone(), device.screens.clone(), Arc::new(|_, _| {}))
            };
            tokio::spawn(async move {
                while let Some(event) = events.recv().await {
                    match event {
                        NodeEvent::PairingRequest(prompt) => prompt.answer(true),
                        other => {
                            let _ = hub.on_event(other);
                        }
                    }
                }
            });
            nodes.push(node);
        }
        let (watcher, watched) = (&nodes[0], &nodes[1]);
        let addr = SocketAddr::from(([127, 0, 0, 1], watched.local_addr()?.port()));
        watcher.pair(addr).await?;
        let t = Instant::now();
        while !watcher.can_watch(&watched.id()) && t.elapsed() < Duration::from_secs(5) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        if !watcher.can_watch(&watched.id()) {
            return Err::<_, Box<dyn Error>>("the second node never offered Watch".into());
        }
        let id = watched.id();
        // Keep both nodes running for the rest of the test.
        std::mem::forget(nodes);
        Ok(id)
    })?;

    crate::viewers::watch_or_show(
        watched_id,
        "This Mac",
        Target::Screen(primary as u32),
        &crate::viewers::screen_label(&device.screens, primary),
    );
    let dir = dir.to_owned();
    let report = move |step: &str, dir: &str| {
        let Some(window) = crate::viewers::first_window() else {
            println!("{step}: no Watch window");
            return;
        };
        let size = window.window().size();
        let scale = window.window().scale_factor();
        let (w, h) = (size.width as f32 / scale, size.height as f32 / scale);
        let shape = picture.map_or(String::new(), |(pw, ph)| {
            let want = (w * ph as f32 / pw as f32) + 40.0;
            format!(
                ", height for the picture's shape {want:.0} (off by {:.0})",
                h - want
            )
        });
        println!(
            "{step}: window {w:.0} × {h:.0}, has picture {}, zoom {}{shape}",
            window.get_has_picture(),
            window.get_zoom()
        );
        let file = format!("{dir}/{step}.png");
        let _ = std::process::Command::new("screencapture")
            .args(["-x", &file])
            .status();
    };
    type Step = (u64, &'static str, fn(&crate::gui::WatchWindow));
    let steps: Vec<Step> = vec![
        (5000, "1-fit", |_| {}),
        (200, "resize", |w| {
            w.window().set_size(slint::LogicalSize::new(900.0, 800.0));
        }),
        (1800, "2-resized", |_| {}),
        (200, "zoom", |w| {
            w.set_zoom(4);
            w.invoke_zoom_changed();
        }),
        (1500, "3-zoom-200", |_| {}),
        (200, "narrow", |w| {
            w.set_zoom(0);
            w.invoke_zoom_changed();
            w.window().set_size(slint::LogicalSize::new(520.0, 480.0));
        }),
        (1800, "4-narrow", |_| {}),
        // The bar should go a moment after full screen starts, as the pointer
        // isn't on it, and the picture fill the screen.
        (200, "full screen", |w| {
            w.window().set_fullscreen(true);
        }),
        (2500, "5-full-screen", |_| {}),
        (200, "window again", |w| {
            w.window().set_fullscreen(false);
        }),
        (1800, "6-window-again", |_| {}),
    ];
    fn run_steps(
        steps: Vec<Step>,
        index: usize,
        dir: String,
        report: impl Fn(&str, &str) + Copy + 'static,
    ) {
        let Some(&(wait, name, action)) = steps.get(index) else {
            let _ = slint::quit_event_loop();
            return;
        };
        slint::Timer::single_shot(Duration::from_millis(wait), move || {
            if let Some(window) = crate::viewers::first_window() {
                action(&window);
            }
            if name.starts_with(|c: char| c.is_ascii_digit()) {
                report(name, &dir);
            }
            run_steps(steps, index + 1, dir, report);
        });
    }
    run_steps(steps, 0, dir, report);
    // Stop even if something hangs.
    let stop = slint::Timer::default();
    stop.start(
        slint::TimerMode::SingleShot,
        Duration::from_secs(40),
        || {
            let _ = slint::quit_event_loop();
        },
    );
    slint::run_event_loop_until_quit()?;
    drop(runtime);
    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}

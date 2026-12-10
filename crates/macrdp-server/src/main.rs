mod config;
mod control;
mod display;
mod handler;
mod perf_stats;
mod shared_display;
mod tls;

use anyhow::{Context, Result};
use clap::Parser;
use config::{Cli, ServerConfig};
use display::MacDisplay;
use handler::MacInputHandler;
use ironrdp_server::{Credentials, RdpServer, Sessions, TlsIdentityCtx, gfx::GfxState};
use shared_display::SharedDisplay;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

#[tokio::main]
async fn main() -> Result<()> {
    // Started by ourselves to own one session's virtual display (see virtual_display.rs)
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some(macrdp_capture::virtual_display::HELPER_ARG) {
        macrdp_capture::virtual_display::run_helper(&args[2..]);
    }
    // Started by ourselves to read the current Accessibility state (see below)
    if args.get(1).map(String::as_str) == Some(CHECK_ACCESSIBILITY_ARG) {
        std::process::exit(if macrdp_input::check_accessibility_permission() { 0 } else { 1 });
    }

    // Started by its own login agent: the menu bar icon (see menubar.m)
    if args.get(1).map(String::as_str) == Some(MENU_BAR_ARG) {
        let socket = control::socket_path().and_then(|p| std::ffi::CString::new(p.into_os_string().into_encoded_bytes()).ok());
        // SAFETY: called on the main thread with a NUL-terminated path or null; never returns
        unsafe { macrdp_menubar_run(socket.as_ref().map_or(std::ptr::null(), |s| s.as_ptr())) };
    }

    let cli = Cli::parse();
    let config = ServerConfig::load(&cli)?;

    // Initialize logging — write to both stderr and file
    let log_level = config.log_level.as_deref().unwrap_or("info");
    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(log_level));

    // Append, so a restart (or crash) keeps the history; rotate at 10 MB
    let log_path = std::env::current_dir().unwrap_or_default().join("macrdp.log");
    if std::fs::metadata(&log_path).is_ok_and(|m| m.len() > 10 * 1024 * 1024) {
        let _ = std::fs::rename(&log_path, log_path.with_extension("log.1"));
    }
    let log_file = std::fs::OpenOptions::new().create(true).append(true).open(&log_path)?;

    use std::io::IsTerminal;
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;

    // Under launchd stderr goes to an ever-growing file; the log file is enough there
    let stderr_layer = std::io::stderr().is_terminal().then(|| tracing_subscriber::fmt::layer().with_writer(std::io::stderr));

    tracing_subscriber::registry()
        .with(env_filter)
        .with(stderr_layer)
        .with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(std::sync::Mutex::new(log_file))
        )
        .init();

    eprintln!("Log file: {}", log_path.display());

    let mut shown_config = config.clone();
    if shown_config.password.is_some() {
        shown_config.password = Some("<hidden>".into());
    }
    tracing::info!(config = ?shown_config, "macrdp server starting");

    // Ensure TLS certificates exist
    let (cert_path, key_path) =
        tls::ensure_tls_files(config.cert_path.as_deref(), config.key_path.as_deref())?;

    // Load TLS identity
    let tls_identity = TlsIdentityCtx::init_from_paths(&cert_path, &key_path)
        .context("Failed to load TLS certificate")?;
    let tls_acceptor = tls_identity
        .make_acceptor()
        .context("Failed to create TLS acceptor")?;

    // Check and request required macOS permissions
    check_permissions();
    restart_when_accessibility_granted();

    // Detect macOS display sizes:
    // - SCK logical: from ScreenCaptureKit SCDisplay, used for capture sizing
    // - CG logical: from CoreGraphics CGDisplay.bounds(), used for mouse mapping
    //   CGEvent operates in the CG coordinate space, so mouse mapping MUST use CG dimensions.
    let (sck_w, sck_h) = match macrdp_capture::detect_display_size() {
        Ok((w, h)) => {
            tracing::info!(width = w, height = h, "SCK logical display size");
            (w as u16, h as u16)
        }
        Err(e) => {
            tracing::warn!("Failed to detect SCK display size: {e}, defaulting to 1920x1080");
            (1920u16, 1080u16)
        }
    };
    let (cg_w, cg_h) = match macrdp_capture::detect_cg_display_size() {
        Ok((w, h)) => {
            tracing::info!(width = w, height = h, "CG logical display size (CGEvent coordinate space)");
            (w as u16, h as u16)
        }
        Err(e) => {
            tracing::warn!("Failed to detect CG display size: {e}, falling back to SCK size");
            (sck_w, sck_h)
        }
    };
    if sck_w != cg_w || sck_h != cg_h {
        tracing::warn!(
            sck_w, sck_h, cg_w, cg_h,
            "SCK and CG display sizes differ! Using CG for mouse mapping, SCK for capture."
        );
    }

    // Determine RDP desktop resolution (what we capture and send)
    let (width, height) = if config.width > 0 && config.height > 0 {
        (config.width as u16, config.height as u16)
    } else {
        (sck_w, sck_h)
    };

    // Parse quality setting
    let quality = match config.quality.as_deref() {
        Some("low_latency") => macrdp_encode::Quality::LowLatency,
        Some("balanced") => macrdp_encode::Quality::Balanced,
        _ => macrdp_encode::Quality::HighQuality, // default: best quality
    };

    // Parse encoder preference
    let encoder_pref = macrdp_encode::EncoderPreference::from_str_opt(config.encoder.as_deref());
    tracing::info!(?encoder_pref, "Encoder preference");

    // Parse chroma mode
    let mode_444 = config.chroma_mode.as_deref() == Some("avc444");
    tracing::info!(chroma_mode = config.chroma_mode.as_deref().unwrap_or("avc420"), mode_444, "Chroma mode");

    // Resolution: "auto", "WxH" (e.g. "3840x2160"), or legacy scale (e.g. "2")
    let res_mode = config.resolution.as_deref().unwrap_or("auto");
    let res_auto = res_mode == "auto";
    let (width, height) = if res_mode == "auto" {
        let scale = macrdp_capture::detect_display_scale().unwrap_or(1);
        tracing::info!(scale, width, height, "Resolution auto: display scale");
        (width * scale as u16, height * scale as u16)
    } else if let Some((w, h)) = res_mode.split_once('x').and_then(|(w, h)| {
        Some((w.parse::<u16>().ok()?, h.parse::<u16>().ok()?))
    }) {
        tracing::info!(w, h, "Resolution: explicit WxH");
        (w, h)
    } else if let Ok(scale) = res_mode.parse::<u32>() {
        let scale = scale.max(1).min(4);
        let (rw, rh) = (width as u32 * scale, height as u32 * scale);
        tracing::info!(scale, rw, rh, "Resolution: legacy hidpi_scale → {}x{}", rw, rh);
        (rw as u16, rh as u16)
    } else {
        tracing::warn!(res_mode, "Resolution: unrecognized, using logical");
        (width, height)
    };

    // Mouse coordinate mapping: RDP desktop coords → macOS logical coords
    // MouseCoordMapper maps proportionally: mac = rdp × logical ÷ rdp_desktop
    // Completely independent of capture/encode resolution.
    // Updated by MacDisplay::request_resize() when the client negotiates a
    // different resolution.
    let coord_mapper = handler::MouseCoordMapper::new(cg_w, cg_h, width, height);
    tracing::info!(
        rdp_w = width, rdp_h = height,
        cg_logical_w = cg_w, cg_logical_h = cg_h,
        sck_w, sck_h,
        "Display resolution configured"
    );

    // fixed_resolution = true when user explicitly set resolution (not "auto")
    let fixed_resolution = (config.width > 0 && config.height > 0) || !res_auto;

    // Bitrate override: convert Mbps to bps, or None for auto-calculate
    let bitrate_override = config.bitrate_mbps.map(|mbps| mbps * 1_000_000);

    // Create shared performance stats (enabled via --perf flag)
    let perf_stats = if cli.perf {
        tracing::info!("Performance statistics collection enabled (--perf)");
        Some(perf_stats::new_shared(true))
    } else {
        None
    };

    let bind_addr: SocketAddr = format!("0.0.0.0:{}", config.port).parse()?;

    // Set credentials — required for RDP authentication
    let (username, password) = match (&config.username, &config.password) {
        (Some(u), Some(p)) => (u.clone(), p.clone()),
        _ => {
            // Generate a random password from PID + timestamp entropy
            let seed = std::process::id() as u64
                ^ std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos() as u64;
            let random_pass: String = (0..8)
                .map(|i| {
                    let v = ((seed.wrapping_mul(6364136223846793005).wrapping_add(i * 1442695040888963407)) >> (i * 5 + 3)) % 36;
                    if v < 10 { (b'0' + v as u8) as char } else { (b'a' + (v - 10) as u8) as char }
                })
                .collect();
            let user = "macrdp".to_string();
            tracing::warn!("No credentials in config — using generated credentials:");
            println!("\n  ┌──────────────────────────────────┐");
            println!("  │  Username: {:<22}│", &user);
            println!("  │  Password: {:<22}│", &random_pass);
            println!("  └──────────────────────────────────┘\n");
            tracing::info!("Set [username] and [password] in ~/.config/macrdp/config.toml to use fixed credentials");
            (user, random_pass)
        }
    };
    let credentials = Credentials { username: username.clone(), password, domain: None };
    tracing::info!("Authentication configured for user: {}", username);

    // Several clients can be connected at once, to the same desktop. Each is
    // its own RdpServer (input handler, GFX state, capture, encoder, audio,
    // clipboard), so a slow or stuck client can't hold up another. They share
    // the display (shared_display.rs), the mouse mapping and the login.
    let shared_display = SharedDisplay::new();
    let sessions = Sessions::default();
    control::serve(sessions.clone(), shared_display.clone(), (width, height));
    let new_session = {
        let (config, perf_stats) = (config.clone(), perf_stats.clone());
        let pub_key = tls_identity.pub_key;
        move |peer: SocketAddr| -> RdpServer {
            let gfx_state = Arc::new(Mutex::new(GfxState::new(width, height, mode_444)));
            let input_handler = MacInputHandler::new(coord_mapper.clone());

            // Audio: this session's capture feeds this session's sound channel
            let shared_audio_tx = config.audio.enabled.then(macrdp_audio::new_shared_audio_tx);
            let sound_factory = shared_audio_tx.as_ref().map(|shared_tx| -> Box<dyn ironrdp_server::SoundServerFactory> {
                Box::new(macrdp_audio::MacAudioFactory::new(
                    shared_tx.clone(),
                    config.audio.sample_rate,
                    config.audio.channels,
                ))
            });
            let cliprdr_factory = config.clipboard.enabled.then(|| -> Box<dyn ironrdp_server::CliprdrServerFactory> {
                let temp_dir = dirs::cache_dir()
                    .unwrap_or_else(|| std::path::PathBuf::from("/tmp"))
                    .join("macrdp")
                    .join("clipboard");
                Box::new(macrdp_clipboard::MacClipboardFactory::new(temp_dir, config.clipboard.max_file_size_mb))
            });

            let show_cursor = config.show_cursor.unwrap_or(true);
            let display = MacDisplay::new(width, height, fixed_resolution, config.frame_rate, quality, encoder_pref, mode_444, show_cursor, bitrate_override, Arc::clone(&gfx_state), coord_mapper.clone(), shared_audio_tx, perf_stats.clone())
                .match_client_resolution(config.match_client_resolution.unwrap_or(true))
                .share_display(shared_display.join(peer))
                .max_frames_in_flight(config.max_frames_in_flight.unwrap_or(display::DEFAULT_MAX_FRAMES_IN_FLIGHT));

            // Hybrid security (NLA/CredSSP): Windows mstsc asks for the login before connecting
            let mut server = RdpServer::builder()
                .with_addr(bind_addr)
                .with_hybrid(tls_acceptor.clone(), pub_key.clone())
                .with_input_handler(input_handler)
                .with_display_handler(display)
                .with_sound_factory(sound_factory)
                .with_cliprdr_factory(cliprdr_factory)
                .build();
            server.set_gfx_state(gfx_state);
            server.set_credentials(Some(credentials.clone()));
            server
        }
    };

    let listener = tokio::net::TcpListener::bind(bind_addr).await.with_context(|| format!("can't listen on {bind_addr}"))?;
    tracing::info!(%bind_addr, "RDP server listening");
    tracing::info!("Connect using an RDP client (e.g., Windows mstsc or Microsoft Remote Desktop)");

    // Serve clients; on Ctrl-C print perf summary if enabled
    let runtime = tokio::runtime::Handle::current();
    let open_connections = Arc::new(());
    let result: Result<()> = loop {
        tokio::select! {
            accepted = listener.accept() => {
                let (stream, peer) = match accepted {
                    Ok(connection) => connection,
                    Err(e) => {
                        tracing::warn!("Couldn't accept a connection: {e}");
                        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                        continue;
                    }
                };
                // Counts connections still logging in too, so a flood of them can't exhaust the Mac
                if Arc::strong_count(&open_connections) > MAX_CLIENTS {
                    tracing::warn!(%peer, "Refusing connection: {MAX_CLIENTS} clients are connected already");
                    continue;
                }
                let (new_session, sessions, runtime) = (new_session.clone(), sessions.clone(), runtime.clone());
                let connection = Arc::clone(&open_connections);
                // A thread per client: the session's future isn't Send, and it encodes video inline
                let spawned = std::thread::Builder::new().name(format!("rdp {peer}")).spawn(move || {
                    runtime.block_on(async move { new_session(peer).run_session(stream, peer, &sessions).await });
                    drop(connection);
                });
                if let Err(e) = spawned {
                    tracing::warn!(%peer, "Couldn't start a session thread: {e}");
                }
            }
            _ = tokio::signal::ctrl_c() => {
                tracing::info!("Received Ctrl-C — shutting down");
                break Ok(());
            }
        }
    };

    if let Some(ps) = &perf_stats {
        ps.lock().unwrap().print_summary();
    }

    result
}

/// Asks a fresh copy of this executable for the Accessibility state
const CHECK_ACCESSIBILITY_ARG: &str = "--check-accessibility";
const MENU_BAR_ARG: &str = "--menu-bar";

/// Connections served at once (each captures and encodes the screen for itself)
const MAX_CLIENTS: usize = 6;

extern "C" {
    fn macrdp_menubar_run(socket_path: *const std::ffi::c_char) -> !;
}

/// macOS only applies Accessibility to a process started after it was granted,
/// so once the user allows it (e.g. from the prompt shown at install), restart
/// in place: same PID and arguments, so launchd doesn't notice.
///
/// AXIsProcessTrusted() caches its answer for the life of the process, so the
/// grant is detected by asking a short-lived child process instead.
fn restart_when_accessibility_granted() {
    if macrdp_input::check_accessibility_permission() {
        return;
    }
    let Ok(exe) = std::env::current_exe() else { return };
    std::thread::spawn(move || loop {
        std::thread::sleep(std::time::Duration::from_secs(2));
        let granted = std::process::Command::new(&exe)
            .arg(CHECK_ACCESSIBILITY_ARG)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if granted {
            tracing::info!("Accessibility granted — restarting to apply it");
            use std::os::unix::process::CommandExt;
            let err = std::process::Command::new(&exe).args(std::env::args().skip(1)).exec();
            tracing::error!("Restart after Accessibility grant failed: {err}");
            return;
        }
    });
}

/// Check and request all required macOS permissions at startup.
///
/// Note: `cargo run` produces unsigned debug binaries whose path/hash changes on
/// every recompile.  macOS TCC ties permissions to the exact binary identity, so
/// the preflight check may return `false` even after the user has granted access
/// to a previous build.  We therefore only warn (never auto-open Settings) and
/// continue — actual capture or input injection will fail at runtime with a clear
/// error if the permission is truly missing.
fn check_permissions() {
    tracing::info!("Checking macOS permissions...");
    let mut all_granted = true;

    // 1. Screen Recording
    if macrdp_capture::check_screen_recording_permission() {
        tracing::info!("[OK] Screen Recording permission granted");
    } else {
        all_granted = false;
        tracing::warn!("[!!] Screen Recording — preflight check returned false");
        // Trigger the system dialog (no-op if already granted to this binary)
        macrdp_capture::request_screen_recording_permission();
        tracing::warn!("     If capture fails: System Settings > Privacy & Security > Screen Recording");
        tracing::warn!("     Tip: debug builds change binary identity on each compile — re-authorize after rebuild");
    }

    // 2. Accessibility (required for keyboard/mouse injection)
    if macrdp_input::check_accessibility_permission() {
        tracing::info!("[OK] Accessibility permission granted");
    } else {
        all_granted = false;
        tracing::warn!("[!!] Accessibility — preflight check returned false");
        macrdp_input::request_accessibility_permission();
        tracing::warn!("     If input fails: System Settings > Privacy & Security > Accessibility");
    }

    if all_granted {
        tracing::info!("All permissions granted");
    } else {
        tracing::warn!("Some preflight checks failed — server will start anyway.");
        tracing::warn!("If you already granted permission, this is likely a debug-build identity change.");
    }
}

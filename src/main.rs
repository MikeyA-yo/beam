use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::Context;
use axum_server::tls_rustls::RustlsConfig;
use clap::{Parser, Subcommand};
use tracing_subscriber::EnvFilter;

use beam::hotspot::{self, Hotspot, Network};
use beam::session::{self, Lifetime};
use beam::share::{Added, Share};
use beam::{browser, config, net, server, update, upload};

/// Send files between this PC and your phone over the local network.
#[derive(Parser)]
#[command(name = "beam", version, args_conflicts_with_subcommands = true)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,

    /// Shared folder. Uploads land here and its files are offered for download.
    /// Defaults to ~/Downloads/Beam.
    #[arg(long)]
    dir: Option<PathBuf>,

    /// Port to listen on. If it is taken, the next few ports are tried.
    #[arg(long, default_value_t = 8080)]
    port: u16,

    /// Serve HTTPS with this PEM certificate chain.
    #[arg(long, requires = "tls_key", value_name = "PEM_FILE")]
    tls_cert: Option<PathBuf>,

    /// PEM private key for the TLS certificate.
    #[arg(long, requires = "tls_cert", value_name = "PEM_FILE")]
    tls_key: Option<PathBuf>,

    /// Don't open the QR code page in the browser at startup.
    #[arg(long)]
    no_open: bool,

    /// Turn this PC into a Wi-Fi hotspot and connect the phone straight to
    /// it: faster than going through a router, and no router needed.
    /// Windows only. It's turned off again when Beam stops.
    #[arg(long)]
    hotspot: bool,

    /// How long a phone stays connected after scanning, even if Beam
    /// restarts in between: 30m, 12h, 7d (at most). Beam remembers it for
    /// later runs. Default 24h. Use a short time on a PC that isn't yours.
    #[arg(long, value_name = "TIME", value_parser = session::parse_length)]
    session: Option<Duration>,

    /// Keep phones connected until you start Beam with --new-key, however
    /// long that is. Beam remembers it for later runs; --session turns
    /// expiry back on. Only on your own PC.
    #[arg(long, conflicts_with = "session")]
    no_expire: bool,

    /// Start over with a new QR code, so phones that scanned before have
    /// to scan again.
    #[arg(long)]
    new_key: bool,

    /// Files to offer to the phone, from anywhere on this PC (another
    /// drive, say). They're served from where they are, never copied.
    files: Vec<PathBuf>,
}

#[derive(Subcommand)]
enum Command {
    /// Download and install the newest version of Beam from GitHub. This
    /// is the only time Beam goes online, and only when you ask.
    Update {
        /// Only say whether a newer version is out; don't install it.
        #[arg(long)]
        check: bool,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("beam=info")),
        )
        .with_target(false)
        .without_time()
        .init();

    let cli = Cli::parse();
    update::remove_leftovers();
    if let Some(Command::Update { check }) = cli.command {
        return tokio::task::spawn_blocking(move || update::run(check))
            .await
            .context("the update stopped unexpectedly")?
            .map_err(|e| anyhow::anyhow!("Update failed: {e}"));
    }

    let tls = match cli.tls_cert.as_ref().zip(cli.tls_key.as_ref()) {
        Some((cert, key)) => Some(RustlsConfig::from_pem_file(cert, key).await.with_context(
            || {
                format!(
                    "could not load TLS certificate {} and key {}",
                    cert.display(),
                    key.display()
                )
            },
        )?),
        None => None,
    };
    let scheme = if tls.is_some() { "https" } else { "http" };

    let dir = match cli.dir {
        Some(d) => d,
        None => config::default_dir()?,
    };
    let shared = config::prepare_dir(&dir)?;
    let removed = upload::remove_stale_parts(&shared.canonical);
    if removed > 0 {
        tracing::info!("Removed {removed} unfinished upload(s) left by an earlier run.");
    }
    let wanted = if cli.no_expire {
        Some(Lifetime::Forever)
    } else {
        cli.session.map(Lifetime::For)
    };
    let key = session::load_or_create(
        session::default_path().as_deref(),
        wanted,
        cli.new_key,
        SystemTime::now(),
    );
    let token = key.token.clone();

    let listener = server::bind(cli.port).await?;
    let port = listener
        .local_addr()
        .context("could not read the listening address")?
        .port();

    let addresses = net::lan_candidates();
    let phone_urls = phone_urls(scheme, &addresses, port, &token);
    let local_url = session_url(scheme, Ipv4Addr::LOCALHOST, port, &token);
    // Exchanges the token for a cookie in this PC's browser, then shows /qr.
    let qr_page = format!("{local_url}&next=qr");
    let hotspot = Arc::new(Hotspot::new(session_url(
        scheme,
        hotspot::ADDRESS,
        port,
        &token,
    )));

    let network = if cli.hotspot {
        start_hotspot(hotspot.clone()).await
    } else {
        None
    };

    print_banner(&Banner {
        dir: &shared.display,
        port,
        requested_port: cli.port,
        phone_urls: &phone_urls,
        qr_page: &qr_page,
        local_url: &local_url,
        key: &key,
        new_key: cli.new_key,
        hotspot: network.as_ref().map(|n| (n, hotspot.beam_url())),
    });

    // Without a network there's nothing to scan yet; the page opens once
    // there is one.
    let mut open_later = None;
    if !cli.no_open {
        if phone_urls.is_empty() && network.is_none() {
            open_later = Some(qr_page.clone());
        } else if let Err(e) = browser::open(&qr_page) {
            println!("(Could not open the browser: {e}. Open the link above instead.)");
            println!();
        }
    }

    let mut state = server::AppState::new(token, shared)
        .with_phone_urls(phone_urls)
        .with_session(key.lifetime.cookie_max_age());
    state.hotspot = hotspot.clone();
    // Nothing is copied, so this is quick enough to do before serving.
    share_files(&state.share, &cli.files);
    tokio::spawn(follow_network(
        state.clone(),
        scheme,
        port,
        addresses,
        qr_page,
        open_later,
    ));
    let served = server::serve(listener, state, tls, shutdown_signal()).await;
    beam::picker::on_exit();

    // Even if serving failed: don't leave the PC's hotspot on.
    let turned_off = hotspot.turned_on_by_beam();
    let _ = tokio::task::spawn_blocking(move || hotspot.cleanup()).await;
    if turned_off {
        println!("Turned this PC's hotspot back off.");
    }
    served.context("server stopped unexpectedly")?;

    match key.left(SystemTime::now()) {
        _ if !key.saved => println!("Stopped. The QR code from this run no longer works."),
        None => {
            println!("Stopped. Your phone stays connected for next time");
            println!("(start Beam with --new-key to make a new QR code).");
        }
        Some(left) if !left.is_zero() => {
            println!(
                "Stopped. Start Beam again within {} and your phone stays connected",
                session::describe(left)
            );
            println!("(or start it with --new-key to make a new QR code).");
        }
        Some(_) => println!("Stopped. The QR code from this run no longer works."),
    }
    Ok(())
}

/// For `--hotspot`. A failure is explained and Beam carries on without it.
async fn start_hotspot(hotspot: Arc<Hotspot>) -> Option<Network> {
    println!();
    println!("Turning this PC into a Wi-Fi hotspot…");
    match tokio::task::spawn_blocking(move || hotspot.start()).await {
        Ok(Ok(network)) => {
            hotspot::log_on(&network);
            Some(network)
        }
        Ok(Err(e)) => {
            println!("Could not make a hotspot: {e}.");
            println!("Carrying on with the normal Wi-Fi connection instead.");
            None
        }
        Err(e) => {
            tracing::error!("hotspot task failed: {e}");
            None
        }
    }
}

fn session_url(scheme: &str, ip: Ipv4Addr, port: u16, token: &str) -> String {
    format!("{scheme}://{ip}:{port}/?t={token}")
}

fn phone_urls(scheme: &str, addresses: &[Ipv4Addr], port: u16, token: &str) -> Vec<String> {
    addresses
        .iter()
        .map(|ip| session_url(scheme, *ip, port, token))
        .collect()
}

/// Notices the PC moving to another network, or getting one at all, and
/// shows the new QR code here and on the QR page, so nobody has to restart
/// Beam. The server itself listens on every network already.
async fn follow_network(
    state: server::AppState,
    scheme: &'static str,
    port: u16,
    addresses: Vec<Ipv4Addr>,
    qr_page: String,
    mut open_later: Option<String>,
) {
    let mut settle = net::Settle::new(addresses.clone());
    let mut shown = net::main_address(&addresses);
    let mut stop = state.shutdown_signal();
    let mut tick = tokio::time::interval(net::CHECK_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = tick.tick() => {}
            _ = stop.changed() => return,
        }
        let Ok(seen) = tokio::task::spawn_blocking(net::lan_candidates).await else {
            continue;
        };
        let Some(now) = settle.observe(seen) else {
            continue;
        };
        tracing::debug!("this PC's addresses are now {now:?}");
        state
            .phone_urls
            .set(phone_urls(scheme, &now, port, &state.token));
        let main = net::main_address(&now);
        if main == shown {
            continue;
        }
        let was_offline = shown.is_none();
        shown = main;
        let Some(ip) = main else {
            println!();
            println!("This PC isn't connected to a network right now. Beam keeps running,");
            println!("and a new QR code appears here once it's connected again.");
            println!();
            continue;
        };
        let url = session_url(scheme, ip, port, &state.token);
        println!();
        if was_offline {
            println!("This PC is connected to a network now.");
        } else {
            println!("This PC is on a different network now, so the QR code has changed.");
            println!("Phones need to scan the new one, on the same Wi-Fi as this PC.");
        }
        println!();
        println!("Scan this with your phone's camera:");
        println!();
        print_qr(&url);
        println!();
        println!("  {url}");
        println!();
        match open_later.take() {
            Some(page) if browser::open(&page).is_ok() => {}
            _ => {
                println!("The bigger QR code in your browser has changed too:");
                println!("  {qr_page}");
                println!();
            }
        }
    }
}

struct Banner<'a> {
    dir: &'a std::path::Path,
    port: u16,
    requested_port: u16,
    phone_urls: &'a [String],
    qr_page: &'a str,
    local_url: &'a str,
    key: &'a session::Key,
    new_key: bool,
    /// The hotspot's network and the link for phones on it, if it's on.
    hotspot: Option<(&'a Network, &'a str)>,
}

fn print_qr(data: &str) {
    if let Err(e) = qr2term::print_qr(data) {
        println!("(could not draw the QR code: {e})");
    }
}

fn print_banner(b: &Banner) {
    println!();
    println!("Beam is running.");
    println!("Shared folder: {}", b.dir.display());
    if b.port != b.requested_port {
        println!(
            "Port {} was busy, using {} instead.",
            b.requested_port, b.port
        );
    }
    print_session(b);
    println!();

    if let Some((network, url)) = b.hotspot {
        // The band asked for; Windows may not get it (see the page's note).
        println!(
            "This PC is now a Wi-Fi hotspot (set to {}).",
            network.band.label()
        );
        println!();
        println!("1. On the phone, join the Wi-Fi network {:?}", network.ssid);
        println!("   with password {:?}, or scan this:", network.password);
        println!();
        print_qr(&hotspot::wifi_qr(&network.ssid, &network.password));
        println!();
        println!("2. Then scan this to open Beam:");
        println!();
        print_qr(url);
        println!();
        println!("  {url}");
        println!();
        println!("Both codes, bigger, in your browser:");
        println!("  {}", b.qr_page);
        if !b.phone_urls.is_empty() {
            println!();
            println!("A phone on the same Wi-Fi as this PC can use these instead:");
            for url in b.phone_urls {
                println!("  {url}");
            }
        }
    } else {
        match b.phone_urls.split_first() {
            Some((best, others)) => {
                println!("Scan this with your phone's camera:");
                println!();
                print_qr(best);
                println!();
                println!("  {best}");
                println!();
                println!("Bigger QR code in your browser, where you can also share another");
                println!("folder, or connect the phone directly for faster transfers:");
                println!("  {}", b.qr_page);
                if !others.is_empty() {
                    println!();
                    println!("If the phone can't open the link, try one of these instead:");
                    for url in others {
                        println!("  {url}");
                    }
                }
            }
            None => {
                println!("No local network address found. Is this PC connected to Wi-Fi?");
                println!("A QR code appears here once it is.");
                println!("On this PC only: {}", b.local_url);
            }
        }
    }

    println!();
    println!("Phone can't connect? Allow Beam through Windows Firewall (on public networks too");
    println!("when using this PC's hotspot), set the Wi-Fi profile to Private, or start Beam");
    println!("with --hotspot to connect the phone straight to this PC.");
    println!("Press Ctrl+C or close this window to stop.");
    println!();
}

fn print_session(b: &Banner) {
    if b.key.reused {
        println!("Same QR code as last time, so phones that scanned it are still connected.");
    } else if b.new_key {
        println!("New QR code: phones that scanned an older one need to scan again.");
    }
    match (b.key.lifetime, b.key.saved) {
        (Lifetime::Forever, true) => {
            println!("Phones stay connected until you start Beam with --new-key (--no-expire).");
            println!("(--session 24h turns expiry back on.)");
        }
        (Lifetime::Forever, false) => println!("Phones stay connected until Beam stops."),
        (Lifetime::For(length), true) => {
            let length = session::describe(length);
            println!("Phones stay connected for {length} after scanning, even if Beam restarts.");
            println!("(Change it with --session 7d, or --no-expire. Start over with --new-key.)");
        }
        (Lifetime::For(length), false) => {
            let length = session::describe(length);
            println!("Phones stay connected for {length} after scanning, until Beam stops.");
        }
    }
}

fn share_files(share: &Share, paths: &[PathBuf]) {
    for path in paths {
        match share.add_file(path) {
            Ok(Added::Shared(extra)) => {
                tracing::info!("Sharing {:?} from {}", extra.name, extra.display.display());
            }
            Ok(Added::InFolder(name)) => {
                tracing::info!("Sharing {name:?} (already in the shared folder)");
            }
            Ok(Added::AlreadyShared(_)) => {}
            Err(e) => tracing::warn!("Not shared: {e}"),
        }
    }
}

async fn shutdown_signal() {
    tokio::select! {
        () = ctrl_c() => {}
        () = window_closed() => {}
    }
}

async fn ctrl_c() {
    if let Err(e) = tokio::signal::ctrl_c().await {
        tracing::error!("could not listen for Ctrl+C: {e}");
        // Without a signal handler, keep serving rather than exit immediately.
        std::future::pending::<()>().await;
    }
}

/// Closing the console window is how most people stop Beam. Windows then
/// allows about 5 seconds, enough to finish up and turn the hotspot off.
#[cfg(windows)]
async fn window_closed() {
    match tokio::signal::windows::ctrl_close() {
        Ok(mut close) => {
            close.recv().await;
        }
        Err(e) => {
            tracing::debug!("could not listen for the window closing: {e}");
            std::future::pending::<()>().await;
        }
    }
}

#[cfg(not(windows))]
async fn window_closed() {
    std::future::pending::<()>().await;
}

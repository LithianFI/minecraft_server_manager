mod api;
mod auth;
mod backup;
mod ban;
mod config;
mod cloud;
mod cloud_api;
mod crash;
mod discord;
mod disk;
mod distribution;
mod files;
mod ftb;
mod instance;
mod instance_admin;
mod java;
mod layout;
mod metrics;
mod metrics_db;
mod players;
mod datapack_mgr;
mod mod_mgr;
mod modpack;
mod pack_update;
mod proton;
mod restart;
mod restore_new;
mod scheduler;
mod setup;
mod sse;
mod state;
mod update;
mod update_check;
mod verify;
mod whitelist;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::{
    Router,
    http::header,
    response::{Html, IntoResponse},
    routing::{get, post},
};
use tokio::sync::{Mutex, RwLock, broadcast};

use state::AppState;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const READ_TIMEOUT: Duration = Duration::from_secs(60);

const HTML: &str = include_str!("ui/index.html");
const CSS: &str = include_str!("ui/style.css");
const JS: &str = include_str!("ui/app.js");
const FAVICON: &str = include_str!("ui/favicon.svg");

async fn serve_css() -> impl IntoResponse {
    ([(header::CONTENT_TYPE, "text/css; charset=utf-8")], CSS)
}

async fn serve_js() -> impl IntoResponse {
    ([(header::CONTENT_TYPE, "application/javascript; charset=utf-8")], JS)
}

async fn serve_favicon() -> impl IntoResponse {
    ([(header::CONTENT_TYPE, "image/svg+xml")], FAVICON)
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::new(
                std::env::var("RUST_LOG").unwrap_or_else(|_| "info".into()),
            ),
        )
        .init();

    let global_config = match config::GlobalConfig::load_effective() {
        Ok(c) => c,
        Err(e) => {
            tracing::error!("Invalid configuration — {}", e);
            std::process::exit(1);
        }
    };
    let instances = config::discover_instances().await;

    tracing::info!("Discovered {} instance(s)", instances.len());

    let (log_tx, _) = broadcast::channel(2048);

    let metrics_db = metrics_db::MetricsDb::open().unwrap_or_else(|e| {
        tracing::error!("Failed to open metrics DB: {}. Stats will not be recorded.", e);
        // Create an in-memory fallback so the rest of the app still works
        metrics_db::MetricsDb::open_memory()
    });

    // Delete data older than 30 days on startup
    {
        let cutoff = chrono::Utc::now().timestamp() - 30 * 86400;
        metrics_db.cleanup_old(cutoff);
    }

    let discord_notify = Arc::new(RwLock::new(
        global_config.discord.as_ref().map(|d| d.notify.clone()).unwrap_or_default(),
    ));

    // No overall limit, since big downloads take a while; just don't wait on a dead connection
    let http_client = reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .build()
        .expect("failed to set up the HTTP client");

    let state = Arc::new(AppState {
        instances: RwLock::new(instances),
        processes: Mutex::new(Default::default()),
        log_tx,
        global_config,
        sessions: Default::default(),
        login_limiter: Default::default(),
        client_packs: Default::default(),
        discord_notify,
        http_client,
        metrics_db,
        disk_space: disk::read_space,
        cloud: cloud::Cloud::new(proton::ProtonCli::default()),
        low_disks: Default::default(),
    });

    let port = state
        .global_config
        .web
        .as_ref()
        .and_then(|w| w.port)
        .unwrap_or(8080);

    let app = pack_routes(Router::new())
        // Static assets
        .route("/", get(|| async { Html(HTML) }))
        .route("/style.css", get(serve_css))
        .route("/app.js", get(serve_js))
        .route("/login", get(auth::login_page))
        .route("/api/login", post(auth::login))
        .route("/api/logout", post(auth::logout))
        .route("/api/session", get(auth::session_info))
        // Server-sent events
        .route("/events", get(sse::sse_handler))
        // API
        .route("/api/instances", get(api::list_instances).post(api::add_instance))
        .route("/api/instances/{id}", axum::routing::delete(api::delete_instance))
        .route("/api/instances/{id}/duplicate", post(api::duplicate_instance))
        .route("/api/instances/{id}/logs", get(api::get_logs))
        .route("/api/instances/{id}/start", post(api::start_instance))
        .route("/api/instances/{id}/stop", post(api::stop_instance))
        .route("/api/instances/{id}/switch", post(api::switch_instance))
        .route("/api/instances/{id}/restart", post(api::restart_instance))
        .route("/api/instances/{id}/icon", get(api::get_server_icon))
        .route("/api/instances/{id}/cmd", post(api::send_command))
        .route("/api/instances/{id}/backups", get(api::list_backups).post(api::create_backup))
        .route("/api/instances/{id}/backups/{filename}/restore", post(api::restore_backup))
        .route("/api/instances/{id}/backups/{filename}/download", get(api::download_backup))
        .route("/api/instances/{id}/backups/{filename}/copy", post(api::copy_backup))
        .route("/api/instances/{id}/backups/{filename}", axum::routing::delete(api::delete_backup))
        .route("/api/cloud", get(cloud_api::status))
        .route("/api/cloud/login", post(cloud_api::login).delete(cloud_api::cancel_login))
        .route("/api/cloud/logout", post(cloud_api::logout))
        .route("/api/cloud/backups", get(cloud_api::list_backups))
        .route("/api/cloud/backups/{id}/{filename}/new-server", post(cloud_api::new_server))
        .route("/api/instances/{id}/backups/{filename}/upload", post(cloud_api::upload_backup))
        .route("/api/instances/{id}/cloud-backup", post(cloud_api::create_backup))
        .route("/api/backups", get(api::list_all_backups))
        .route("/api/backups/{id}/{filename}/new-server", post(api::new_server_from_backup))
        .route("/api/setup/restore-upload", post(api::new_server_from_upload))
        .route("/api/instances/{id}/mods", get(api::list_mods).post(api::scan_mods))
        .route("/api/instances/{id}/mods/updates", get(api::get_mod_updates))
        .route("/api/instances/{id}/mods/search", get(api::search_mods_for_instance))
        .route("/api/instances/{id}/mods/add", post(api::add_mod_to_instance))
        .route("/api/instances/{id}/mods/files/{filename}", axum::routing::delete(api::remove_mod))
        .route("/api/instances/{id}/mods/files/{filename}/enable", post(api::enable_mod))
        .route("/api/instances/{id}/mods/files/{filename}/disable", post(api::disable_mod))
        .route("/api/instances/{id}/datapacks", get(api::list_datapacks).post(api::scan_datapacks))
        .route("/api/instances/{id}/datapacks/updates", get(api::get_datapack_updates))
        .route("/api/instances/{id}/datapacks/search", get(api::search_datapacks_for_instance))
        .route("/api/instances/{id}/datapacks/add", post(api::add_datapack_to_instance))
        .route("/api/instances/{id}/update", get(api::get_update).post(api::start_update).delete(api::cancel_update))
        .route("/api/instances/{id}/update-version/mods", get(api::check_version_mods))
        .route("/api/instances/{id}/crash-report", get(api::get_crash_report))
        .route("/api/instances/{id}/files", get(api::list_files))
        .route("/api/instances/{id}/distribution", get(api::get_distribution).post(api::set_distribution))
        .route("/api/instances/{id}/distribution/mods", post(api::set_distribution_mod))
        .route("/api/instances/{id}/playerdata", get(api::list_player_data))
        .route("/api/instances/{id}/playerdata/{uuid}", get(api::read_player_data))
        .route("/api/instances/{id}/playerdata/{uuid}/move-to-spawn", post(api::move_player_to_spawn))
        .route("/api/instances/{id}/files/content", get(api::read_file).put(api::write_file))
        .route("/api/instances/{id}/modpack/versions", get(api::get_modpack_versions))
        .route("/api/instances/{id}/modpack/preview", get(api::preview_modpack_update))
        .route("/api/instances/{id}/modpack/ftb", post(api::set_ftb_pack))
        .route("/api/whitelist", get(api::get_whitelist).post(api::add_to_whitelist))
        .route("/api/whitelist/{name}", axum::routing::delete(api::remove_from_whitelist))
        .route("/api/bans/players", get(api::get_banned_players).post(api::ban_player))
        .route("/api/bans/players/{name}", axum::routing::delete(api::unban_player))
        .route("/api/bans/ips", get(api::get_banned_ips).post(api::ban_ip))
        .route("/api/bans/ips/{ip}", axum::routing::delete(api::unban_ip))
        .route("/api/instances/{id}/properties", get(api::get_properties).post(api::set_properties))
        .route("/api/instances/{id}/restart-config", get(api::get_restart_config).post(api::update_restart_config))
        .route("/api/setup/versions", get(api::get_loader_versions))
        .route("/api/setup/install-server", post(api::install_server))
        .route("/api/setup/import-modpack", post(api::import_modpack))
        .route("/api/java/installs", get(api::get_java_installs))
        .route("/api/instances/{id}/java-config", post(api::set_java_config))
        .route("/api/ftb/search", get(api::ftb_search))
        .route("/api/setup/import-ftb", post(api::import_ftb_pack))
        .route("/api/instances/{id}/disk-usage", get(api::get_disk_usage))
        .route("/api/instances/{id}/metrics", get(api::get_metrics_history))
        .route("/api/instances/{id}/player-stats", get(api::get_player_stats))
        .route("/api/instances/{id}/alerts-config", get(api::get_alerts_config).post(api::update_alerts_config))
        .route("/api/instances/{id}/schedules", get(api::get_schedules).post(api::add_schedule))
        .route("/api/instances/{id}/schedules/{name}", axum::routing::delete(api::delete_schedule))
        .route("/api/instances/{id}/players/{player}/kick", post(api::kick_player))
        .route("/api/instances/{id}/players/{player}/op",   post(api::op_player))
        .route("/api/instances/{id}/players/{player}/deop", post(api::deop_player))
        .route("/api/instances/{id}/backup-config", get(api::get_backup_config).post(api::update_backup_config))
        .route("/api/homepage", get(api::homepage_summary))
        .route("/api/discord-notify", get(api::get_discord_notify).post(api::update_discord_notify))
        .layer(axum::middleware::from_fn_with_state(state.clone(), auth::require_auth))
        .layer(axum::middleware::from_fn(auth::security_headers))
        .with_state(state.clone());

    auth::warn_if_open(&state);

    // Optional second port with only the player pages, safe to expose to the internet
    if let Some(pack_port) = state.global_config.web.as_ref().and_then(|w| w.pack_port) {
        let pack_app = pack_routes(Router::new())
            .layer(axum::middleware::from_fn(auth::security_headers))
            .with_state(state.clone());
        match tokio::net::TcpListener::bind(format!("0.0.0.0:{}", pack_port)).await {
            Ok(listener) => {
                tracing::info!("Player pages on port {}", pack_port);
                tokio::spawn(async move { let _ = axum::serve(listener, pack_app).await; });
            }
            Err(e) => tracing::error!("Couldn't open player port {}: {}", pack_port, e),
        }
    }

    let addr = format!("0.0.0.0:{}", port);
    tracing::info!("Listening on http://localhost:{}", port);

    restore_new::remove_leftover_uploads();
    backup::start_schedulers(state.clone());
    verify::start_monitor(state.clone());
    cloud::start_uploader(state.clone());
    restart::start_restart_schedulers(state.clone());
    scheduler::start_command_schedulers(state.clone());
    start_instance_watcher(state.clone());
    disk::start_monitor(state.clone());
    update_check::start_checker(state.clone());

    // Sync master whitelist and bans to all instance directories on startup
    {
        let wl = whitelist::read_master();
        whitelist::sync_all(&state, &wl).await;
        let players = ban::read_banned_players();
        let ips = ban::read_banned_ips();
        ban::sync_all(&state, &players, &ips).await;
    }

    if let Some(discord_cfg) = state.global_config.discord_bot().cloned() {
        discord::start_bot(state.clone(), discord_cfg);
    }

    // Only open a browser when run interactively — not under systemd or Docker
    if std::io::IsTerminal::is_terminal(&std::io::stdout()) {
        tokio::spawn(async move {
            tokio::time::sleep(tokio::time::Duration::from_millis(300)).await;
            if let Err(e) = open::that(format!("http://localhost:{}", port)) {
                tracing::warn!("Could not open browser: {}", e);
            }
        });
    }

    let listener = tokio::net::TcpListener::bind(&addr).await.unwrap();
    // Not axum's graceful shutdown: it would wait forever on open SSE (/events) streams
    tokio::select! {
        r = axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()) => r.unwrap(),
        _ = shutdown_signal(state.clone()) => {}
    }
}

/// Waits for Ctrl+C / SIGTERM (e.g. `docker stop`), then stops any running server
/// so the world is saved before MSM exits.
async fn shutdown_signal(state: Arc<AppState>) {
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("failed to install SIGTERM handler");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = sigterm.recv() => {}
    }

    use state::InstanceStatus::{Running, Starting};

    let running: Vec<String> = state.instances.read().await
        .iter()
        .filter(|(_, i)| matches!(i.status, Starting | Running))
        .map(|(id, _)| id.clone())
        .collect();
    if running.is_empty() {
        return;
    }

    tracing::info!("Shutdown requested — stopping running server(s) before exit…");
    for id in &running {
        let _ = instance::stop_instance(state.clone(), id).await;
    }

    for id in &running {
        if !instance::wait_until_stopped(&state, id).await {
            tracing::warn!("Timed out waiting for '{}' to stop; exiting anyway", id);
        }
    }
}

/// Public player pages: join page, packwiz files and downloads (token-protected).
fn pack_routes(router: Router<Arc<AppState>>) -> Router<Arc<AppState>> {
    router
        // Under /pack/ so it also loads on pack_port and without logging in
        .route("/pack/favicon.svg", get(serve_favicon))
        .route("/pack/{token}", get(distribution::pack_redirect))
        .route("/pack/{token}/", get(distribution::join_page))
        .route("/pack/{token}/{*rest}", get(distribution::pack_file))
}

fn start_instance_watcher(state: Arc<AppState>) {
    tokio::spawn(async move {
        let instances_dir = config::data_dir().join("instances");
        loop {
            tokio::time::sleep(tokio::time::Duration::from_secs(30)).await;

            let mut entries = match tokio::fs::read_dir(&instances_dir).await {
                Ok(e) => e,
                Err(_) => continue,
            };

            while let Ok(Some(entry)) = entries.next_entry().await {
                let path = entry.path();
                if !path.is_dir() { continue; }
                let id = path.file_name().unwrap().to_string_lossy().to_string();

                let already_known = state.instances.read().await.contains_key(&id);
                if already_known { continue; }

                if let Some((id, inst_state)) = config::load_instance_dir(&path).await {
                    let info = state::InstanceInfo::from(&inst_state);
                    state.instances.write().await.insert(id, inst_state);
                    let _ = state.log_tx.send(state::WsEvent::InstanceAdded { instance: info });
                }
            }
        }
    });
}

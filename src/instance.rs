use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;

use crate::metrics;
use crate::state::{AppState, DeathInfo, InstanceStatus, LogLine, ProcessHandle, WsEvent};

/// How long to wait for a server to save its world and exit after `stop`.
pub const STOP_TIMEOUT: Duration = Duration::from_secs(180);

/// Waits until the instance is no longer starting, running or stopping.
/// Returns false if it is still up after [`STOP_TIMEOUT`].
pub async fn wait_until_stopped(state: &AppState, instance_id: &str) -> bool {
    tokio::time::timeout(STOP_TIMEOUT, async {
        while state.instances.read().await.get(instance_id).is_some_and(|i| {
            matches!(i.status, InstanceStatus::Starting | InstanceStatus::Running | InstanceStatus::Stopping)
        }) {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    })
    .await
    .is_ok()
}

enum StartKind {
    Normal,
    /// Test start by an update, which itself holds the instance's file lock
    DuringUpdate,
    /// Only valid while the crashed run it belongs to is still the latest one
    AutoRestart { after_run: u64 },
}

/// A run that was cleared to start.
struct Run {
    id: u64,
    stdin_rx: mpsc::UnboundedReceiver<String>,
}

/// Marks the instance as starting. The check that nothing else is up and the status change
/// happen under one lock, so two starts can't both go ahead. The command channel is registered
/// at the same time, so a stop sent before the process is up still reaches it.
async fn claim_start(state: &AppState, instance_id: &str, kind: StartKind) -> Result<Run, String> {
    let run = {
        let mut instances = state.instances.write().await;
        for inst in instances.values() {
            if inst.status == InstanceStatus::Stopping {
                return Err(format!(
                    "Instance '{}' is still stopping. Try again once it has stopped.",
                    inst.config.instance.display_name.as_deref().unwrap_or(&inst.config.instance.name)
                ));
            }
            if matches!(inst.status, InstanceStatus::Starting | InstanceStatus::Running) {
                return Err(format!(
                    "Instance '{}' is already running. Stop it first.",
                    inst.config.instance.display_name.as_deref().unwrap_or(&inst.config.instance.name)
                ));
            }
        }
        let inst = instances
            .get_mut(instance_id)
            .ok_or_else(|| format!("Instance '{}' not found", instance_id))?;
        if matches!(kind, StartKind::AutoRestart { after_run } if after_run != inst.run_id) {
            return Err("it was started or changed in the meantime".to_string());
        }
        if !matches!(kind, StartKind::DuringUpdate) && inst.file_lock.try_lock().is_err() {
            return Err(FILES_IN_USE.to_string());
        }
        inst.run_id += 1;
        inst.status = InstanceStatus::Starting;
        inst.started_at = Some(chrono::Utc::now());
        inst.ready_at = None;
        inst.players.clear();
        inst.log_buffer.clear();
        let id = inst.run_id;
        let (stdin_tx, stdin_rx) = mpsc::unbounded_channel();
        state.processes.lock().await.insert(instance_id.to_string(), ProcessHandle { stdin_tx });
        Run { id, stdin_rx }
    };
    let _ = state.log_tx.send(WsEvent::StateChanged {
        instance_id: instance_id.to_string(),
        status: InstanceStatus::Starting,
    });
    Ok(run)
}

pub const FILES_IN_USE: &str = "The server is being updated, restored, copied or backed up. Try again when that has finished.";

/// Reserves a stopped server's files for an update, restore or copy. Until the guard is dropped
/// the server can't be started; a pending auto-restart after a crash is cancelled for good.
pub async fn lock_files(state: &AppState, instance_id: &str) -> Result<tokio::sync::OwnedMutexGuard<()>, String> {
    let mut instances = state.instances.write().await;
    let inst = instances
        .get_mut(instance_id)
        .ok_or_else(|| format!("Instance '{}' not found", instance_id))?;
    if !matches!(inst.status, InstanceStatus::Stopped | InstanceStatus::Crashed) {
        return Err("Stop the server first.".to_string());
    }
    let guard = inst.file_lock.clone().try_lock_owned().map_err(|_| FILES_IN_USE.to_string())?;
    inst.run_id += 1;
    Ok(guard)
}

/// The instance's server folder and its own MSM folder.
pub async fn paths(state: &AppState, instance_id: &str) -> Result<(PathBuf, PathBuf), String> {
    let instances = state.instances.read().await;
    let inst = instances.get(instance_id).ok_or_else(|| format!("Instance '{}' not found", instance_id))?;
    Ok((inst.config.server.path.clone(), inst.instance_dir.clone()))
}

/// Refuses while an update, restore, copy or backup is working on the server's files.
pub async fn ensure_files_free(state: &AppState, instance_id: &str) -> Result<(), String> {
    let instances = state.instances.read().await;
    let inst = instances.get(instance_id).ok_or_else(|| format!("Instance '{}' not found", instance_id))?;
    inst.file_lock.try_lock().map(drop).map_err(|_| FILES_IN_USE.to_string())
}

/// Forgets a crash, once the files that caused it have been rolled back.
pub async fn clear_crash(state: &AppState, instance_id: &str) {
    {
        let mut instances = state.instances.write().await;
        let Some(inst) = instances.get_mut(instance_id).filter(|i| i.status == InstanceStatus::Crashed) else { return };
        inst.last_crash = None;
    }
    let _ = state.log_tx.send(WsEvent::CrashCleared { instance_id: instance_id.to_string() });
    set_status(state, instance_id, InstanceStatus::Stopped).await;
}

/// Waits for a backup of the crashed server to finish, so it doesn't cancel the auto-restart.
async fn wait_for_files(state: &AppState, instance_id: &str) {
    let lock = state.instances.read().await.get(instance_id).map(|i| i.file_lock.clone());
    if let Some(lock) = lock {
        drop(lock.lock().await);
    }
}

pub async fn start_instance(state: Arc<AppState>, instance_id: &str) -> Result<(), String> {
    start(state, instance_id, StartKind::Normal).await
}

/// Starts the server from within an update that holds its file lock.
pub async fn start_during_update(state: Arc<AppState>, instance_id: &str) -> Result<(), String> {
    start(state, instance_id, StartKind::DuringUpdate).await
}

async fn start(state: Arc<AppState>, instance_id: &str, kind: StartKind) -> Result<(), String> {
    let run = claim_start(&state, instance_id, kind).await?;
    let (server_path, java_opts, java_path) = {
        let instances = state.instances.read().await;
        let inst = instances
            .get(instance_id)
            .ok_or_else(|| format!("Instance '{}' not found", instance_id))?;
        (
            inst.config.server.path.clone(),
            inst.config.server.java_opts.clone(),
            inst.config.server.java_path.clone(),
        )
    };

    if let Err(e) = ensure_eula(&server_path).await {
        state.processes.lock().await.remove(instance_id);
        set_status(&state, instance_id, InstanceStatus::Stopped).await;
        return Err(e);
    }

    {
        let mut instances = state.instances.write().await;
        if let Some(inst) = instances.get_mut(instance_id)
            && inst.last_crash.take().is_some()
        {
            let _ = state.log_tx.send(WsEvent::CrashCleared { instance_id: instance_id.to_string() });
        }
    }

    let id = instance_id.to_string();
    tokio::spawn(run_with_restart(state.clone(), id, server_path, java_opts, java_path, run));

    tracing::info!("Starting instance '{}'", instance_id);
    Ok(())
}

/// Outer loop that runs the instance and handles auto-restart after crashes.
/// Owns the stdin channel lifecycle so run_instance_task never needs to call start_instance.
async fn run_with_restart(
    state: Arc<AppState>,
    instance_id: String,
    server_path: PathBuf,
    java_opts: Option<String>,
    java_path: Option<String>,
    mut run: Run,
) {
    loop {
        run_instance_task(
            state.clone(),
            instance_id.clone(),
            server_path.clone(),
            java_opts.clone(),
            java_path.clone(),
            run.stdin_rx,
        )
        .await;

        // Read final status + restart config
        let (final_status, auto_restart, max_attempts, delay_secs, current_attempts) = {
            let instances = state.instances.read().await;
            if let Some(inst) = instances.get(&instance_id) {
                let r = inst.config.restart.as_ref();
                (
                    inst.status.clone(),
                    r.map(|r| r.auto_restart).unwrap_or(false) && !inst.test_starting,
                    r.map(|r| r.max_attempts).unwrap_or(3),
                    r.map(|r| r.delay_secs).unwrap_or(10),
                    inst.restart_attempts,
                )
            } else {
                break;
            }
        };

        if final_status != InstanceStatus::Crashed || !auto_restart || current_attempts >= max_attempts {
            break;
        }

        let attempt = current_attempts + 1;
        {
            let mut instances = state.instances.write().await;
            if let Some(inst) = instances.get_mut(&instance_id) {
                inst.restart_attempts = attempt;
            }
        }
        let _ = state.log_tx.send(WsEvent::AutoRestarting {
            instance_id: instance_id.clone(),
            attempt,
            max_attempts,
        });
        tracing::info!("Auto-restarting '{}' (attempt {}/{})", instance_id, attempt, max_attempts);
        tokio::time::sleep(Duration::from_secs(delay_secs)).await;
        wait_for_files(&state, &instance_id).await;

        // Re-prepare state for the next run
        run = match claim_start(&state, &instance_id, StartKind::AutoRestart { after_run: run.id }).await {
            Ok(run) => run,
            Err(e) => {
                tracing::info!("Auto-restart of '{}' skipped: {}", instance_id, e);
                break;
            }
        };
        let _ = ensure_eula(&server_path).await;
    }
}

async fn run_instance_task(
    state: Arc<AppState>,
    instance_id: String,
    server_path: PathBuf,
    java_opts: Option<String>,
    java_path: Option<String>,
    mut stdin_rx: mpsc::UnboundedReceiver<String>,
) {
    let run_sh = server_path.join("run.sh");
    let files = {
        let server = server_path.clone();
        tokio::task::spawn_blocking(move || crate::verify::fingerprint(&server)).await.unwrap_or(0)
    };
    if let Some(inst) = state.instances.write().await.get_mut(&instance_id) {
        inst.files_at_start = files;
    }

    let mut cmd = Command::new("bash");
    cmd.arg(&run_sh)
        .arg("nogui")
        .current_dir(&server_path)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    if let Some(opts) = java_opts {
        cmd.env("JAVA_TOOL_OPTIONS", opts);
    }
    if let Some(ref java) = java_path {
        // Prepend the specified java's bin dir to PATH so run.sh picks it up
        let java_p = std::path::Path::new(java);
        if let Some(bin_dir) = java_p.parent() {
            let current_path = std::env::var("PATH").unwrap_or_default();
            cmd.env("PATH", format!("{}:{}", bin_dir.display(), current_path));
            // Also set JAVA_HOME to the JDK root (parent of bin/)
            if let Some(home) = bin_dir.parent() {
                cmd.env("JAVA_HOME", home);
            }
        }
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            tracing::error!("Failed to start {}: {}", run_sh.display(), e);
            state.processes.lock().await.remove(&instance_id);
            set_status(&state, &instance_id, InstanceStatus::Crashed).await;
            return;
        }
    };

    let pid = child.id().unwrap_or(0);
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let mut stdin = child.stdin.take().unwrap();

    let state_out = state.clone();
    let id_out = instance_id.clone();
    let stdout_task = tokio::spawn(async move {
        let mut reader = BufReader::new(stdout);
        while let Some(line) = next_line_lossy(&mut reader).await {
            process_log_line(&state_out, &id_out, &line).await;
        }
    });

    let state_err = state.clone();
    let id_err = instance_id.clone();
    let stderr_task = tokio::spawn(async move {
        let mut reader = BufReader::new(stderr);
        while let Some(line) = next_line_lossy(&mut reader).await {
            process_log_line(&state_err, &id_err, &line).await;
        }
    });

    let stdin_task = tokio::spawn(async move {
        while let Some(cmd) = stdin_rx.recv().await {
            let _ = stdin.write_all(format!("{}\n", cmd).as_bytes()).await;
        }
    });

    let ram_task = tokio::spawn(metrics::run_ram_task(state.clone(), instance_id.clone(), pid));
    let tps_task = tokio::spawn(metrics::run_tps_task(state.clone(), instance_id.clone()));

    let exit_status = child.wait().await;

    stdout_task.abort();
    stderr_task.abort();
    stdin_task.abort();
    ram_task.abort();
    tps_task.abort();

    {
        let mut processes = state.processes.lock().await;
        processes.remove(&instance_id);
    }

    let was_stopping = {
        let instances = state.instances.read().await;
        instances
            .get(&instance_id)
            .map(|i| i.status == InstanceStatus::Stopping)
            .unwrap_or(false)
    };

    let final_status = match exit_status {
        Ok(s) if s.success() || was_stopping => InstanceStatus::Stopped,
        _ => InstanceStatus::Crashed,
    };

    // Some crashes still end with a success exit code, but leave a report
    let is_clean = final_status == InstanceStatus::Stopped && {
        let since = state.instances.read().await.get(&instance_id).and_then(|i| i.started_at).map_or(0, |t| t.timestamp());
        !crate::crash::has_report(&server_path, since)
    };

    // Find out why it crashed before the run's state is reset
    let crash = if final_status == InstanceStatus::Crashed {
        let (since, log_lines) = {
            let instances = state.instances.read().await;
            instances.get(&instance_id).map(|i| {
                let since = i.started_at.map(|t| t.timestamp()).unwrap_or(0);
                let lines: Vec<String> = i.log_buffer.iter().rev().take(200).rev().map(|l| l.line.clone()).collect();
                (since, lines)
            }).unwrap_or_default()
        };
        let path = server_path.clone();
        tokio::task::spawn_blocking(move || crate::crash::summarize(&path, since, &log_lines))
            .await
            .ok()
    } else {
        None
    };

    {
        let mut instances = state.instances.write().await;
        if let Some(inst) = instances.get_mut(&instance_id) {
            if crash.is_some() {
                inst.last_crash = crash.clone();
            }
            inst.last_run = Some(crate::verify::RunEnd {
                run_id: inst.run_id,
                is_clean,
                ran_for: crate::verify::uptime(inst),
                files: inst.files_at_start,
            });
            inst.status = final_status.clone();
            inst.players.clear();
            inst.started_at = None;
            inst.ready_at = None;
            inst.ram_mb = None;
            inst.tps = None;
            inst.cpu_pct = None;
            inst.low_tps_streak = 0;
            inst.high_ram_alerted = false;
        }
    }

    let _ = state.log_tx.send(WsEvent::StateChanged {
        instance_id: instance_id.clone(),
        status: final_status.clone(),
    });
    if let Some(summary) = crash {
        let _ = state.log_tx.send(WsEvent::CrashDetected { instance_id: instance_id.clone(), summary });
    }

    let exit_event = match final_status {
        InstanceStatus::Crashed => "crashed",
        _ => "stopped",
    };
    state.metrics_db.record_event(&instance_id, chrono::Utc::now().timestamp(), exit_event);

    tracing::info!("Instance '{}' exited with status {:?}", instance_id, final_status);
}

/// Next console line, or `None` at the end. Invalid UTF-8 is replaced rather than treated as an
/// error: if reading stopped, the server's output pipe would close and take the server down.
async fn next_line_lossy(reader: &mut (impl tokio::io::AsyncBufRead + Unpin)) -> Option<String> {
    let mut bytes = Vec::new();
    match reader.read_until(b'\n', &mut bytes).await {
        Ok(0) | Err(_) => None,
        Ok(_) => Some(String::from_utf8_lossy(&bytes).trim_end_matches(['\r', '\n']).to_string()),
    }
}

async fn process_log_line(state: &AppState, instance_id: &str, line: &str) {
    let timestamp = chrono::Utc::now().timestamp();

    {
        let mut instances = state.instances.write().await;
        if let Some(inst) = instances.get_mut(instance_id) {
            if inst.log_buffer.len() >= 1000 {
                inst.log_buffer.pop_front();
            }
            inst.log_buffer.push_back(LogLine {
                line: line.to_string(),
                timestamp,
            });
        }
    }

    let _ = state.log_tx.send(WsEvent::LogLine {
        instance_id: instance_id.to_string(),
        line: line.to_string(),
        timestamp,
    });

    // Not when a stop was already sent during startup: the server is on its way down then
    if line.contains("Done (") && line.contains("! For help, type") && is_starting(state, instance_id).await {
        set_status(state, instance_id, InstanceStatus::Running).await;
        state.metrics_db.record_event(instance_id, chrono::Utc::now().timestamp(), "started");
        let (server_path, instance_dir) = {
            let mut instances = state.instances.write().await;
            if let Some(inst) = instances.get_mut(instance_id) {
                inst.restart_attempts = 0;
                inst.ready_at = Some(chrono::Utc::now());
                (inst.config.server.path.clone(), inst.instance_dir.clone())
            } else {
                return;
            }
        };
        let client = state.http_client.clone();
        let id = instance_id.to_string();
        tokio::spawn(async move {
            match crate::mod_mgr::scan_mods(&client, &server_path, &instance_dir).await {
                Ok(lock) => tracing::info!("Mod scan on start: {} mods found for '{}'", lock.mods.len(), id),
                Err(e)   => tracing::warn!("Mod scan on start failed for '{}': {}", id, e),
            }
        });
    }

    if let Some(tps) = metrics::parse_tps(line) {
        let (ram_mb, cpu_pct, player_count, tps_alert_msg) = {
            let mut instances = state.instances.write().await;
            if let Some(inst) = instances.get_mut(instance_id) {
                inst.tps = Some(tps);
                let ram = inst.ram_mb.unwrap_or(0);
                let cpu = inst.cpu_pct;
                let pc = inst.players.len();
                let alert = if let Some(a) = &inst.config.alerts {
                    if a.enabled && tps < a.tps_min {
                        inst.low_tps_streak += 1;
                        if inst.low_tps_streak >= a.tps_consecutive {
                            inst.low_tps_streak = 0;
                            Some(format!("TPS dropped to {:.1} (threshold {:.1})", tps, a.tps_min))
                        } else {
                            None
                        }
                    } else {
                        inst.low_tps_streak = 0;
                        None
                    }
                } else {
                    None
                };
                (ram, cpu, pc, alert)
            } else {
                (0, None, 0, None)
            }
        };
        let _ = state.log_tx.send(WsEvent::Metrics {
            instance_id: instance_id.to_string(),
            ram_mb,
            tps: Some(tps),
            cpu_pct,
        });
        state.metrics_db.record_metric(
            instance_id,
            chrono::Utc::now().timestamp(),
            Some(ram_mb),
            Some(tps),
            player_count,
            cpu_pct,
        );
        if let Some(msg) = tps_alert_msg {
            let _ = state.log_tx.send(WsEvent::HealthAlert {
                instance_id: instance_id.to_string(),
                kind: "tps".to_string(),
                message: msg,
            });
        }
    }

    if let Some(player) = parse_player_event(line, "joined the game") {
        {
            let mut instances = state.instances.write().await;
            if let Some(inst) = instances.get_mut(instance_id) {
                inst.players.insert(player.clone());
            }
        }
        state.metrics_db.record_player_join(instance_id, &player, chrono::Utc::now().timestamp());
        let _ = state.log_tx.send(WsEvent::PlayerJoined {
            instance_id: instance_id.to_string(),
            player,
        });
    } else if let Some(player) = parse_player_event(line, "left the game") {
        {
            let mut instances = state.instances.write().await;
            if let Some(inst) = instances.get_mut(instance_id) {
                inst.players.remove(&player);
            }
        }
        state.metrics_db.record_player_leave(instance_id, &player, chrono::Utc::now().timestamp());
        let _ = state.log_tx.send(WsEvent::PlayerLeft {
            instance_id: instance_id.to_string(),
            player,
        });
    }

    if let Some((player, x, y, z, dimension)) = parse_gravestone_death(line) {
        let death = DeathInfo { timestamp, x: Some(x), y: Some(y), z: Some(z), dimension: Some(dimension.clone()) };
        {
            let mut instances = state.instances.write().await;
            if let Some(inst) = instances.get_mut(instance_id) {
                inst.last_deaths.insert(player.clone(), death);
            }
        }
        let _ = state.log_tx.send(WsEvent::PlayerDied {
            instance_id: instance_id.to_string(),
            player,
            x: Some(x),
            y: Some(y),
            z: Some(z),
            dimension: Some(dimension),
        });
    } else if let Some(player) = parse_vanilla_death(line) {
        let death = DeathInfo { timestamp, x: None, y: None, z: None, dimension: None };
        {
            let mut instances = state.instances.write().await;
            if let Some(inst) = instances.get_mut(instance_id) {
                inst.last_deaths.insert(player.clone(), death);
            }
        }
        let _ = state.log_tx.send(WsEvent::PlayerDied {
            instance_id: instance_id.to_string(),
            player,
            x: None,
            y: None,
            z: None,
            dimension: None,
        });
    }
}

fn parse_player_event(line: &str, suffix: &str) -> Option<String> {
    // Log format: "[HH:MM:SS] [Server thread/INFO]: PlayerName joined the game"
    if !line.contains(suffix) {
        return None;
    }
    let msg = line.split_once("]: ")?.1;
    let name = msg.strip_suffix(&format!(" {}", suffix))?;
    // Basic sanity check: player names are 3-16 alphanumeric/underscore chars
    if name.len() >= 2 && name.chars().all(|c| c.is_alphanumeric() || c == '_') {
        Some(name.to_string())
    } else {
        None
    }
}

// Parses gravestone mod log: "Placed PlayerName's gravestone at (X, Y, Z) in minecraft:overworld"
fn parse_gravestone_death(line: &str) -> Option<(String, i32, i32, i32, String)> {
    let msg = line.split_once("]: ")?.1;
    let rest = msg.strip_prefix("Placed ")?;
    let apostrophe = rest.find("'s gravestone at (")?;
    let player = rest[..apostrophe].to_string();
    let after_open = &rest[apostrophe + "'s gravestone at (".len()..];
    let close = after_open.find(')')?;
    let mut parts = after_open[..close].splitn(3, ", ");
    let x: i32 = parts.next()?.trim().parse().ok()?;
    let y: i32 = parts.next()?.trim().parse().ok()?;
    let z: i32 = parts.next()?.trim().parse().ok()?;
    let dimension = after_open[close + 1..].strip_prefix(" in ")?.trim().to_string();
    Some((player, x, y, z, dimension))
}

// Detects vanilla death messages to record that a player died (coordinates unknown).
fn parse_vanilla_death(line: &str) -> Option<String> {
    if !line.contains("[Server thread/INFO]") {
        return None;
    }
    let msg = line.split_once("]: ")?.1;
    let space_pos = msg.find(' ')?;
    let name = &msg[..space_pos];
    if name.len() < 2 || !name.chars().all(|c| c.is_alphanumeric() || c == '_') {
        return None;
    }
    let rest = &msg[space_pos..];
    const DEATH_FRAGMENTS: &[&str] = &[
        " was slain by",
        " was shot by",
        " was killed by",
        " was pummeled by",
        " was impaled by",
        " was impaled on",
        " was blown up by",
        " was squashed by",
        " was squished too much",
        " was struck by lightning",
        " was poked to death",
        " was frozen to death by",
        " drowned",
        " froze to death",
        " blew up",
        " burned to death",
        " went up in flames",
        " tried to swim in lava",
        " was pricked to death",
        " starved to death",
        " suffocated in a wall",
        " fell from a high place",
        " fell off",
        " fell into a patch of",
        " fell while climbing",
        " fell out of the world",
        " hit the ground too hard",
        " experienced kinetic energy",
        " discovered the floor was lava",
        " walked into fire",
        " withered away",
        " died",
        " was doomed to fall",
        " didn't want to live",
    ];
    if DEATH_FRAGMENTS.iter().any(|f| rest.starts_with(f)) {
        Some(name.to_string())
    } else {
        None
    }
}

async fn is_starting(state: &AppState, instance_id: &str) -> bool {
    state.instances.read().await.get(instance_id).is_some_and(|i| i.status == InstanceStatus::Starting)
}

async fn set_status(state: &AppState, instance_id: &str, status: InstanceStatus) {
    {
        let mut instances = state.instances.write().await;
        if let Some(inst) = instances.get_mut(instance_id) {
            inst.status = status.clone();
        }
    }
    let _ = state.log_tx.send(WsEvent::StateChanged {
        instance_id: instance_id.to_string(),
        status,
    });
}

pub async fn stop_instance(state: Arc<AppState>, instance_id: &str) -> Result<(), String> {
    {
        let instances = state.instances.read().await;
        let inst = instances
            .get(instance_id)
            .ok_or_else(|| format!("Instance '{}' not found", instance_id))?;
        if !matches!(inst.status, InstanceStatus::Running | InstanceStatus::Starting) {
            return Err(format!(
                "Instance '{}' is not running",
                inst.config.instance.name
            ));
        }
    }

    set_status(&state, instance_id, InstanceStatus::Stopping).await;

    {
        let processes = state.processes.lock().await;
        if let Some(handle) = processes.get(instance_id) {
            let _ = handle.stdin_tx.send("stop".to_string());
        }
    }

    Ok(())
}

pub async fn switch_instance(state: Arc<AppState>, target_id: &str) -> Result<(), String> {
    {
        let instances = state.instances.read().await;
        if instances.get(target_id).is_none() {
            return Err(format!("Instance '{}' not found", target_id));
        }
    }

    let running_id = {
        let instances = state.instances.read().await;
        instances
            .iter()
            .find(|(_, inst)| {
                matches!(inst.status, InstanceStatus::Running | InstanceStatus::Starting)
            })
            .map(|(id, _)| id.clone())
    };

    if let Some(running_id) = running_id {
        if running_id == target_id {
            return Err(format!("Instance '{}' is already running", target_id));
        }

        stop_instance(state.clone(), &running_id).await?;

        if !wait_until_stopped(&state, &running_id).await {
            return Err("Timed out waiting for current instance to stop".to_string());
        }
    }

    start_instance(state, target_id).await
}

pub async fn send_command(
    state: Arc<AppState>,
    instance_id: &str,
    command: String,
) -> Result<(), String> {
    let processes = state.processes.lock().await;
    match processes.get(instance_id) {
        Some(handle) => handle
            .stdin_tx
            .send(command)
            .map_err(|_| "Failed to send command — is the server still running?".to_string()),
        None => Err(format!("Instance '{}' is not running", instance_id)),
    }
}

async fn ensure_eula(server_path: &std::path::Path) -> Result<(), String> {
    let eula_path = server_path.join("eula.txt");
    let accepted = tokio::fs::read_to_string(&eula_path)
        .await
        .map(|c| c.contains("eula=true"))
        .unwrap_or(false);

    if !accepted {
        tokio::fs::write(&eula_path, "eula=true\n")
            .await
            .map_err(|e| format!("Failed to write eula.txt: {}", e))?;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::config::{InstanceConfig, RestartConfig};
    use std::path::Path;

    /// A temporary server whose run.sh is `script`, with auto-restart after one second.
    pub(crate) fn server(name: &str, script: &str) -> (Arc<AppState>, PathBuf) {
        let dir = std::env::temp_dir().join(format!("msm-instance-test-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("run.sh"), format!("echo x >> starts\n{script}")).unwrap();

        let mut config: InstanceConfig = toml::from_str(&format!(
            "[instance]\nname='a'\nminecraft_version='1.21.1'\nport=25565\n[server]\npath='{}'\n", dir.display()
        )).unwrap();
        config.restart = Some(RestartConfig { auto_restart: true, max_attempts: 3, delay_secs: 1, ..Default::default() });
        let inst = crate::state::InstanceState::new("a".into(), dir.clone(), config);
        let state = Arc::new(AppState {
            instances: tokio::sync::RwLock::new([("a".to_string(), inst)].into()),
            processes: Default::default(),
            log_tx: tokio::sync::broadcast::channel(64).0,
            global_config: Default::default(),
            sessions: Default::default(),
            login_limiter: Default::default(),
            client_packs: Default::default(),
            discord_notify: Default::default(),
            // Only local servers can be reached: tests must not depend on the internet
            http_client: reqwest::Client::builder()
                .proxy(reqwest::Proxy::all("http://127.0.0.1:9").unwrap().no_proxy(reqwest::NoProxy::from_string("127.0.0.1")))
                .build()
                .unwrap(),
            metrics_db: crate::metrics_db::MetricsDb::open_memory(),
            disk_space: crate::disk::tests::plenty,
            cloud: crate::cloud::tests::signed_out(),
            low_disks: Default::default(),
        });
        (state, dir)
    }

    fn starts(dir: &Path) -> usize {
        std::fs::read_to_string(dir.join("starts")).unwrap_or_default().lines().count()
    }

    pub(crate) async fn wait_for(state: &AppState, status: InstanceStatus) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while state.instances.read().await["a"].status != status {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }).await.expect("status not reached in time");
    }

    pub(crate) const RUNS_UNTIL_STOPPED: &str = "echo 'Done (1s)! For help, type \"help\"'\nwhile read l; do [ \"$l\" = stop ] && exit 0; done\n";

    #[tokio::test]
    async fn parallel_starts_launch_one_server() {
        let (state, dir) = server("parallel", RUNS_UNTIL_STOPPED);
        let results = futures_util::future::join_all((0..20).map(|_| {
            let state = state.clone();
            tokio::spawn(async move { start_instance(state, "a").await.is_ok() })
        })).await;
        assert_eq!(results.into_iter().filter(|r| *r.as_ref().unwrap()).count(), 1);
        wait_for(&state, InstanceStatus::Running).await;
        assert_eq!(starts(&dir), 1);
        stop_instance(state.clone(), "a").await.unwrap();
        wait_for(&state, InstanceStatus::Stopped).await;
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn manual_start_replaces_pending_auto_restart() {
        let (state, dir) = server("manual", &format!("[ -e ok ] || exit 1\n{RUNS_UNTIL_STOPPED}"));
        start_instance(state.clone(), "a").await.unwrap();
        wait_for(&state, InstanceStatus::Crashed).await;
        std::fs::write(dir.join("ok"), "").unwrap();
        start_instance(state.clone(), "a").await.unwrap();
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(starts(&dir), 2, "the crashed run and the manual start");
        stop_instance(state.clone(), "a").await.unwrap();
        wait_for(&state, InstanceStatus::Stopped).await;
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn auto_restart_works_and_can_be_cancelled() {
        let (state, dir) = server("auto", "exit 1\n");
        start_instance(state.clone(), "a").await.unwrap();
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(starts(&dir), 2, "restarted once by itself");
        wait_for(&state, InstanceStatus::Crashed).await;
        drop(lock_files(&state, "a").await.unwrap());
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(starts(&dir), 2, "no restart after cancelling");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn stop_right_after_start_is_not_lost() {
        let (state, dir) = server("stop", RUNS_UNTIL_STOPPED);
        start_instance(state.clone(), "a").await.unwrap();
        stop_instance(state.clone(), "a").await.unwrap();
        wait_for(&state, InstanceStatus::Stopped).await;
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn restart_stops_and_starts_again() {
        let (state, dir) = server("restart", RUNS_UNTIL_STOPPED);
        assert!(crate::restart::restart_now(&state, "a").await.is_err(), "nothing to restart yet");
        start_instance(state.clone(), "a").await.unwrap();
        wait_for(&state, InstanceStatus::Running).await;
        crate::restart::restart_now(&state, "a").await.unwrap();
        wait_for(&state, InstanceStatus::Running).await;
        assert_eq!(starts(&dir), 2);
    }

    #[tokio::test]
    async fn cannot_start_while_files_are_changing() {
        let (state, dir) = server("locked", RUNS_UNTIL_STOPPED);
        let guard = lock_files(&state, "a").await.unwrap();
        assert!(start_instance(state.clone(), "a").await.is_err());
        assert!(lock_files(&state, "a").await.is_err(), "one operation at a time");
        start_during_update(state.clone(), "a").await.unwrap();
        wait_for(&state, InstanceStatus::Running).await;
        stop_instance(state.clone(), "a").await.unwrap();
        wait_for(&state, InstanceStatus::Stopped).await;

        drop(guard);
        start_instance(state.clone(), "a").await.unwrap();
        assert!(lock_files(&state, "a").await.is_err(), "not while the server is up");
        stop_instance(state.clone(), "a").await.unwrap();
        wait_for(&state, InstanceStatus::Stopped).await;
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn reads_past_invalid_utf8() {
        let mut reader = BufReader::new(&b"one\r\nbad \xe4 byte\n\nlast"[..]);
        let mut lines = Vec::new();
        while let Some(line) = next_line_lossy(&mut reader).await {
            lines.push(line);
        }
        assert_eq!(lines, ["one", "bad \u{fffd} byte", "", "last"]);
    }
}

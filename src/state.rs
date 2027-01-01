use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use tokio::sync::{Mutex, RwLock, broadcast, mpsc};

use std::sync::Arc;
use crate::config::{DiscordNotifyConfig, GlobalConfig, InstanceConfig};
use crate::datapack_mgr::DatapackEntry;
use crate::mod_mgr::ModEntry;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstanceStatus {
    Stopped,
    Starting,
    Running,
    Stopping,
    Crashed,
}

#[derive(Debug, Clone, Serialize)]
pub struct LogLine {
    pub line: String,
    pub timestamp: i64,
}

#[derive(Debug, Clone)]
pub struct DeathInfo {
    pub timestamp: i64,
    pub x: Option<i32>,
    pub y: Option<i32>,
    pub z: Option<i32>,
    pub dimension: Option<String>,
}

pub struct InstanceState {
    pub id: String,
    pub instance_dir: PathBuf,
    pub config: InstanceConfig,
    pub status: InstanceStatus,
    pub players: HashSet<String>,
    pub started_at: Option<DateTime<Utc>>,
    /// When it became ready for players
    pub ready_at: Option<DateTime<Utc>>,
    /// The mods and start files this run was started with (see verify.rs)
    pub files_at_start: u64,
    pub last_run: Option<crate::verify::RunEnd>,
    pub log_buffer: VecDeque<LogLine>,
    pub ram_mb: Option<u64>,
    pub tps: Option<f32>,
    pub cpu_pct: Option<f32>,
    pub restart_attempts: u32,
    /// Changes with every start, so a pending auto-restart can tell it has been overtaken
    pub run_id: u64,
    /// Held while an update, restore, copy or backup works on a stopped server's files; blocks
    /// starting it
    pub file_lock: Arc<Mutex<()>>,
    /// Held while a backup is made, so two never overlap
    pub backup_lock: Arc<Mutex<()>>,
    /// The current or last update
    pub update: Option<Arc<crate::update::UpdateJob>>,
    pub low_tps_streak: u32,
    pub high_ram_alerted: bool,
    pub last_deaths: HashMap<String, DeathInfo>,
    /// Summary of the last crash; cleared when the server is next started by hand
    pub last_crash: Option<crate::crash::CrashSummary>,
    /// Set while an update test-starts the server: no auto-restart or Discord notices
    pub test_starting: bool,
    /// What the last daily check found
    pub available_updates: Vec<crate::update_check::AvailableUpdate>,
}

impl InstanceState {
    /// A stopped instance.
    pub fn new(id: String, instance_dir: PathBuf, config: InstanceConfig) -> Self {
        InstanceState {
            id,
            instance_dir,
            config,
            status: InstanceStatus::Stopped,
            players: HashSet::new(),
            started_at: None,
            ready_at: None,
            files_at_start: 0,
            last_run: None,
            log_buffer: VecDeque::new(),
            ram_mb: None,
            tps: None,
            cpu_pct: None,
            restart_attempts: 0,
            run_id: 0,
            file_lock: Default::default(),
            backup_lock: Default::default(),
            update: None,
            low_tps_streak: 0,
            high_ram_alerted: false,
            last_deaths: HashMap::new(),
            last_crash: None,
            test_starting: false,
            available_updates: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct InstanceInfo {
    pub id: String,
    pub name: String,
    pub display_name: String,
    pub minecraft_version: String,
    pub loader: Option<String>,
    pub loader_version: Option<String>,
    pub status: InstanceStatus,
    pub players: Vec<String>,
    pub started_at: Option<i64>,
    pub port: u16,
    pub ram_mb: Option<u64>,
    pub tps: Option<f32>,
    pub cpu_pct: Option<f32>,
    pub java_path: Option<String>,
    /// `-Xmx` from the instance's JVM options
    pub max_ram_mb: Option<u64>,
    pub last_crash: Option<crate::crash::CrashSummary>,
    pub modrinth_project_id: Option<String>,
    pub modrinth_version_id: Option<String>,
    /// "modrinth" or "ftb" for a server made from a modpack
    pub pack_source: Option<&'static str>,
    pub available_updates: Vec<crate::update_check::AvailableUpdate>,
}

impl From<&InstanceState> for InstanceInfo {
    fn from(s: &InstanceState) -> Self {
        InstanceInfo {
            id: s.id.clone(),
            name: s.config.instance.name.clone(),
            display_name: s
                .config
                .instance
                .display_name
                .clone()
                .unwrap_or_else(|| s.config.instance.name.clone()),
            minecraft_version: s.config.instance.minecraft_version.clone(),
            loader: s.config.instance.loader.clone(),
            loader_version: s.config.instance.loader_version.clone(),
            status: s.status.clone(),
            players: s.players.iter().cloned().collect(),
            started_at: s.started_at.map(|t| t.timestamp()),
            port: s.config.instance.port,
            ram_mb: s.ram_mb,
            tps: s.tps,
            cpu_pct: s.cpu_pct,
            java_path: s.config.server.java_path.clone(),
            max_ram_mb: s.config.server.max_ram_mb(),
            last_crash: s.last_crash.clone(),
            modrinth_project_id: s.config.instance.modrinth_project_id.clone(),
            modrinth_version_id: s.config.instance.modrinth_version_id.clone(),
            pack_source: s.config.instance.pack().map(|p| p.source()),
            available_updates: s.available_updates.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WsEvent {
    LogLine {
        instance_id: String,
        line: String,
        timestamp: i64,
    },
    StateChanged {
        instance_id: String,
        status: InstanceStatus,
    },
    PlayerJoined {
        instance_id: String,
        player: String,
    },
    PlayerLeft {
        instance_id: String,
        player: String,
    },
    PlayerDied {
        instance_id: String,
        player: String,
        x: Option<i32>,
        y: Option<i32>,
        z: Option<i32>,
        dimension: Option<String>,
    },
    BackupDone {
        instance_id: String,
        filename: String,
        size_bytes: u64,
    },
    BackupFailed {
        instance_id: String,
        error: String,
    },
    /// A backup's check began or finished
    BackupChecked {
        instance_id: String,
    },
    /// Backups aren't protecting a server as they should
    BackupWarning {
        instance_id: String,
        message: String,
    },
    /// The cloud login or an upload changed
    CloudChanged,
    Metrics {
        instance_id: String,
        ram_mb: u64,
        tps: Option<f32>,
        cpu_pct: Option<f32>,
    },
    SetupLog {
        message: String,
    },
    SetupDone {
        server_path: String,
        java_path: Option<String>,
    },
    SetupFailed {
        error: String,
    },
    InstanceUpdated {
        instance: InstanceInfo,
    },
    InstanceAdded {
        instance: InstanceInfo,
    },
    InstanceRemoved {
        instance_id: String,
    },
    AutoRestarting {
        instance_id: String,
        attempt: u32,
        max_attempts: u32,
    },
    UpdateLog {
        instance_id: String,
        message: String,
    },
    UpdatePhase {
        instance_id: String,
        phase: crate::update::Phase,
    },
    UpdateDone {
        instance_id: String,
        minecraft_version: String,
        loader_version: String,
    },
    UpdateFailed {
        instance_id: String,
        error: String,
    },
    ModpackLog {
        message: String,
    },
    ModpackDone {
        server_path: String,
    },
    ModpackFailed {
        error: String,
    },
    HealthAlert {
        instance_id: String,
        kind: String,
        message: String,
    },
    /// A disk just became nearly full
    DiskLow {
        disk: crate::disk::LowDisk,
    },
    /// All nearly full disks; empty once there is space again
    LowDisks {
        disks: Vec<crate::disk::LowDisk>,
    },
    /// Newer versions that weren't known before
    UpdatesFound {
        instance_id: String,
        updates: Vec<crate::update_check::AvailableUpdate>,
    },
    CrashDetected {
        instance_id: String,
        summary: crate::crash::CrashSummary,
    },
    CrashCleared {
        instance_id: String,
    },
    /// An update changed what players need to install
    PlayerModsChanged {
        instance_id: String,
        join_url: Option<String>,
    },
    ModsInstalled {
        instance_id: String,
        mods: Vec<ModEntry>,
    },
    DatapacksInstalled {
        instance_id: String,
        datapacks: Vec<DatapackEntry>,
    },
}

pub struct ProcessHandle {
    pub stdin_tx: mpsc::UnboundedSender<String>,
}

pub struct AppState {
    pub instances: RwLock<HashMap<String, InstanceState>>,
    pub processes: Mutex<HashMap<String, ProcessHandle>>,
    pub log_tx: broadcast::Sender<WsEvent>,
    pub global_config: GlobalConfig,
    pub sessions: crate::auth::Sessions,
    pub login_limiter: crate::auth::LoginLimiter,
    /// Generated player mod packs, per instance (see distribution.rs)
    pub client_packs: Mutex<HashMap<String, Arc<crate::distribution::GeneratedPack>>>,
    pub discord_notify: Arc<RwLock<DiscordNotifyConfig>>,
    pub http_client: reqwest::Client,
    pub metrics_db: crate::metrics_db::MetricsDb,
    pub disk_space: crate::disk::SpaceReader,
    pub cloud: crate::cloud::Cloud,
    /// Disks that are nearly full
    pub low_disks: RwLock<Vec<crate::disk::LowDisk>>,
}

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use tokio::fs;

// Unknown keys are errors here: a misspelt `pasword` must not silently leave the dashboard open
#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(deny_unknown_fields)]
pub struct GlobalConfig {
    pub discord: Option<DiscordConfig>,
    pub web: Option<WebConfig>,
    pub disk: Option<DiskConfig>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DiskConfig {
    /// Warn when a disk with servers or backups has less free space than this; 0 turns it off
    #[serde(default = "default_alert_below_gb")]
    pub alert_below_gb: u64,
}

impl Default for DiskConfig {
    fn default() -> Self {
        DiskConfig { alert_below_gb: default_alert_below_gb() }
    }
}

fn default_alert_below_gb() -> u64 { 10 }

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct DiscordConfig {
    // Credentials may come from MSM_DISCORD_* environment variables instead of the file
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub token: String,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub guild_id: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub channel_id: u64,
    #[serde(default)]
    pub notify: DiscordNotifyConfig,
}

fn is_zero(n: &u64) -> bool { *n == 0 }

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct DiscordNotifyConfig {
    #[serde(default = "default_true")]
    pub server_started: bool,
    #[serde(default = "default_true")]
    pub server_stopped: bool,
    #[serde(default = "default_true")]
    pub server_crashed: bool,
    #[serde(default = "default_true")]
    pub backup_done: bool,
    #[serde(default = "default_true")]
    pub backup_failed: bool,
    #[serde(default = "default_true")]
    pub health_alerts: bool,
    #[serde(default = "default_true")]
    pub mods_installed: bool,
    #[serde(default)]
    pub updates_available: bool,
}

impl Default for DiscordNotifyConfig {
    fn default() -> Self {
        Self {
            server_started: true,
            server_stopped: true,
            server_crashed: true,
            backup_done: true,
            backup_failed: true,
            health_alerts: true,
            mods_installed: true,
            updates_available: false,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(deny_unknown_fields)]
pub struct WebConfig {
    pub port: Option<u16>,
    /// Dashboard password; when unset the dashboard is open to anyone who can reach it
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    /// Token for the Homepage widget (`GET /api/homepage` only), sent as `Authorization: Bearer <token>`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_token: Option<String>,
    /// Address players use to reach MSM from the internet, e.g. "https://mc.example.com:8081";
    /// used for links in Discord messages
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_url: Option<String>,
    /// Optional second port that serves only the player pages (join page + mod downloads),
    /// so it can be exposed to the internet without the dashboard
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pack_port: Option<u16>,
    /// Extra host names the dashboard may be opened at while no password is set
    /// (see `auth::is_trusted_host`)
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_hosts: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct InstanceConfig {
    pub instance: InstanceMeta,
    pub server: ServerConfig,
    pub backup: Option<BackupConfig>,
    pub restart: Option<RestartConfig>,
    pub alerts: Option<AlertConfig>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub schedules: Vec<ScheduleEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub distribution: Option<DistributionConfig>,
}

/// Sharing the server's mods with players (packwiz / Prism / .mrpack).
#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct DistributionConfig {
    #[serde(default)]
    pub enabled: bool,
    /// Secret part of the player links: /pack/<token>/
    #[serde(default)]
    pub token: String,
    /// Choices that override the automatic include/exclude decision, keyed by Modrinth project
    /// ID or "file:<jar name>" for mods that aren't on Modrinth
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub mods: std::collections::BTreeMap<String, bool>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct AlertConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_tps_min")]
    pub tps_min: f32,
    #[serde(default = "default_tps_consecutive")]
    pub tps_consecutive: u32,
    #[serde(default = "default_ram_pct_max")]
    pub ram_pct_max: u32,
    #[serde(default)]
    pub max_ram_mb: u64,
}

impl Default for AlertConfig {
    fn default() -> Self {
        AlertConfig {
            enabled: false,
            tps_min: default_tps_min(),
            tps_consecutive: default_tps_consecutive(),
            ram_pct_max: default_ram_pct_max(),
            max_ram_mb: 0,
        }
    }
}

fn default_tps_min() -> f32 { 15.0 }
fn default_tps_consecutive() -> u32 { 3 }
fn default_ram_pct_max() -> u32 { 90 }

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ScheduleEntry {
    pub name: String,
    pub interval_secs: u64,
    pub command: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_true() -> bool { true }

#[cfg(test)]
mod tests {
    use super::*;

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| pairs.iter().find(|(k, _)| *k == name).map(|(_, v)| v.to_string())
    }

    fn server(java_opts: Option<&str>) -> ServerConfig {
        ServerConfig { path: PathBuf::from("/srv"), java_opts: java_opts.map(String::from), java_path: None }
    }

    #[test]
    fn parses_max_ram_units() {
        assert_eq!(server(Some("-Xmx8G")).max_ram_mb(), Some(8192));
        assert_eq!(server(Some("-Xms1g -Xmx6144m")).max_ram_mb(), Some(6144));
        assert_eq!(server(Some("-Xmx2097152k")).max_ram_mb(), Some(2048));
        assert_eq!(server(Some("-Xmx1073741824")).max_ram_mb(), Some(1024));
        assert_eq!(server(Some("-Xmx4G -Xmx6G")).max_ram_mb(), Some(6144), "last wins");
        assert_eq!(server(Some("-Xms2G")).max_ram_mb(), None);
        assert_eq!(server(Some("-Xmxfoo")).max_ram_mb(), None);
        assert_eq!(server(None).max_ram_mb(), None);
    }

    #[test]
    fn set_max_ram_keeps_other_flags() {
        let mut s = server(Some("-Xms2G -Xmx4G -XX:+UseG1GC"));
        s.set_max_ram_mb(Some(8192));
        assert_eq!(s.java_opts.as_deref(), Some("-Xms2G -XX:+UseG1GC -Xmx8G"));
        s.set_max_ram_mb(Some(6000));
        assert_eq!(s.java_opts.as_deref(), Some("-Xms2G -XX:+UseG1GC -Xmx6000M"));
        s.set_max_ram_mb(None);
        assert_eq!(s.java_opts.as_deref(), Some("-Xms2G -XX:+UseG1GC"));

        let mut only = server(Some("-Xmx4G"));
        only.set_max_ram_mb(None);
        assert_eq!(only.java_opts, None);
        let mut empty = server(None);
        empty.set_max_ram_mb(Some(4096));
        assert_eq!(empty.java_opts.as_deref(), Some("-Xmx4G"));
    }

    #[test]
    fn detects_active_xmx_in_jvm_args_file() {
        let neoforge_default = "# Xmx and Xms set the maximum and minimum RAM usage, respectively.\n# -Xmx4G\n";
        assert!(!jvm_args_file_sets_max_ram(neoforge_default));
        assert!(jvm_args_file_sets_max_ram("# comment\n-Xms1G -Xmx4G\n"));
        assert!(jvm_args_file_sets_max_ram("  -Xmx4G\n"));
    }

    #[test]
    fn env_overrides_file() {
        let mut cfg: GlobalConfig = toml::from_str("[web]\nport = 7331\npassword = \"from-file\"\n").unwrap();
        cfg.apply_env(env(&[("MSM_WEB_PASSWORD", "from-env"), ("MSM_API_TOKEN", "tok")])).unwrap();
        let web = cfg.web.unwrap();
        assert_eq!(web.port, Some(7331));
        assert_eq!(web.password.as_deref(), Some("from-env"));
        assert_eq!(web.api_token.as_deref(), Some("tok"));
    }

    #[test]
    fn allowed_hosts_from_env() {
        let mut cfg = GlobalConfig::default();
        cfg.apply_env(env(&[("MSM_ALLOWED_HOSTS", "mc.example.com, sol.tail1.ts.net,")])).unwrap();
        assert_eq!(cfg.web.unwrap().allowed_hosts, ["mc.example.com", "sol.tail1.ts.net"]);
    }

    #[test]
    fn discord_from_env_keeps_file_notify_settings() {
        let mut cfg: GlobalConfig = toml::from_str("[discord.notify]\nbackup_done = false\n").unwrap();
        assert!(cfg.discord_bot().is_none(), "no credentials yet");
        cfg.apply_env(env(&[
            ("MSM_DISCORD_TOKEN", "abc"),
            ("MSM_DISCORD_GUILD_ID", "123"),
            ("MSM_DISCORD_CHANNEL_ID", "456"),
        ])).unwrap();
        let d = cfg.discord_bot().expect("bot configured");
        assert_eq!((d.token.as_str(), d.guild_id, d.channel_id), ("abc", 123, 456));
        assert!(!d.notify.backup_done);
    }

    #[test]
    fn repairs_year_based_neoforge_minecraft_version() {
        let meta = |mc: &str, loader: &str, lv: &str| InstanceMeta {
            name: "x".into(), display_name: None, minecraft_version: mc.into(),
            loader: Some(loader.into()), loader_version: Some(lv.into()), port: 25565,
            modrinth_project_id: None, modrinth_version_id: None, ftb_pack: None,
        };
        let mut m = meta("1.26.1", "neoforge", "26.1.0.19-beta");
        assert_eq!(repair_minecraft_version(&mut m).as_deref(), Some("1.26.1"));
        assert_eq!(m.minecraft_version, "26.1");
        let mut m = meta("1.26.1.2", "neoforge", "26.1.2.7");
        repair_minecraft_version(&mut m);
        assert_eq!(m.minecraft_version, "26.1.2");
        // Already right, or not affected
        assert!(repair_minecraft_version(&mut meta("26.1", "neoforge", "26.1.0.19")).is_none());
        assert!(repair_minecraft_version(&mut meta("1.21.1", "neoforge", "21.1.200")).is_none());
        assert!(repair_minecraft_version(&mut meta("1.21.1", "fabric", "0.16.0")).is_none());
        // Other loaders, or no usable loader version: drop the bogus "1." prefix
        let mut m = meta("1.26.1", "fabric", "0.17.2");
        repair_minecraft_version(&mut m);
        assert_eq!(m.minecraft_version, "26.1");
        let mut m = meta("1.26.1", "neoforge", "");
        repair_minecraft_version(&mut m);
        assert_eq!(m.minecraft_version, "26.1");
    }

    #[test]
    fn fills_missing_loader_version_from_run_sh() {
        let dir = std::env::temp_dir().join(format!("msm-loader-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("run.sh"), "java @libraries/net/neoforged/neoforge/26.1.0.19-beta/unix_args.txt \"$@\"\n").unwrap();
        let mut m = InstanceMeta {
            name: "x".into(), display_name: None, minecraft_version: "26.1".into(),
            loader: Some("neoforge".into()), loader_version: None, port: 25565,
            modrinth_project_id: None, modrinth_version_id: None, ftb_pack: None,
        };
        assert!(fill_loader_from_run_sh(&mut m, &dir));
        assert_eq!(m.loader_version.as_deref(), Some("26.1.0.19-beta"));
        // A known version is left alone
        m.loader_version = Some("26.1.0.1".into());
        assert!(!fill_loader_from_run_sh(&mut m, &dir));
        assert_eq!(m.loader_version.as_deref(), Some("26.1.0.1"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn write_jar(path: &std::path::Path, entry: &str, text: &str) {
        use std::io::Write;
        let mut zip = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
        zip.start_file(entry, zip::write::SimpleFileOptions::default()).unwrap();
        zip.write_all(text.as_bytes()).unwrap();
        zip.finish().unwrap();
    }

    #[test]
    fn detects_fabric_versions_from_jars() {
        let dir = std::env::temp_dir().join(format!("msm-fabric-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("run.sh"), "exec java -jar fabric-server-launch.jar \"$@\"\n").unwrap();
        // As recorded by Add Existing, which assumes NeoForge
        let mut m = InstanceMeta {
            name: "x".into(), display_name: None, minecraft_version: "1.21.1".into(),
            loader: Some("neoforge".into()), loader_version: None, port: 25565,
            modrinth_project_id: None, modrinth_version_id: None, ftb_pack: None,
        };

        // Unreadable versions still correct the loader, once
        assert!(fill_loader_from_run_sh(&mut m, &dir));
        assert_eq!((m.loader.as_deref(), m.loader_version.as_deref()), (Some("fabric"), None));
        assert!(!fill_loader_from_run_sh(&mut m, &dir));

        // The version is split across a wrapped manifest line
        write_jar(&dir.join(FABRIC_LAUNCH_JAR), "META-INF/MANIFEST.MF",
            "Manifest-Version: 1.0\r\nClass-Path: libraries/org/ow2/asm/asm/9.7/asm-9.7.jar libraries/net/fabricmc/fabric-loader/0.1\r\n 6.5/fabric-loader-0.16.5.jar\r\n");
        write_jar(&dir.join("server.jar"), "version.json", r#"{"id": "1.21.1", "name": "1.21.1"}"#);
        assert!(fill_loader_from_run_sh(&mut m, &dir));
        assert_eq!(m.loader_version.as_deref(), Some("0.16.5"));

        // As recorded by auto-discovery in older MSM versions
        m.minecraft_version = UNKNOWN_VERSION.into();
        assert!(fill_loader_from_run_sh(&mut m, &dir));
        assert_eq!(m.minecraft_version, "1.21.1");
        assert!(!fill_loader_from_run_sh(&mut m, &dir));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rejects_misspelt_web_keys() {
        assert!(toml::from_str::<GlobalConfig>("[web]\npasword = \"x\"\n").is_err());
        assert!(toml::from_str::<GlobalConfig>("[wbe]\npassword = \"x\"\n").is_err());
    }

    #[test]
    fn rejects_bad_numbers() {
        let mut cfg = GlobalConfig::default();
        assert!(cfg.apply_env(env(&[("MSM_WEB_PORT", "eighty")])).is_err());
        assert!(cfg.apply_env(env(&[("MSM_WEB_PORT", "70000")])).is_err());
    }

    #[test]
    fn file_credentials_are_not_serialized_when_empty() {
        let cfg = GlobalConfig { discord: Some(DiscordConfig::default()), web: None, disk: None };
        let out = toml::to_string(&cfg).unwrap();
        assert!(!out.contains("token") && !out.contains("guild_id"), "{}", out);
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RestartConfig {
    #[serde(default)]
    pub auto_restart: bool,
    #[serde(default = "default_max_attempts")]
    pub max_attempts: u32,
    #[serde(default = "default_delay_secs")]
    pub delay_secs: u64,
    pub schedule: Option<String>,
    #[serde(default = "default_warning_secs")]
    pub warning_secs: u64,
}

impl Default for RestartConfig {
    fn default() -> Self {
        RestartConfig {
            auto_restart: false,
            max_attempts: default_max_attempts(),
            delay_secs: default_delay_secs(),
            schedule: None,
            warning_secs: default_warning_secs(),
        }
    }
}

fn default_max_attempts() -> u32 { 3 }
fn default_delay_secs() -> u64 { 10 }
fn default_warning_secs() -> u64 { 300 }

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct InstanceMeta {
    pub name: String,
    pub display_name: Option<String>,
    pub minecraft_version: String,
    pub loader: Option<String>,
    pub loader_version: Option<String>,
    pub port: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub modrinth_project_id: Option<String>,
    /// Installed modpack version; unknown for packs imported before this was recorded
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modrinth_version_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ftb_pack: Option<FtbPack>,
}

/// The FTB modpack a server was made from, and its installed version.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct FtbPack {
    pub pack_id: u64,
    pub version_id: u64,
}

impl InstanceMeta {
    /// The modpack this server was made from, if MSM knows it.
    pub fn pack(&self) -> Option<crate::modpack::PackRef> {
        use crate::modpack::PackRef;
        match (&self.modrinth_project_id, &self.ftb_pack) {
            (Some(project_id), _) => {
                Some(PackRef::Modrinth { project_id: project_id.clone(), version_id: self.modrinth_version_id.clone() })
            }
            (None, Some(ftb)) => Some(PackRef::Ftb(ftb.clone())),
            (None, None) => None,
        }
    }

    pub fn set_pack_version(&mut self, version_id: &str) {
        match &mut self.ftb_pack {
            Some(ftb) if self.modrinth_project_id.is_none() => {
                if let Ok(id) = version_id.parse() {
                    ftb.version_id = id;
                }
            }
            _ => self.modrinth_version_id = Some(version_id.to_string()),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ServerConfig {
    pub path: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub java_opts: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub java_path: Option<String>,
}

impl InstanceConfig {
    /// A new instance's config: scheduled backups off, everything else at its default.
    pub fn new(instance: InstanceMeta, server: ServerConfig) -> Self {
        InstanceConfig {
            instance,
            server,
            backup: Some(BackupConfig::default()),
            restart: None,
            alerts: None,
            schedules: vec![],
            distribution: None,
        }
    }

    /// Writes the config to `<instance_dir>/msm.toml`.
    pub fn save(&self, instance_dir: &std::path::Path) -> Result<(), String> {
        let content = toml::to_string_pretty(self).map_err(|e| format!("Failed to serialize config: {}", e))?;
        std::fs::write(instance_dir.join("msm.toml"), content).map_err(|e| format!("Failed to save msm.toml: {}", e))
    }
}

const XMX_FLAG: &str = "-Xmx";
const BYTES_PER_MB: u64 = 1024 * 1024;

impl ServerConfig {
    /// Maximum heap set by `-Xmx` in `java_opts`, in MB.
    pub fn max_ram_mb(&self) -> Option<u64> {
        self.java_opts.as_deref().and_then(parse_max_ram_mb)
    }

    /// Replaces any `-Xmx` in `java_opts` with `max_ram_mb`, keeping the other flags.
    /// `None` removes the flag so Java's default applies.
    pub fn set_max_ram_mb(&mut self, max_ram_mb: Option<u64>) {
        let mut flags: Vec<String> = self
            .java_opts
            .as_deref()
            .unwrap_or("")
            .split_whitespace()
            .filter(|f| !f.starts_with(XMX_FLAG))
            .map(str::to_string)
            .collect();
        if let Some(mb) = max_ram_mb {
            flags.push(format_xmx(mb));
        }
        self.java_opts = if flags.is_empty() { None } else { Some(flags.join(" ")) };
    }
}

/// The JVM uses the last `-Xmx` it sees, so this does too.
fn parse_max_ram_mb(java_opts: &str) -> Option<u64> {
    java_opts
        .split_whitespace()
        .filter_map(|f| f.strip_prefix(XMX_FLAG))
        .filter_map(parse_jvm_size_mb)
        .next_back()
}

/// JVM size syntax: a number with an optional k/m/g/t suffix; no suffix means bytes.
fn parse_jvm_size_mb(size: &str) -> Option<u64> {
    let (digits, unit) = match size.char_indices().last()? {
        (i, c) if c.is_ascii_alphabetic() => (&size[..i], c.to_ascii_lowercase()),
        _ => (size, 'b'),
    };
    let n: u64 = digits.parse().ok()?;
    match unit {
        'b' => Some(n / BYTES_PER_MB),
        'k' => Some(n / 1024),
        'm' => Some(n),
        'g' => n.checked_mul(1024),
        't' => n.checked_mul(1024 * 1024),
        _ => None,
    }
}

fn format_xmx(mb: u64) -> String {
    if mb.is_multiple_of(1024) {
        format!("{}{}G", XMX_FLAG, mb / 1024)
    } else {
        format!("{}{}M", XMX_FLAG, mb)
    }
}

/// Whether a Forge/NeoForge `user_jvm_args.txt` sets `-Xmx` on an uncommented line.
/// run.sh passes that file on the command line, which overrides `JAVA_TOOL_OPTIONS`.
pub fn jvm_args_file_sets_max_ram(contents: &str) -> bool {
    contents
        .lines()
        .map(str::trim)
        .filter(|l| !l.starts_with('#'))
        .any(|l| l.split_whitespace().any(|f| f.starts_with(XMX_FLAG)))
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct BackupConfig {
    pub enabled: bool,
    pub schedule: Option<String>,
    pub keep_count: usize,
    pub world_only: bool,
}

impl Default for BackupConfig {
    fn default() -> Self {
        BackupConfig { enabled: false, schedule: None, keep_count: 10, world_only: false }
    }
}

/// Used when backups are enabled without a schedule — daily at 3am local time
pub const DEFAULT_BACKUP_SCHEDULE: &str = "0 3 * * *";

impl BackupConfig {
    /// The schedule backups actually run on: the configured one, or the default
    pub fn effective_schedule(&self) -> &str {
        self.schedule.as_deref().filter(|s| !s.trim().is_empty()).unwrap_or(DEFAULT_BACKUP_SCHEDULE)
    }
}

/// Tests must never touch the user's real data.
#[cfg(test)]
pub fn data_dir() -> PathBuf {
    std::env::temp_dir().join(format!("msm-test-data-{}", std::process::id()))
}

#[cfg(not(test))]
pub fn data_dir() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("msm")
}

impl GlobalConfig {
    /// Reads config.toml only. A missing file is an empty config; an unreadable or invalid one
    /// is an error, so a typo can't silently switch off settings like the dashboard password.
    pub fn load() -> Result<Self, String> {
        let path = data_dir().join("config.toml");
        match std::fs::read_to_string(&path) {
            Ok(content) => toml::from_str(&content).map_err(|e| format!("{}: {}", path.display(), e)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(format!("{}: {}", path.display(), e)),
        }
    }

    /// config.toml with MSM_* environment variables applied on top. The result is only used in
    /// memory — never save it, or environment secrets would end up in the file.
    pub fn load_effective() -> Result<Self, String> {
        let mut cfg = Self::load()?;
        cfg.apply_env(|name| std::env::var(name).ok().filter(|v| !v.is_empty()))?;
        Ok(cfg)
    }

    fn apply_env(&mut self, var: impl Fn(&str) -> Option<String>) -> Result<(), String> {
        let number = |name: &str| -> Result<Option<u64>, String> {
            var(name).map(|v| v.trim().parse().map_err(|_| format!("{} must be a number, got '{}'", name, v))).transpose()
        };

        let web = self.web.get_or_insert_with(Default::default);
        if let Some(port) = number("MSM_WEB_PORT")? {
            web.port = Some(u16::try_from(port).map_err(|_| format!("MSM_WEB_PORT out of range: {}", port))?);
        }
        if let Some(v) = var("MSM_WEB_PASSWORD") { web.password = Some(v); }
        if let Some(v) = var("MSM_API_TOKEN") { web.api_token = Some(v); }
        if let Some(v) = var("MSM_PUBLIC_URL") { web.public_url = Some(v); }
        if let Some(v) = var("MSM_ALLOWED_HOSTS") {
            web.allowed_hosts = v.split(',').map(|h| h.trim().to_string()).filter(|h| !h.is_empty()).collect();
        }
        if let Some(port) = number("MSM_PACK_PORT")? {
            web.pack_port = Some(u16::try_from(port).map_err(|_| format!("MSM_PACK_PORT out of range: {}", port))?);
        }

        let token = var("MSM_DISCORD_TOKEN");
        let guild = number("MSM_DISCORD_GUILD_ID")?;
        let channel = number("MSM_DISCORD_CHANNEL_ID")?;
        if token.is_some() || guild.is_some() || channel.is_some() {
            let d = self.discord.get_or_insert_with(Default::default);
            if let Some(v) = token { d.token = v; }
            if let Some(v) = guild { d.guild_id = v; }
            if let Some(v) = channel { d.channel_id = v; }
        }
        Ok(())
    }

    /// The Discord settings, if the bot has everything it needs to run.
    pub fn discord_bot(&self) -> Option<&DiscordConfig> {
        self.discord.as_ref().filter(|d| !d.token.is_empty() && d.guild_id != 0 && d.channel_id != 0)
    }

    pub fn save(&self) -> Result<(), Box<dyn std::error::Error>> {
        let path = data_dir().join("config.toml");
        let content = toml::to_string_pretty(self)?;
        std::fs::write(path, content)?;
        Ok(())
    }
}

pub async fn discover_instances() -> HashMap<String, crate::state::InstanceState> {
    let instances_dir = data_dir().join("instances");
    let _ = fs::create_dir_all(&instances_dir).await;
    let mut instances = HashMap::new();

    let mut entries = match fs::read_dir(&instances_dir).await {
        Ok(e) => e,
        Err(_) => return instances,
    };

    while let Ok(Some(entry)) = entries.next_entry().await {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        if let Some((id, state)) = load_instance_dir(&path).await {
            instances.insert(id, state);
        }
    }

    instances
}

/// Load a single instance dir, auto-generating msm.toml from run.sh if absent.
pub async fn load_instance_dir(path: &std::path::Path) -> Option<(String, crate::state::InstanceState)> {
    let id = path.file_name()?.to_string_lossy().to_string();
    let msm_toml = path.join("msm.toml");

    let config: InstanceConfig = if msm_toml.exists() {
        let content = fs::read_to_string(&msm_toml).await.ok()?;
        let mut config: InstanceConfig = match toml::from_str(&content) {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!("Failed to parse {}: {}", msm_toml.display(), e);
                return None;
            }
        };
        let server_dir = if config.server.path.is_absolute() { config.server.path.clone() } else { path.join(&config.server.path) };
        let filled = fill_loader_from_run_sh(&mut config.instance, &server_dir);
        if filled {
            tracing::info!("'{}': detected loader {:?} {:?}", id, config.instance.loader, config.instance.loader_version);
        }
        let repaired = repair_minecraft_version(&mut config.instance);
        if let Some(bad) = &repaired {
            tracing::info!("'{}': corrected Minecraft version {} → {}", id, bad, config.instance.minecraft_version);
        }
        if (filled || repaired.is_some())
            && let Err(e) = config.save(path)
        {
            tracing::warn!("'{}': {}", id, e);
        }
        config
    } else {
        // Auto-detect: only import if this has a run.sh
        let auto = auto_detect_config(path)?;
        if let Err(e) = auto.save(path) {
            tracing::warn!("Auto-detected '{}', but: {}", id, e);
        } else {
            tracing::info!("Auto-detected server at '{}', generated msm.toml", path.display());
        }
        auto
    };

    let server_path = if config.server.path.is_absolute() {
        config.server.path.clone()
    } else {
        path.join(&config.server.path)
    };

    let mut resolved = config;
    resolved.server.path = server_path;

    // Migrate instances where server files and MSM metadata share the same directory.
    migrate_server_dir(path, &mut resolved).await;

    Some((
        id.clone(),
        crate::state::InstanceState::new(id, path.to_path_buf(), resolved),
    ))
}

/// Returns Some(config) if the dir has a run.sh and looks like a Minecraft server.
fn auto_detect_config(dir: &std::path::Path) -> Option<InstanceConfig> {
    if !dir.join("run.sh").exists() {
        return None;
    }

    let id = dir.file_name()?.to_string_lossy().to_string();

    let port = std::fs::read_to_string(dir.join("server.properties"))
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("server-port="))
                .and_then(|l| l["server-port=".len()..].trim().parse::<u16>().ok())
        })
        .unwrap_or(25565);

    let loader_info = detect_loader_info(dir);
    let minecraft_version = loader_info.as_ref()
        .map(|i| i.minecraft_version.clone())
        .unwrap_or_else(|| UNKNOWN_VERSION.to_string());
    let loader = loader_info.as_ref().map(|i| i.loader.clone());
    let loader_version = loader_info.as_ref().and_then(|i| i.loader_version.clone());

    Some(InstanceConfig::new(
        InstanceMeta {
            name: id.clone(),
            display_name: None,
            minecraft_version,
            loader,
            loader_version,
            port,
            modrinth_project_id: None,
            modrinth_version_id: None,
            ftb_pack: None,
        },
        ServerConfig {
            path: dir.to_path_buf(),
            java_opts: None,
            java_path: None,
        },
    ))
}

/// Older MSM versions read NeoForge 26.x (for Minecraft 26.x) as Minecraft "1.26.x", a version
/// that doesn't exist: after 1.21 Minecraft switched to year-based versions (26.1, …). Fixes it,
/// from the NeoForge version when there is one; returns the wrong value if it changed.
pub(crate) fn repair_minecraft_version(meta: &mut InstanceMeta) -> Option<String> {
    let rest = meta.minecraft_version.strip_prefix("1.")?;
    if !rest.split('.').next()?.parse::<u32>().is_ok_and(|m| m >= 26) {
        return None;
    }
    let from_loader = meta.loader_version.as_deref()
        .filter(|lv| meta.loader.as_deref() == Some("neoforge") && lv.split('.').next() == rest.split('.').next());
    let correct = match from_loader {
        Some(lv) => crate::setup::neoforge_to_mc(lv),
        None => rest.to_string(),
    };
    Some(std::mem::replace(&mut meta.minecraft_version, correct))
}

/// Servers added without a loader version (Add Existing doesn't ask for one) were shared as
/// vanilla packs. Fills in loader and version, and a Minecraft version that couldn't be detected
/// before, from the server's files; returns whether anything changed.
pub(crate) fn fill_loader_from_run_sh(meta: &mut InstanceMeta, server_dir: &std::path::Path) -> bool {
    let is_minecraft_unknown = meta.minecraft_version == UNKNOWN_VERSION;
    if meta.loader_version.is_some() && !is_minecraft_unknown {
        return false;
    }
    let Some(info) = detect_loader_info(server_dir) else { return false };

    let mut changed = false;
    if meta.loader_version.is_none() {
        changed = info.loader_version.is_some() || meta.loader.as_ref() != Some(&info.loader);
        meta.loader = Some(info.loader);
        meta.loader_version = info.loader_version;
    }
    if is_minecraft_unknown && info.minecraft_version != UNKNOWN_VERSION {
        meta.minecraft_version = info.minecraft_version;
        changed = true;
    }
    changed
}

const UNKNOWN_VERSION: &str = "unknown";
const FABRIC_LAUNCH_JAR: &str = "fabric-server-launch.jar";

struct LoaderInfo {
    minecraft_version: String,
    loader: String,
    loader_version: Option<String>,
}

/// Detect MC version, loader, and loader version from run.sh and the jars it starts.
/// Supports NeoForge, Forge, and Fabric.
fn detect_loader_info(dir: &std::path::Path) -> Option<LoaderInfo> {
    let run_sh = std::fs::read_to_string(dir.join("run.sh")).ok()?;

    // NeoForge: path like /neoforged/neoforge/21.1.172/
    if let Some(idx) = run_sh.find("/neoforged/neoforge/") {
        let after = &run_sh[idx + "/neoforged/neoforge/".len()..];
        let nf_ver = after.split('/').next()?;
        if nf_ver.split('.').count() >= 2 {
            return Some(LoaderInfo {
                minecraft_version: crate::setup::neoforge_to_mc(nf_ver),
                loader: "neoforge".to_string(),
                loader_version: Some(nf_ver.to_string()),
            });
        }
    }

    // Forge: path like /net/minecraftforge/forge/1.20.1-47.3.0/
    if let Some(idx) = run_sh.find("/net/minecraftforge/forge/") {
        let after = &run_sh[idx + "/net/minecraftforge/forge/".len()..];
        let ver_dir = after.split('/').next()?;
        // ver_dir is like "1.20.1-47.3.0"
        let (mc_ver, forge_ver) = ver_dir.split_once('-')?;
        return Some(LoaderInfo {
            minecraft_version: mc_ver.to_string(),
            loader: "forge".to_string(),
            loader_version: Some(forge_ver.to_string()),
        });
    }

    // Fabric: jar named fabric-server-mc.{mc}-loader.{loader}-launcher.{launcher}.jar
    if let Some(idx) = run_sh.find("fabric-server-mc.") {
        let after = &run_sh[idx + "fabric-server-mc.".len()..];
        let mc_end = after.find("-loader.")?;
        let mc_ver = after[..mc_end].to_string();
        let loader_after = &after[mc_end + "-loader.".len()..];
        let loader_end = loader_after.find('-').unwrap_or(loader_after.len());
        let loader_ver = loader_after[..loader_end].to_string();
        return Some(LoaderInfo {
            minecraft_version: mc_ver,
            loader: "fabric".to_string(),
            loader_version: Some(loader_ver),
        });
    }

    // Fabric installer: the jar's name has no versions, so look inside the jars
    if run_sh.contains(FABRIC_LAUNCH_JAR) {
        return Some(LoaderInfo {
            minecraft_version: minecraft_version_from_jar(&dir.join("server.jar"))
                .unwrap_or_else(|| UNKNOWN_VERSION.to_string()),
            loader: "fabric".to_string(),
            loader_version: fabric_loader_from_jar(&dir.join(FABRIC_LAUNCH_JAR)),
        });
    }

    None
}

fn read_jar_entry(jar: &std::path::Path, name: &str) -> Option<String> {
    use std::io::Read;
    let mut archive = zip::ZipArchive::new(std::fs::File::open(jar).ok()?).ok()?;
    let mut text = String::new();
    archive.by_name(name).ok()?.read_to_string(&mut text).ok()?;
    Some(text)
}

/// Mojang's server jar names its version in version.json (Minecraft 1.14 and newer).
fn minecraft_version_from_jar(jar: &std::path::Path) -> Option<String> {
    let version: serde_json::Value = serde_json::from_str(&read_jar_entry(jar, "version.json")?).ok()?;
    Some(version.get("id")?.as_str()?.to_string())
}

/// The launch jar's Class-Path lists the loader as `libraries/net/fabricmc/fabric-loader/<version>/…`.
/// Fabric Loader 0.12.5 and older has no Class-Path, so its version stays unknown.
fn fabric_loader_from_jar(jar: &std::path::Path) -> Option<String> {
    // Manifest lines wrap at 72 bytes; continuation lines start with a space
    let manifest = read_jar_entry(jar, "META-INF/MANIFEST.MF")?.replace("\r\n", "\n").replace("\n ", "");
    let (_, after) = manifest.split_once("net/fabricmc/fabric-loader/")?;
    let (version, _) = after.split_once('/')?;
    Some(version.to_string())
}

/// If server files and MSM metadata share the same directory (the old layout),
/// move the server files out to `servers/{id}/` and update msm.toml in place.
async fn migrate_server_dir(instance_dir: &std::path::Path, config: &mut InstanceConfig) {
    if config.server.path != instance_dir {
        return;
    }

    let id = match instance_dir.file_name() {
        Some(n) => n.to_string_lossy().to_string(),
        None => return,
    };

    let new_server_path = data_dir().join("servers").join(&id);

    if new_server_path.exists() {
        // Already migrated or a conflict — don't touch anything.
        return;
    }

    if fs::create_dir_all(&new_server_path).await.is_err() {
        tracing::warn!("Migration: could not create '{}'", new_server_path.display());
        return;
    }

    // Move everything except MSM metadata files to the new location.
    const KEEP: &[&str] = &["msm.toml", "mods.lock.toml"];
    let mut entries = match fs::read_dir(instance_dir).await {
        Ok(e) => e,
        Err(_) => return,
    };

    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name();
        if KEEP.contains(&name.to_string_lossy().as_ref()) {
            continue;
        }
        let from = entry.path();
        let to = new_server_path.join(&name);
        if let Err(e) = fs::rename(&from, &to).await {
            tracing::warn!("Migration: could not move '{}': {}", from.display(), e);
        }
    }

    config.server.path = new_server_path.clone();

    if let Err(e) = config.save(instance_dir) {
        tracing::warn!("Migration of '{}': {}", id, e);
    }

    tracing::info!(
        "Migrated instance '{}': server files moved to '{}'",
        id,
        new_server_path.display()
    );
}

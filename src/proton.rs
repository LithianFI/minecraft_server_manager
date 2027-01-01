//! Runs Proton's official Drive CLI (<https://github.com/ProtonDriveApps/sdk/tree/main/cli>).
//!
//! The login is kept in `pass`, encrypted with a GPG key without a passphrase, since uploads run
//! unattended. Everything is under `<data dir>/cloud/`, which must stay private.

use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde::Deserialize;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

const COMMAND_TIMEOUT: Duration = Duration::from_secs(300);
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(24 * 3600);
const LOGIN_TIMEOUT: Duration = Duration::from_secs(600);
const MAX_ERROR_CHARS: usize = 300;
pub const ROOT: &str = "/my-files";

#[derive(Debug, Clone, PartialEq)]
pub enum CliError {
    SignedOut,
    Failed(String),
}

impl std::fmt::Display for CliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CliError::SignedOut => write!(f, "Proton Drive has signed MSM out. Connect it again."),
            CliError::Failed(message) => write!(f, "{}", message),
        }
    }
}

impl From<CliError> for String {
    fn from(e: CliError) -> String {
        e.to_string()
    }
}

fn failed(e: impl std::fmt::Display) -> CliError {
    CliError::Failed(e.to_string())
}

/// A file or folder, as `filesystem list --json` prints it.
#[derive(Debug, Deserialize)]
pub struct Node {
    /// Unique, unlike names in the trash
    pub uid: String,
    name: NodeName,
    #[serde(rename = "type")]
    kind: String,
    #[serde(rename = "activeRevision")]
    revision: Option<Revision>,
}

/// The value is an error object when the name couldn't be decrypted
#[derive(Debug, Deserialize)]
struct NodeName {
    ok: bool,
    value: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Revision {
    #[serde(rename = "claimedSize")]
    size: Option<u64>,
}

impl Node {
    pub fn name(&self) -> Option<&str> {
        self.name.value.as_deref().filter(|_| self.name.ok)
    }

    pub fn is_folder(&self) -> bool {
        self.kind == "folder"
    }

    pub fn size(&self) -> Option<u64> {
        self.revision.as_ref()?.size
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TransferSummary {
    transferred_items: u64,
    skipped_items: u64,
    failed_items: u64,
    #[serde(default)]
    failures: Vec<TransferFailure>,
}

#[derive(Deserialize)]
struct TransferFailure {
    error: String,
}

#[derive(Deserialize)]
struct ActionResult {
    uid: String,
    ok: bool,
}

pub struct ProtonCli {
    program: PathBuf,
    home: PathBuf,
}

impl Default for ProtonCli {
    fn default() -> Self {
        ProtonCli { program: "proton-drive".into(), home: crate::config::data_dir().join("cloud") }
    }
}

impl ProtonCli {
    #[cfg(test)]
    pub fn new(program: PathBuf, home: PathBuf) -> Self {
        ProtonCli { program, home }
    }

    pub fn home(&self) -> &Path {
        &self.home
    }

    /// Whether this machine has the CLI and what it needs for storing the login.
    pub fn is_installed(&self) -> bool {
        [self.program.as_path(), Path::new("gpg"), Path::new("pass")].into_iter().all(is_on_path)
    }

    fn command(&self, program: &Path) -> Command {
        let mut command = Command::new(program);
        command
            .env("GNUPGHOME", self.home.join("gnupg"))
            .env("PASSWORD_STORE_DIR", self.home.join("password-store"))
            .env("PROTON_DRIVE_CREDENTIALS_STORE", "pass")
            .env("PROTON_DRIVE_CACHE_DIR", self.home.join("cli"))
            .env("PROTON_DRIVE_LOG_LEVEL", "WARNING")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        command
    }

    async fn run(&self, args: &[&str], limit: Duration) -> Result<String, CliError> {
        self.run_program(&self.program, args, limit).await
    }

    async fn run_program(&self, program: &Path, args: &[&str], limit: Duration) -> Result<String, CliError> {
        let output = tokio::time::timeout(limit, self.command(program).args(args).output())
            .await
            .map_err(|_| CliError::Failed("Proton Drive didn't answer in time".to_string()))?
            .map_err(|e| failed(format!("Couldn't run {}: {}", program.display(), e)))?;
        if output.status.success() {
            return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
        }
        Err(describe_failure(&String::from_utf8_lossy(&output.stderr), &String::from_utf8_lossy(&output.stdout)))
    }

    async fn run_json<T: serde::de::DeserializeOwned>(&self, args: &[&str], limit: Duration) -> Result<T, CliError> {
        let text = self.run(args, limit).await?;
        serde_json::from_str(&text).map_err(|e| failed(format!("Proton's tool gave an unexpected answer: {}", e)))
    }

    /// Creates the place where the login is stored.
    async fn prepare(&self) -> Result<(), CliError> {
        for dir in [self.home.clone(), self.home.join("gnupg")] {
            std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir)
                .and_then(|_| std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)))
                .map_err(|e| failed(format!("Couldn't create '{}': {}", dir.display(), e)))?;
        }
        if self.home.join("password-store/.gpg-id").exists() {
            return Ok(());
        }
        let key = ["--batch", "--yes", "--passphrase", "", "--quick-generate-key", "msm-proton-drive", "default", "default", "never"];
        self.run_program(Path::new("gpg"), &key, COMMAND_TIMEOUT).await?;
        self.run_program(Path::new("pass"), &["init", "msm-proton-drive"], COMMAND_TIMEOUT).await.map(drop)
    }

    /// Signs in through the user's browser. `on_url` gets the address to open there.
    pub async fn login(&self, on_url: impl FnOnce(String)) -> Result<(), CliError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct SignIn { sign_in_url: String }

        self.prepare().await?;
        let mut child = self.command(&self.program).args(["auth", "login", "--json"]).spawn().map_err(failed)?;
        let mut lines = BufReader::new(child.stdout.take().expect("stdout is piped")).lines();
        let sign_in = async {
            let mut on_url = Some(on_url);
            while let Some(line) = lines.next_line().await.map_err(failed)? {
                if let Ok(SignIn { sign_in_url }) = serde_json::from_str(&line)
                    && let Some(on_url) = on_url.take()
                {
                    on_url(sign_in_url);
                }
            }
            child.wait_with_output().await.map_err(failed)
        };
        let output = tokio::time::timeout(LOGIN_TIMEOUT, sign_in)
            .await
            .map_err(|_| failed("Nobody signed in within 10 minutes"))??;
        if !output.status.success() {
            return Err(describe_failure(&String::from_utf8_lossy(&output.stderr), ""));
        }
        // Proves that the login was stored, too
        self.list(ROOT).await.map(drop)
    }

    pub async fn logout(&self) -> Result<(), CliError> {
        self.run(&["auth", "logout"], COMMAND_TIMEOUT).await.map(drop)
    }

    pub async fn list(&self, folder: &str) -> Result<Vec<Node>, CliError> {
        self.run_json(&["filesystem", "list", folder, "--json"], COMMAND_TIMEOUT).await
    }

    /// Creates a folder unless it's there already; returns its path.
    pub async fn ensure_folder(&self, parent: &str, name: &str) -> Result<String, CliError> {
        let exists = self.list(parent).await?.iter().any(|n| n.is_folder() && n.name() == Some(name));
        if !exists {
            self.run(&["filesystem", "create-folder", parent, name], COMMAND_TIMEOUT).await?;
        }
        Ok(format!("{}/{}", parent, name))
    }

    pub async fn upload(&self, file: &Path, folder: &str) -> Result<(), CliError> {
        let file = file.to_str().ok_or_else(|| failed("The backup's path isn't valid text"))?;
        // `replace` also covers a file left by an upload that was cut short
        self.transfer(&["filesystem", "upload", "--json", "-t", "-f", "replace", "-d", "merge", file, folder]).await
    }

    pub async fn download(&self, file: &str, into: &Path) -> Result<(), CliError> {
        let into = into.to_str().ok_or_else(|| failed("The download folder's path isn't valid text"))?;
        self.transfer(&["filesystem", "download", "--json", "-f", "remove", "-d", "merge", file, into]).await
    }

    async fn transfer(&self, args: &[&str]) -> Result<(), CliError> {
        let summary: TransferSummary = self.run_json(args, TRANSFER_TIMEOUT).await?;
        if let Some(failure) = summary.failures.first() {
            return Err(failed(&failure.error));
        }
        if summary.failed_items > 0 || summary.transferred_items + summary.skipped_items == 0 {
            return Err(failed("Proton Drive didn't transfer the file"));
        }
        Ok(())
    }

    /// Deletes a file for good. By ID, because the user's trash may hold one with the same name.
    pub async fn delete(&self, uid: &str) -> Result<(), CliError> {
        self.act("trash", &format!("{}/{}", ROOT, uid), uid).await?;
        self.act("delete", &format!("/trash/{}", uid), uid).await
    }

    async fn act(&self, action: &str, path: &str, uid: &str) -> Result<(), CliError> {
        let results: Vec<ActionResult> = self.run_json(&["filesystem", action, path, "--json"], COMMAND_TIMEOUT).await?;
        match results.iter().any(|r| r.ok && r.uid == uid) {
            true => Ok(()),
            false => Err(failed(format!("Proton Drive couldn't {} an old backup", action))),
        }
    }
}

fn is_on_path(program: &Path) -> bool {
    if program.is_absolute() {
        return program.exists();
    }
    std::env::var_os("PATH").is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(program).is_file()))
}

fn describe_failure(stderr: &str, stdout: &str) -> CliError {
    if stderr.contains("need to login first") {
        return CliError::SignedOut;
    }
    // A failed transfer still prints its summary
    if let Ok(TransferSummary { failures, .. }) = serde_json::from_str(stdout.trim())
        && let Some(failure) = failures.first()
    {
        return failed(&failure.error);
    }
    let line = stderr.lines().map(str::trim).find(|l| !l.is_empty() && !l.starts_with("===")).unwrap_or("Proton's tool failed");
    CliError::Failed(line.trim_start_matches("Trace: ").chars().take(MAX_ERROR_CHARS).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_tools_output() {
        let nodes: Vec<Node> = serde_json::from_str(r#"[
{"uid":"v~1","name":{"ok":true,"value":"b.tar.zst"},"type":"file","activeRevision":{"claimedSize":42,"x":1},"extra":{}},
{"uid":"v~2","name":{"ok":false,"error":{"name":"x"}},"type":"folder"}
]"#).unwrap();
        assert_eq!((nodes[0].name(), nodes[0].size(), nodes[0].is_folder()), (Some("b.tar.zst"), Some(42), false));
        assert_eq!((nodes[1].name(), nodes[1].size(), nodes[1].is_folder()), (None, None, true));
    }

    #[test]
    fn explains_failures() {
        assert_eq!(describe_failure("You need to login first\n", ""), CliError::SignedOut);
        assert_eq!(describe_failure("=====\nTrace: Error: no network\n  at x", "").to_string(), "Error: no network");
        let summary = r#"{"transferredItems":0,"transferredBytes":0,"skippedItems":0,"failedItems":1,"failures":[{"name":"b","error":"Storage full"}]}"#;
        assert_eq!(describe_failure("", summary).to_string(), "Storage full");
    }
}

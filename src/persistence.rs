//! Crash-resistant local file persistence helpers.

use std::{
    fs::{File, OpenOptions},
    io::Write,
    path::Path,
    sync::OnceLock,
};

pub trait SnapshotMirror: Send + Sync {
    fn store(&self, path: &Path, data: &[u8]) -> anyhow::Result<()>;
    fn load(&self, path: &Path) -> anyhow::Result<Option<Vec<u8>>>;
    fn health(&self) -> anyhow::Result<()> {
        Ok(())
    }
}

static SNAPSHOT_MIRROR: OnceLock<anyhow::Result<Option<Box<dyn SnapshotMirror>>>> = OnceLock::new();

/// Atomically replace a file and fsync both file content and the parent directory.
pub fn atomic_write(path: &Path, data: &[u8]) -> anyhow::Result<()> {
    let mirror = snapshot_mirror()?;
    atomic_write_with_mirror(path, data, mirror)
}

/// Remove temporary snapshots left behind by an interrupted/crashed atomic
/// write. `atomic_write_local` cleans its own temp file on normal errors, but
/// SIGKILL/power loss can leave `name.tmp-<uuid>` siblings that would otherwise
/// accumulate (the FPK data directory accumulated hundreds of MB this way).
/// Only files older than `max_age` are touched; callers invoke this at startup
/// before any writer is running.
pub fn cleanup_stale_temp_files(dir: &Path, max_age: std::time::Duration) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let now = std::time::SystemTime::now();
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name.to_string_lossy().contains(".tmp-") {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let Ok(modified) = metadata.modified() else {
            continue;
        };
        if now.duration_since(modified).map_or(true, |age| age < max_age) {
            continue;
        }
        let path = entry.path();
        match std::fs::remove_file(&path) {
            Ok(()) => {
                removed += 1;
                tracing::info!(path = %path.display(), "Removed stale temporary snapshot");
            }
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "Failed to remove stale temporary snapshot");
            }
        }
    }
    removed
}

fn atomic_write_with_mirror(
    path: &Path,
    data: &[u8],
    mirror: Option<&dyn SnapshotMirror>,
) -> anyhow::Result<()> {
    // High-churn/derived/large snapshots (index.json, multi-MB docs/tasks/logs)
    // and credentials must not be copied into PostgreSQL on every write. Doing
    // so previously inflated the mirror TOAST table to hundreds of GB. The
    // local atomic snapshot remains the source of truth; small state files are
    // still mirrored for recovery.
    let mirror = mirror.filter(|_| {
        if state_mirror_allowed(path, data) {
            true
        } else {
            log_mirror_skip(path);
            false
        }
    });
    let previous = if mirror.is_some() {
        match std::fs::read(path) {
            Ok(previous) => Some(previous),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        }
    } else {
        None
    };
    atomic_write_local(path, data)?;
    if let Some(mirror) = mirror
        && let Err(error) = mirror.store(path, data)
    {
        let rollback = match previous {
            Some(previous) => atomic_write_local(path, &previous),
            None => match std::fs::remove_file(path) {
                Ok(()) => sync_parent(path),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error.into()),
            },
        };
        if let Err(rollback_error) = rollback {
            tracing::error!(
                path = %path.display(), %error, %rollback_error,
                "Snapshot mirror write and local rollback both failed"
            );
            anyhow::bail!(
                "snapshot mirror write failed: {error:#}; local rollback failed for {}: {rollback_error:#}. Check state directory permissions and storage, then repair the local snapshot before retrying.",
                path.display()
            );
        }
        return Err(error);
    }
    Ok(())
}

const STATE_MIRROR_MAX_BYTES: usize = 4 << 20;

/// Files that may be copied into the PostgreSQL snapshot mirror. Keep this
/// deliberately conservative: the local JSON file is the source of truth and
/// large/derived snapshots can be rebuilt.
fn state_mirror_allowed(path: &Path, data: &[u8]) -> bool {
    let name = path.file_name().and_then(|name| name.to_str()).unwrap_or("");
    if matches!(name, "index.json" | "pg_credentials.json" | ".env") {
        return false;
    }
    data.len() <= STATE_MIRROR_MAX_BYTES
}

fn log_mirror_skip(path: &Path) {
    static LOGGED: OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> = OnceLock::new();
    let logged = LOGGED.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()));
    let key = path.display().to_string();
    if let Ok(mut logged) = logged.lock()
        && logged.insert(key)
    {
        tracing::warn!(
            path = %path.display(),
            "Skipping PostgreSQL state mirror for large, derived or credential snapshot; local file remains authoritative"
        );
    }
}

/// Only explicit truthy values disable fsync. Previously any value (including
/// `0`) disabled it because the code checked only whether the variable existed.
fn no_fsync_enabled() -> bool {
    std::env::var("RAYRAG_NO_FSYNC")
        .ok()
        .is_some_and(|value| matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
}

fn atomic_write_local(path: &Path, data: &[u8]) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("tmp-{}", uuid::Uuid::new_v4()));
    let result = (|| -> anyhow::Result<()> {
        let mut file = OpenOptions::new().create_new(true).write(true).open(&tmp)?;
        file.write_all(data)?;
        // 容器 overlay 文件系统上 fsync 极慢（~10s/次）。RAYRAG_NO_FSYNC=1
        // 跳过 fsync 换取吞吐（崩溃时最多丢最后一次快照，JSON 可重建）。
        if !no_fsync_enabled() {
            file.sync_all()?;
        }
        drop(file);
        std::fs::rename(&tmp, path)?;
        if !no_fsync_enabled() {
            sync_parent(path)?;
        }
        Ok(())
    })();
    if result.is_err() {
        std::fs::remove_file(&tmp).ok();
    }
    result
}

/// Restore a missing local state file from the configured PostgreSQL mirror.
pub fn restore_if_missing(path: &Path) -> anyhow::Result<bool> {
    restore_if_missing_with_mirror(path, snapshot_mirror()?)
}

/// Atomically persist a serializable value as pretty JSON (mirror-aware).
///
/// Reuses [`atomic_write`] so a configured PostgreSQL snapshot mirror stores
/// the same payload that lands on disk, and a mirror failure rolls the local
/// file back. Used by the store layer for Infinity-style table lifecycle
/// state (per-table vector dimension registries).
pub fn save_json<T: serde::Serialize>(path: &Path, value: &T) -> anyhow::Result<()> {
    let data = serde_json::to_vec_pretty(value)?;
    atomic_write(path, &data)
}

/// Load a deserializable value from a JSON state file.
///
/// A missing file yields `Ok(None)` (fresh-state semantics); corrupt JSON is
/// an error so callers never silently rebuild over a damaged snapshot.
pub fn load_json<T: serde::de::DeserializeOwned>(path: &Path) -> anyhow::Result<Option<T>> {
    match std::fs::read(path) {
        Ok(data) => Ok(Some(serde_json::from_slice(&data)?)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Load a JSON state file that must never be read as "no data".
///
/// The failure this guards against is quiet and destructive: a corrupt or old-schema
/// file deserialises to an empty collection, the page shows nothing, and the next save
/// writes that emptiness over the real records. Refusing to boot would be the other
/// extreme — one damaged side-file must not take the whole service down.
///
/// So the damaged file is **kept** (moved to `<path>.corrupt-<timestamp>`), the reason is
/// logged at error level, and the caller starts from the type's default. Nothing is
/// destroyed and nothing is silent.
pub fn load_json_or_quarantine<T>(path: &Path) -> anyhow::Result<T>
where
    T: serde::de::DeserializeOwned + Default,
{
    let data = match std::fs::read(path) {
        Ok(data) => data,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(T::default()),
        Err(error) => return Err(error.into()),
    };
    match serde_json::from_slice::<T>(&data) {
        Ok(value) => Ok(value),
        Err(error) => {
            let backup = path.with_extension(format!(
                "json.corrupt-{}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|elapsed| elapsed.as_millis())
                    .unwrap_or_default()
            ));
            tracing::error!(
                %error,
                path = %path.display(),
                backup = %backup.display(),
                "State file is not readable as this schema; keeping it as a backup and starting empty"
            );
            if let Err(rename_error) = std::fs::rename(path, &backup) {
                tracing::error!(
                    %rename_error,
                    path = %path.display(),
                    "Failed to move the damaged state file aside; it will be overwritten on the next save"
                );
            }
            Ok(T::default())
        }
    }
}

/// Probe the configured PostgreSQL snapshot mirror. `Ok(false)` means the
/// optional mirror is disabled; an enabled but unreachable mirror is an error.
pub fn snapshot_mirror_health() -> anyhow::Result<bool> {
    let Some(mirror) = snapshot_mirror()? else {
        return Ok(false);
    };
    mirror.health()?;
    Ok(true)
}

fn restore_if_missing_with_mirror(
    path: &Path,
    mirror: Option<&dyn SnapshotMirror>,
) -> anyhow::Result<bool> {
    if path.exists() {
        return Ok(false);
    }
    let Some(mirror) = mirror else {
        return Ok(false);
    };
    let Some(data) = mirror.load(path)? else {
        return Ok(false);
    };
    atomic_write_local(path, &data)?;
    Ok(true)
}

fn snapshot_mirror() -> anyhow::Result<Option<&'static dyn SnapshotMirror>> {
    let mirror = SNAPSHOT_MIRROR.get_or_init(configure_snapshot_mirror);
    match mirror {
        Ok(Some(mirror)) => Ok(Some(mirror.as_ref())),
        Ok(None) => Ok(None),
        Err(error) => anyhow::bail!(error.to_string()),
    }
}

fn configure_snapshot_mirror() -> anyhow::Result<Option<Box<dyn SnapshotMirror>>> {
    #[cfg(feature = "postgres-backend")]
    {
        postgres_backend::from_env()
            .map(|mirror| mirror.map(|mirror| Box::new(mirror) as Box<dyn SnapshotMirror>))
    }
    #[cfg(not(feature = "postgres-backend"))]
    {
        if std::env::var("RAYRAG_POSTGRES_URL")
            .ok()
            .is_some_and(|url| !url.trim().is_empty())
        {
            anyhow::bail!(
                "RAYRAG_POSTGRES_URL is set but RayRAG was built without --features postgres-backend"
            );
        }
        Ok(None)
    }
}

/// A DSN safe to print in a log or an error message.
///
/// Connection failures are the most common first-deployment error, so the message has
/// to name the endpoint — but a startup banner or an error report must never leak the
/// database password.
pub fn redact_dsn(url: &str) -> String {
    let Some(scheme_end) = url.find("://") else {
        return "<unparsable DSN>".to_string();
    };
    let (scheme, rest) = url.split_at(scheme_end + 3);
    let Some(at) = rest.rfind('@') else {
        return format!("{scheme}{rest}");
    };
    let (credentials, host) = rest.split_at(at);
    match credentials.split_once(':') {
        Some((user, _)) => format!("{scheme}{user}:***{host}"),
        None => format!("{scheme}{credentials}{host}"),
    }
}

/// Where the rotated PostgreSQL DSN lives. It sits inside the state volume so a
/// container re-create keeps the credential even though the compose environment
/// still carries the old password; startup applies it over the process env.
pub const POSTGRES_CREDENTIALS_FILE: &str = "pg_credentials.json";

pub fn postgres_credentials_path(static_dir: &str) -> std::path::PathBuf {
    // Keep credentials OUT of the directory served by `ServeDir`. The file used
    // to live in `static/` and was downloadable without authentication at
    // `/pg_credentials.json`; it now sits beside (never inside) the static root.
    let static_path = std::path::Path::new(static_dir);
    let state_dir = static_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(static_path);
    state_dir.join(POSTGRES_CREDENTIALS_FILE)
}

/// Pre-v0.130.144 location (inside the HTTP static root). Read only for the
/// one-time startup migration below.
fn legacy_postgres_credentials_path(static_dir: &str) -> std::path::PathBuf {
    std::path::Path::new(static_dir).join(POSTGRES_CREDENTIALS_FILE)
}

/// Persist the rotated DSN after ALTER ROLE, with owner-only permissions.
pub fn persist_postgres_url(static_dir: &str, url: &str) -> anyhow::Result<()> {
    let path = postgres_credentials_path(static_dir);
    let payload = serde_json::to_vec(&serde_json::json!({ "url": url }))?;
    atomic_write(&path, &payload)?;
    restrict_credential_permissions(&path)?;
    // A stale copy inside the static root must not remain downloadable.
    let legacy = legacy_postgres_credentials_path(static_dir);
    if legacy != path {
        let _ = std::fs::remove_file(legacy);
    }
    Ok(())
}

/// Apply a persisted rotated DSN before any store opens its connection. An
/// explicit compose environment value is intentionally overridden: the saved
/// credential is the one that matches the live database role.
pub fn apply_persisted_postgres_url(static_dir: &str) -> anyhow::Result<()> {
    let path = postgres_credentials_path(static_dir);
    let legacy = legacy_postgres_credentials_path(static_dir);
    if legacy != path && legacy.exists() {
        if !path.exists() {
            std::fs::rename(&legacy, &path).map_err(|error| {
                anyhow::anyhow!(
                    "Cannot move the PostgreSQL credential out of the public static directory ({} -> {}): {error}. Move it manually and restore user-only permissions, then restart RayRAG.",
                    legacy.display(),
                    path.display()
                )
            })?;
            tracing::warn!(
                legacy = %legacy.display(),
                migrated = %path.display(),
                "Moved PostgreSQL credential out of the HTTP static directory"
            );
        } else {
            let _ = std::fs::remove_file(&legacy);
        }
    }
    if path.exists() {
        restrict_credential_permissions(&path)?;
    }
    let url = load_postgres_url(&path).map_err(|error| {
        anyhow::anyhow!(
            "Cannot load the saved PostgreSQL credential at {}: {error}. Restore this file from a trusted backup or repair its JSON url field to match the current database credential, then restart RayRAG. Keep the password private.",
            path.display()
        )
    })?;
    let Some(url) = url else {
        return Ok(());
    };
    unsafe { std::env::set_var("RAYRAG_POSTGRES_URL", url) };
    tracing::info!(
        "applied the rotated PostgreSQL credential saved at {}",
        path.display()
    );
    Ok(())
}

fn restrict_credential_permissions(path: &Path) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

fn load_postgres_url(path: &Path) -> anyhow::Result<Option<String>> {
    let payload = match std::fs::read(path) {
        Ok(payload) => payload,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    // Serde errors can include the input value. Credential diagnostics must
    // describe the schema without reproducing any part of the saved secret.
    let value: serde_json::Value = serde_json::from_slice(&payload)
        .map_err(|_| anyhow::anyhow!("the credential file must contain valid UTF-8 JSON"))?;
    let url = value
        .get("url")
        .and_then(serde_json::Value::as_str)
        .filter(|url| !url.trim().is_empty())
        .ok_or_else(|| {
            anyhow::anyhow!("the credential file requires a nonempty string url field")
        })?;
    let parsed = url::Url::parse(url)
        .map_err(|_| anyhow::anyhow!("the saved url is not a valid PostgreSQL connection URL"))?;
    if !matches!(parsed.scheme(), "postgres" | "postgresql") || parsed.username().is_empty() {
        anyhow::bail!(
            "the saved url must use postgres:// or postgresql:// and include a database user"
        );
    }
    Ok(Some(url.to_string()))
}
/// Persist both connection files before committing the role password change.
/// File failures roll back the database transaction and restore previous files.
#[cfg(feature = "postgres-backend")]
pub fn sync_postgres_admin_password(
    new_password: &str,
    static_dir: &str,
    env_path: &Path,
) -> anyhow::Result<Option<String>> {
    // The DSN, file backups and commit must use one credential generation.
    static ROTATION_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = ROTATION_LOCK
        .lock()
        .map_err(|_| anyhow::anyhow!("the PostgreSQL credential rotation lock is poisoned"))?;
    let Some(url) = std::env::var("RAYRAG_POSTGRES_URL")
        .ok()
        .filter(|value| !value.trim().is_empty())
    else {
        return Ok(None);
    };
    let updated = sync_postgres_admin_password_at(&url, new_password, static_dir, env_path)?;
    unsafe { std::env::set_var("RAYRAG_POSTGRES_URL", &updated) };
    Ok(Some(updated))
}

#[cfg(feature = "postgres-backend")]
fn sync_postgres_admin_password_at(
    url: &str,
    new_password: &str,
    static_dir: &str,
    env_path: &Path,
) -> anyhow::Result<String> {
    if new_password.len() < 6 || new_password.bytes().any(|byte| byte == 0) {
        anyhow::bail!(
            "the new password must be at least 6 characters and cannot contain NUL bytes"
        );
    }
    let mut parsed = url::Url::parse(url)
        .map_err(|_| anyhow::anyhow!("RAYRAG_POSTGRES_URL is not a valid PostgreSQL URL"))?;
    if parsed.username().is_empty() {
        anyhow::bail!("RAYRAG_POSTGRES_URL has no user; cannot sync the administrator password");
    }
    parsed
        .set_password(Some(
            &url::form_urlencoded::byte_serialize(new_password.as_bytes())
                .collect::<String>()
                .replace('+', "%20"),
        ))
        .map_err(|_| anyhow::anyhow!("cannot rewrite the password in RAYRAG_POSTGRES_URL"))?;
    let updated = parsed.to_string();
    let credential_path = postgres_credentials_path(static_dir);
    let credential_backup = ConnectionFileBackup::read(&credential_path)?;
    let env_backup = ConnectionFileBackup::read(env_path)?;
    let mut client = postgres::Client::connect(url, postgres::NoTls).map_err(|error| {
        anyhow::anyhow!(
            "cannot connect to PostgreSQL at {} to sync the administrator password: {error}",
            redact_dsn(url)
        )
    })?;
    let result = (|| -> anyhow::Result<()> {
        let mut transaction = client.transaction()?;
        // PostgreSQL quotes the authenticated role and password, including
        // encoded usernames, apostrophes and nonstandard string settings.
        let statement: String = transaction
            .query_one(
                "SELECT format('ALTER ROLE %I PASSWORD %L', current_user, $1::text)",
                &[&new_password],
            )?
            .get(0);
        transaction.batch_execute(&statement)?;
        persist_postgres_url(static_dir, &updated)?;
        crate::api::setup::write_env_file(
            env_path,
            &[("RAYRAG_POSTGRES_URL".to_string(), updated.clone())],
        )?;
        transaction.commit()?;
        Ok(())
    })();
    if let Err(error) = result {
        let mut recovery_errors = Vec::new();
        for backup in [&credential_backup, &env_backup] {
            if let Err(recovery_error) = backup.restore() {
                recovery_errors.push(recovery_error.to_string());
            }
        }
        if !recovery_errors.is_empty() {
            anyhow::bail!(
                "PostgreSQL credential synchronization failed: {error}. Connection file recovery also failed: {}. Restore the saved credential and env from a trusted backup before restarting.",
                recovery_errors.join("; ")
            );
        }
        anyhow::bail!(
            "PostgreSQL credential synchronization failed: {error}; connection files restored"
        );
    }
    Ok(updated)
}

#[cfg(not(feature = "postgres-backend"))]
pub fn sync_postgres_admin_password(
    _new_password: &str,
    _static_dir: &str,
    _env_path: &Path,
) -> anyhow::Result<Option<String>> {
    Ok(None)
}

#[cfg(feature = "postgres-backend")]
struct ConnectionFileBackup {
    path: std::path::PathBuf,
    content: Option<Vec<u8>>,
    permissions: Option<std::fs::Permissions>,
}

#[cfg(feature = "postgres-backend")]
impl ConnectionFileBackup {
    fn read(path: &Path) -> anyhow::Result<Self> {
        let content = match std::fs::read(path) {
            Ok(content) => Some(content),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        let permissions = if content.is_some() {
            Some(std::fs::metadata(path)?.permissions())
        } else {
            None
        };
        Ok(Self {
            path: path.to_path_buf(),
            content,
            permissions,
        })
    }

    fn restore(&self) -> anyhow::Result<()> {
        if Self::read(&self.path)?.content == self.content {
            return Ok(());
        }
        match &self.content {
            Some(content) => {
                if let Err(error) = atomic_write(&self.path, content) {
                    // Environment files can be mounted individually by Docker.
                    if error
                        .downcast_ref::<std::io::Error>()
                        .and_then(|error| error.raw_os_error())
                        != Some(16)
                    {
                        return Err(error);
                    }
                    let mut file = OpenOptions::new()
                        .write(true)
                        .truncate(true)
                        .open(&self.path)?;
                    file.write_all(content)?;
                    file.sync_all()?;
                }
                if let Some(permissions) = &self.permissions {
                    std::fs::set_permissions(&self.path, permissions.clone())?;
                }
            }
            None => {
                std::fs::remove_file(&self.path)?;
                sync_parent(&self.path)?;
            }
        }
        Ok(())
    }
}
/// Fsync a directory after creating, renaming, or removing an entry in it.
pub fn sync_parent(path: &Path) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        File::open(parent)?.sync_all()?;
    }
    Ok(())
}

#[cfg(feature = "postgres-backend")]
mod postgres_backend {
    use super::SnapshotMirror;
    use postgres::{Client, NoTls};
    use std::path::Path;
    use std::sync::mpsc;

    const CREATE_TABLE: &str = r#"
        CREATE TABLE IF NOT EXISTS rayrag_state_snapshots (
            path_key TEXT PRIMARY KEY,
            payload BYTEA NOT NULL,
            checksum TEXT NOT NULL,
            updated_at BIGINT NOT NULL
        )
    "#;

    pub struct PostgresSnapshotMirror {
        requests: mpsc::Sender<DatabaseRequest>,
        namespace: String,
    }

    enum DatabaseRequest {
        Store {
            path_key: String,
            payload: Vec<u8>,
            response: mpsc::Sender<anyhow::Result<()>>,
        },
        Load {
            path_key: String,
            response: mpsc::Sender<anyhow::Result<Option<Vec<u8>>>>,
        },
        Health {
            response: mpsc::Sender<anyhow::Result<()>>,
        },
    }

    pub fn from_env() -> anyhow::Result<Option<PostgresSnapshotMirror>> {
        let Some(url) = std::env::var("RAYRAG_POSTGRES_URL")
            .ok()
            .filter(|url| !url.trim().is_empty())
        else {
            return Ok(None);
        };
        let required_version = std::env::var("RAYRAG_POSTGRES_REQUIRED_VERSION")
            .ok()
            .filter(|value| !value.trim().is_empty());
        let namespace = std::env::var("RAYRAG_POSTGRES_NAMESPACE")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| "default".into());
        start_mirror(url, required_version, namespace).map(Some)
    }

    /// Connect the snapshot worker with bounded connection setup and TCP
    /// keepalives. Without these a dead network connection could block a
    /// mirror write forever (and had to be restarted to recover).
    fn connect_snapshot_client(
        url: &str,
        required_version: Option<&str>,
    ) -> anyhow::Result<Client> {
        let mut config: postgres::Config = url.parse().map_err(|_| {
            anyhow::anyhow!(
                "invalid PostgreSQL connection URL for the snapshot mirror at {}",
                super::redact_dsn(url)
            )
        })?;
        config
            .connect_timeout(std::time::Duration::from_secs(10))
            .keepalives(true)
            .keepalives_idle(std::time::Duration::from_secs(60))
            .keepalives_interval(std::time::Duration::from_secs(10))
            .keepalives_retries(3);
        let mut client = config.connect(NoTls).map_err(|error| {
            // The driver's own message is just "db error": name the endpoint and say what
            // to do, otherwise a first deployment fails with nothing to act on.
            anyhow::anyhow!(
                "cannot connect to PostgreSQL at {}: {error}. Start the bundled database (`docker compose up -d postgres`), or point RAYRAG_POSTGRES_URL at a reachable server, or leave RAYRAG_POSTGRES_URL empty to use the built-in file store.",
                super::redact_dsn(url)
            )
        })?;
        let version_num: i32 = client
            .query_one("SELECT current_setting('server_version_num')::int4", &[])?
            .get(0);
        let version: String = client.query_one("SHOW server_version", &[])?
            .get(0);
        if let Some(required) = required_version
            && !version.starts_with(required)
        {
            anyhow::bail!("PostgreSQL version mismatch: server={version}, required={required}");
        }
        if version_num / 10_000 != 18 {
            anyhow::bail!("Unsupported PostgreSQL server version: {version}; expected 18.x");
        }
        client.batch_execute(CREATE_TABLE)?;
        // Bound lock/statement waits on this session so a stuck database cannot
        // hold the worker (and every snapshot write) indefinitely.
        client.batch_execute("SET statement_timeout = 30000")?;
        Ok(client)
    }
    fn start_mirror(
        url: String,
        required_version: Option<String>,
        namespace: String,
    ) -> anyhow::Result<PostgresSnapshotMirror> {
        let (requests, receiver) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("rayrag-postgres-snapshot".into())
            .spawn(move || {
                let result =
                    run_database_worker(&url, required_version.as_deref(), receiver, &ready_tx);
                if let Err(error) = result {
                    let _ = ready_tx.try_send(Err(error));
                }
            })?;
        ready_rx
            .recv()
            .map_err(|_| anyhow::anyhow!("PostgreSQL snapshot worker stopped during startup"))??;
        Ok(PostgresSnapshotMirror {
            requests,
            namespace,
        })
    }

    fn run_database_worker(
        url: &str,
        required_version: Option<&str>,
        receiver: mpsc::Receiver<DatabaseRequest>,
        ready: &mpsc::SyncSender<anyhow::Result<()>>,
    ) -> anyhow::Result<()> {
        let mut client = connect_snapshot_client(url, required_version)?;
        ready
            .send(Ok(()))
            .map_err(|_| anyhow::anyhow!("PostgreSQL snapshot startup receiver stopped"))?;
        for request in receiver {
            match request {
                DatabaseRequest::Store {
                    path_key,
                    payload,
                    response,
                } => {
                    // Retry deadlock/serialization aborts with exponential
                    // backoff (mirrors RAGFlow retry_deadlock_operation), and
                    // rebuild the session once if the connection went away.
                    let first = retry_pg_write(|| {
                        store_snapshot(&mut client, &path_key, &payload)
                    });
                    let result = match first {
                        Ok(()) => Ok(()),
                        Err(first) => match connect_snapshot_client(url, required_version) {
                            Ok(new_client) => {
                                tracing::warn!(error = %first, "PostgreSQL snapshot store failed; reconnected and retrying");
                                client = new_client;
                                retry_pg_write(|| {
                                    store_snapshot(&mut client, &path_key, &payload)
                                })
                            }
                            Err(reconnect) => Err(anyhow::anyhow!(
                                "snapshot mirror store failed: {first}; reconnect failed: {reconnect}"
                            )),
                        },
                    };
                    let _ = response.send(result);
                }
                DatabaseRequest::Load { path_key, response } => {
                    let result = match load_snapshot(&mut client, &path_key) {
                        Ok(value) => Ok(value),
                        Err(first) => match connect_snapshot_client(url, required_version) {
                            Ok(new_client) => {
                                tracing::warn!(error = %first, "PostgreSQL snapshot load failed; reconnected and retrying");
                                client = new_client;
                                load_snapshot(&mut client, &path_key)
                            }
                            Err(reconnect) => Err(anyhow::anyhow!(
                                "snapshot mirror load failed: {first}; reconnect failed: {reconnect}"
                            )),
                        },
                    };
                    let _ = response.send(result);
                }
                DatabaseRequest::Health { response } => {
                    let first = client
                        .simple_query("SELECT 1")
                        .map(|_| ())
                        .map_err(anyhow::Error::from);
                    let result = match first {
                        Ok(()) => Ok(()),
                        Err(first) => match connect_snapshot_client(url, required_version) {
                            Ok(new_client) => {
                                tracing::warn!(error = %first, "PostgreSQL snapshot health check failed; reconnected");
                                client = new_client;
                                Ok(())
                            }
                            Err(reconnect) => Err(anyhow::anyhow!(
                                "snapshot mirror health check failed: {first}; reconnect failed: {reconnect}"
                            )),
                        },
                    };
                    let _ = response.send(result);
                }
            }
        }
        Ok(())
    }

    impl SnapshotMirror for PostgresSnapshotMirror {
        fn store(&self, path: &Path, data: &[u8]) -> anyhow::Result<()> {
            let path_key = snapshot_key(&self.namespace, path);
            let (response, result) = mpsc::channel();
            self.requests
                .send(DatabaseRequest::Store {
                    path_key,
                    payload: data.to_vec(),
                    response,
                })
                .map_err(|_| anyhow::anyhow!("PostgreSQL snapshot worker stopped"))?;
            result
                .recv()
                .map_err(|_| anyhow::anyhow!("PostgreSQL snapshot worker dropped response"))?
        }

        fn load(&self, path: &Path) -> anyhow::Result<Option<Vec<u8>>> {
            let path_key = snapshot_key(&self.namespace, path);
            let (response, result) = mpsc::channel();
            self.requests
                .send(DatabaseRequest::Load { path_key, response })
                .map_err(|_| anyhow::anyhow!("PostgreSQL snapshot worker stopped"))?;
            result
                .recv()
                .map_err(|_| anyhow::anyhow!("PostgreSQL snapshot worker dropped response"))?
        }

        fn health(&self) -> anyhow::Result<()> {
            let (response, result) = mpsc::channel();
            self.requests
                .send(DatabaseRequest::Health { response })
                .map_err(|_| anyhow::anyhow!("PostgreSQL snapshot worker stopped"))?;
            result
                .recv_timeout(std::time::Duration::from_secs(5))
                .map_err(|error| anyhow::anyhow!("PostgreSQL health probe timed out: {error}"))?
        }
    }

    fn store_snapshot(client: &mut Client, path_key: &str, data: &[u8]) -> anyhow::Result<()> {
        let mut transaction = client.transaction()?;
        transaction.query_one(
            "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
            &[&path_key],
        )?;
        transaction.execute(
            r#"
                INSERT INTO rayrag_state_snapshots
                    (path_key, payload, checksum, updated_at)
                VALUES
                    ($1, $2, $3, $4)
                ON CONFLICT (path_key) DO UPDATE SET
                    payload = EXCLUDED.payload,
                    checksum = EXCLUDED.checksum,
                    updated_at = EXCLUDED.updated_at
            "#,
            &[&path_key, &data, &checksum(data), &now_ms()],
        )?;
        transaction.commit()?;
        Ok(())
    }

    fn load_snapshot(client: &mut Client, path_key: &str) -> anyhow::Result<Option<Vec<u8>>> {
        let row = client.query_opt(
            "SELECT payload, checksum FROM rayrag_state_snapshots WHERE path_key = $1",
            &[&path_key],
        )?;
        let Some(row) = row else {
            return Ok(None);
        };
        let payload: Vec<u8> = row.get(0);
        let expected_checksum: String = row.get(1);
        let actual_checksum = checksum(&payload);
        if actual_checksum != expected_checksum {
            anyhow::bail!(
                "PostgreSQL snapshot checksum mismatch for {path_key}: expected {expected_checksum}, got {actual_checksum}"
            );
        }
        Ok(Some(payload))
    }

    fn snapshot_key(namespace: &str, path: &Path) -> String {
        format!("{namespace}:{}", path.display())
    }

    fn checksum(data: &[u8]) -> String {
        format!("{:016x}", xxhash_rust::xxh3::xxh3_64(data))
    }

    fn now_ms() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64
    }

    /// True when the SQLSTATE is a retryable PostgreSQL failure: 40P01
    /// (deadlock_detected) or 40001 (serialization_failure). Mirrors
    /// RAGFlow `_is_deadlock_error` (common_service.py) which retries
    /// MySQL/OceanBase errorcode 1213.
    fn is_retryable_sqlstate(code: &str) -> bool {
        code == "40P01" || code == "40001"
    }

    /// True when the error is a retryable PostgreSQL failure (deadlock or
    /// serialization failure).
    fn is_retryable_pg_error(error: &anyhow::Error) -> bool {
        let Some(pg_error) = error.downcast_ref::<postgres::Error>() else {
            return false;
        };
        pg_error
            .code()
            .map(|code| is_retryable_sqlstate(code.code()))
            .unwrap_or(false)
    }

    /// Retry a full snapshot write with exponential backoff when PostgreSQL
    /// aborts the transaction with a deadlock or serialization failure.
    /// Mirrors RAGFlow `retry_deadlock_operation` (3 attempts, 0.1s base).
    fn retry_pg_write<F>(operation: F) -> anyhow::Result<()>
    where
        F: FnMut() -> anyhow::Result<()>,
    {
        retry_pg_write_with(operation, is_retryable_pg_error)
    }

    /// Predicate-injected retry loop (the production predicate cannot be
    /// unit-tested with a real postgres::Error because its constructors are
    /// crate-private, so the loop itself is tested with a stub predicate).
    fn retry_pg_write_with<F, P>(mut operation: F, is_retryable: P) -> anyhow::Result<()>
    where
        F: FnMut() -> anyhow::Result<()>,
        P: Fn(&anyhow::Error) -> bool,
    {
        let mut delay = 0.1f64;
        for attempt in 0..3 {
            match operation() {
                Ok(ok) => return Ok(ok),
                Err(error) => {
                    if !is_retryable(&error) || attempt >= 2 {
                        return Err(error);
                    }
                    tracing::warn!(
                        "postgres snapshot write aborted by deadlock/serialization, retrying ({}/3): {error}",
                        attempt + 1
                    );
                    std::thread::sleep(std::time::Duration::from_secs_f64(delay));
                    delay *= 2.0;
                }
            }
        }
        unreachable!("retry loop always returns")
    }

    
}



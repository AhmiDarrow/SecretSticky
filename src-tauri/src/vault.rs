//! On-disk vault format and session state.
//!
//! Layout under `%APPDATA%/SecretSticky/` (or `--home` / `SECRETSTICKY_HOME`):
//! - `vault.json` — header + encrypted note blobs (no plaintext)
//! - `settings.json` — UI language only (not secrets). Optional. Unknown keys are kept.
//!
//! # Invariant: updates must NEVER corrupt saved stickies
//!
//! This is a **hard product rule** (see repo `SECURITY.md` / `CONTRIBUTING.md`):
//!
//! - Installers and auto-update replace the **app binary only**. They must never
//!   delete or rewrite `vault.json` under the user's AppData directory.
//! - Format changes are **backward-compatible**: always be able to **read** vaults
//!   written by prior supported 0.1.x builds. Prefer optional fields with defaults;
//!   never ship a destructive migration that drops notes or re-keys without the user.
//! - Saves use temp file + replace so a crash mid-write does not leave a half-written
//!   vault as the only copy.
//! - IPC/ACL/UI bugs that block displaying a note are critical regressions; they still
//!   must not wipe or rewrite ciphertext. Prefer fail-closed errors over empty vaults.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use base64::{engine::general_purpose::STANDARD as B64, Engine};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use zeroize::Zeroize;

use crate::crypto::{
    self, derive_key, encrypt, generate_recovery_key, normalize_recovery_key, MasterKey,
    ARGON2_M_KIB, ARGON2_P, ARGON2_T, SALT_LEN,
};
use crate::error::{AppError, AppResult};

/// On-disk vault format version.
///
/// Bump only with a **backward-compatible** reader path for every older version we
/// still support. Never ship a version that cannot open vaults from prior 0.1.x
/// builds — updates must not corrupt or strand saved stickies.
pub const VAULT_VERSION: u32 = 1;
pub const DEFAULT_IDLE_LOCK_SECS: u64 = 15 * 60; // 15 minutes
/// Write-path ceiling for the auto-lock timer (UI: Off … 12 h).
pub const MAX_IDLE_LOCK_SECS: u64 = 12 * 60 * 60;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
#[derive(Default)]
pub enum NoteColor {
    #[default]
    Yellow,
    Green,
    Pink,
    Blue,
    Purple,
    Gray,
    Black,
    DarkGreen,
}

/// Sticky geometry floors/ceilings — keep in sync with commands window builder.
pub const NOTE_MIN_WIDTH: f64 = 345.0;
pub const NOTE_MIN_HEIGHT: f64 = 250.0;
pub const NOTE_MAX_SIZE: f64 = 900.0;
/// Default height for a brand-new sticky (slightly taller than min for typing room).
pub const NOTE_DEFAULT_HEIGHT: f64 = 280.0;

/// Clamp sticky width/height. Non-finite values (NaN/±inf) fall back to `default`
/// so a bad IPC payload cannot poison vault geometry or window builder sizes.
pub(crate) fn sanitize_size(value: f64, min: f64, max: f64, default: f64) -> f64 {
    if value.is_finite() {
        value.clamp(min, max)
    } else {
        default
    }
}

/// Accept finite positions only; drop NaN/±inf so layout stays on-screen-ish.
pub(crate) fn sanitize_position(value: f64, default: f64) -> f64 {
    if value.is_finite() {
        value
    } else {
        default
    }
}

impl NoteColor {
    pub fn as_css(&self) -> &'static str {
        match self {
            // Keep in sync with src/types.ts COLORS
            Self::Yellow => "#ffe566",
            Self::Green => "#b8e08a",
            Self::Pink => "#f5a8c0",
            Self::Blue => "#7ec4f5",
            Self::Purple => "#c79be0",
            Self::Gray => "#d4d4d8",
            Self::Black => "#121212",
            Self::DarkGreen => "#163d2c",
        }
    }

    /// Foreground suited to the sticky background (light notes → dark text).
    pub fn text_css(&self) -> &'static str {
        match self {
            Self::Black => "#fafafa",
            Self::DarkGreen => "#ecfdf5",
            Self::Yellow => "#1a1508",
            Self::Green => "#14210f",
            Self::Pink => "#2a0f18",
            Self::Blue => "#0c1a28",
            Self::Purple => "#1c0f24",
            Self::Gray => "#18181b",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NoteMeta {
    pub id: String,
    pub color: NoteColor,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub always_on_top: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotePlain {
    pub title: String,
    pub body: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct EncryptedNote {
    meta: NoteMeta,
    /// base64(nonce || ciphertext) of NotePlain JSON; AAD = note id
    ciphertext_b64: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct VaultHeader {
    version: u32,
    salt_b64: String,
    /// Verifier: encrypt fixed string with *password-derived* key; AAD = "secretsticky-verifier"
    verifier_b64: String,
    /// Optional: encrypt fixed string with recovery-derived key (proves recovery key)
    recovery_verifier_b64: Option<String>,
    /// Content/master key bytes wrapped with recovery-derived key (AAD = "secretsticky-wrap")
    wrapped_master_b64: Option<String>,
    /// When set, password-derived key unwraps the stable content key (AAD = "secretsticky-pw-wrap").
    /// Absent on legacy vaults where the password-derived key *is* the content key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    password_wrapped_key_b64: Option<String>,
    argon2_m_kib: u32,
    argon2_t: u32,
    argon2_p: u32,
    idle_lock_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct VaultFile {
    header: VaultHeader,
    notes: Vec<EncryptedNote>,
}

/// Public status for UI (never includes secrets).
#[derive(Debug, Clone, Serialize)]
pub struct VaultStatus {
    pub initialized: bool,
    pub unlocked: bool,
    pub note_count: usize,
    pub idle_lock_secs: u64,
    pub has_recovery_key: bool,
}

/// Note list item when unlocked (includes body — only for the owning note window).
#[derive(Debug, Clone, Serialize)]
pub struct NoteDto {
    pub id: String,
    pub title: String,
    pub body: String,
    pub color: NoteColor,
    pub color_css: String,
    pub color_text_css: String,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub always_on_top: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Manager list item — title + chrome only (no body).
#[derive(Debug, Clone, Serialize)]
pub struct NotePreviewDto {
    pub id: String,
    pub title: String,
    pub color: NoteColor,
    pub color_css: String,
    pub color_text_css: String,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub always_on_top: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

struct Session {
    key: MasterKey,
    notes: HashMap<String, (NoteMeta, NotePlain)>,
    idle_lock_secs: u64,
    last_activity: Instant,
    has_recovery_key: bool,
}

impl Drop for Session {
    fn drop(&mut self) {
        // MasterKey zeroizes on drop; clear plaintext notes
        for (_, (_, plain)) in self.notes.drain() {
            let mut t = plain.title;
            let mut b = plain.body;
            t.zeroize();
            b.zeroize();
        }
    }
}

pub struct Vault {
    path: PathBuf,
    file: Option<VaultFile>,
    session: Option<Session>,
    /// Set when an idle lock happened inside a vault call (no UI teardown yet),
    /// so the app layer can still close stickies and raise the unlock screen.
    idle_lock_needs_ui: bool,
    /// The in-memory encrypted vault has a note change that still needs a disk write.
    note_save_pending: bool,
}

/// `--home <dir>` or `--home=<dir>` from process arguments.
/// The first token is the program name and is ignored.
/// An empty value is ignored. A following token that starts with `-` is not consumed.
pub(crate) fn home_from_iter<'a, I>(args: I) -> Option<PathBuf>
where
    I: IntoIterator<Item = &'a str>,
{
    let mut iter = args.into_iter().peekable();
    let _argv0 = iter.next();
    while let Some(arg) = iter.next() {
        if let Some(rest) = arg.strip_prefix("--home=") {
            if !rest.is_empty() {
                return Some(PathBuf::from(rest));
            }
            continue;
        }
        if arg == "--home" {
            if let Some(next) = iter.peek().copied() {
                if !next.is_empty() && !next.starts_with('-') {
                    iter.next();
                    return Some(PathBuf::from(next));
                }
            }
        }
    }
    None
}

/// `--home` wins over `SECRETSTICKY_HOME`. Empty env values are ignored.
pub(crate) fn home_override_from(args: &[String], env_home: Option<&str>) -> Option<PathBuf> {
    if let Some(dir) = home_from_iter(args.iter().map(String::as_str)) {
        return Some(dir);
    }
    env_home
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn configured_home() -> Option<PathBuf> {
    let args: Vec<String> = std::env::args().collect();
    let env_home = std::env::var("SECRETSTICKY_HOME").ok();
    home_override_from(&args, env_home.as_deref())
}

fn resolve_data_dir() -> AppResult<PathBuf> {
    if let Some(home) = configured_home() {
        create_private_dir(&home)?;
        return Ok(home);
    }
    let dir = dirs::data_dir()
        .ok_or_else(|| AppError::Message("cannot resolve app data dir".into()))?
        .join("SecretSticky");
    create_private_dir(&dir)?;
    Ok(dir)
}

/// Creates the data folder (and any missing parents). On Unix a folder made here is
/// readable by its owner only; an existing folder keeps its permissions.
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(dir)
    }
}

/// Creates (or truncates) `path` for writing. On Unix it is readable and writable by its
/// owner only, so the vault that replaces `vault.json` is not left readable by other users.
fn create_private_file(path: &Path) -> std::io::Result<fs::File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let f = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        // A leftover temp file from an older build keeps its mode on open: tighten it.
        f.set_permissions(fs::Permissions::from_mode(0o600))?;
        Ok(f)
    }
    #[cfg(not(unix))]
    {
        fs::File::create(path)
    }
}

/// Makes a rename into `path`'s folder durable (POSIX keeps directory entries in the
/// folder, which needs its own flush). Best effort: the new file is already in place.
fn sync_parent_dir(path: &Path) {
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        let dir = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        if let Ok(d) = fs::File::open(dir) {
            let _ = d.sync_all();
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

impl Vault {
    pub fn open_default() -> AppResult<Self> {
        let dir = resolve_data_dir()?;
        let path = dir.join("vault.json");
        Self::open_path(path)
    }

    pub fn open_path(path: PathBuf) -> AppResult<Self> {
        // Prefer the live vault. If it is missing (crash mid-replace on older
        // builds) but a sibling `.bak` exists, restore it — never treat that as
        // "uninitialized" and allow setup to mint an empty vault over secrets.
        let bak = backup_path_for(&path);
        if !path.exists() && bak.exists() {
            restore_backup(&bak, &path)?;
        }

        let file = if path.exists() {
            match load_vault_file(&path) {
                Ok(f) => Some(f),
                Err(primary_err) => {
                    // Corrupt/unreadable primary: try last-known-good backup.
                    // Never delete the primary here — operator can recover offline.
                    if bak.exists() {
                        match load_vault_file(&bak) {
                            Ok(f) => {
                                // Keep the unreadable file aside for offline recovery
                                // instead of overwriting it, then restore the good copy
                                // so the next boot (and next save) uses it.
                                let _ = fs::copy(&path, corrupt_path_for(&path));
                                let _ = restore_backup(&bak, &path);
                                Some(f)
                            }
                            Err(_) => return Err(primary_err),
                        }
                    } else {
                        return Err(primary_err);
                    }
                }
            }
        } else {
            None
        };
        Ok(Self {
            path,
            file,
            session: None,
            idle_lock_needs_ui: false,
            note_save_pending: false,
        })
    }

    #[allow(dead_code)]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Directory that holds `vault.json` and `settings.json`.
    pub(crate) fn data_dir(&self) -> PathBuf {
        self.path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."))
    }

    pub fn status(&self) -> VaultStatus {
        let (unlocked, note_count, idle, has_rec) = if let Some(s) = &self.session {
            (true, s.notes.len(), s.idle_lock_secs, s.has_recovery_key)
        } else if let Some(f) = &self.file {
            (
                false,
                f.notes.len(),
                f.header.idle_lock_secs,
                f.header.recovery_verifier_b64.is_some(),
            )
        } else {
            (false, 0, DEFAULT_IDLE_LOCK_SECS, false)
        };
        VaultStatus {
            initialized: self.file.is_some(),
            unlocked,
            note_count,
            idle_lock_secs: idle,
            has_recovery_key: has_rec,
        }
    }

    /// Refresh idle activity. Once the idle deadline has passed, activity can
    /// no longer revive the session — the pending auto-lock must happen.
    pub fn touch(&mut self) {
        if self.is_idle_lock_due() {
            return;
        }
        if let Some(s) = &mut self.session {
            s.last_activity = Instant::now();
        }
    }

    /// True when an unlocked session has exceeded the idle lock threshold.
    /// Does not mutate session state (callers may flush UI before `lock()`).
    pub fn is_idle_lock_due(&self) -> bool {
        self.session
            .as_ref()
            .map(|s| {
                s.idle_lock_secs > 0
                    && s.last_activity.elapsed() >= Duration::from_secs(s.idle_lock_secs)
            })
            .unwrap_or(false)
    }

    /// Returns true if session was locked due to idle.
    ///
    /// Locks the session immediately (fail closed) and remembers that the UI
    /// still has to be torn down — see [`Vault::take_idle_lock_needs_ui`].
    pub fn check_idle_lock(&mut self) -> bool {
        if self.is_idle_lock_due() {
            self.session = None;
            self.idle_lock_needs_ui = true;
            true
        } else {
            false
        }
    }

    /// True once after an idle lock that happened inside a vault call, so the
    /// periodic idle check can still close open stickies (whose plaintext is
    /// on screen) and show the unlock screen.
    pub fn take_idle_lock_needs_ui(&mut self) -> bool {
        std::mem::take(&mut self.idle_lock_needs_ui)
    }

    pub fn lock(&mut self) {
        self.session = None;
        self.idle_lock_needs_ui = false;
    }

    /// Gives the UI a chance to flush edits before it immediately drops the session.
    pub(crate) fn prepare_idle_lock(&mut self) {
        if let Some(session) = &mut self.session {
            session.last_activity = Instant::now();
        }
    }

    pub(crate) fn retry_pending_note_save(&mut self) -> AppResult<()> {
        if self.note_save_pending {
            self.persist()?;
        }
        Ok(())
    }

    /// Write vault to disk via temp + replace.
    ///
    /// Never truncates the live `vault.json` in place: a failed write must not
    /// destroy the previous good file (update / crash safety for saved stickies).
    fn persist(&mut self) -> AppResult<()> {
        let file = self.file.as_ref().ok_or(AppError::NotInitialized)?;
        if let Some(parent) = self.path.parent() {
            create_private_dir(parent)?;
        }
        let tmp = self.path.with_extension("json.tmp");
        let data = serde_json::to_string_pretty(file)?;
        // Write + flush temp fully before swapping into place so a power loss
        // cannot leave a half-written live vault as the only copy.
        {
            use std::io::Write;
            let mut f = create_private_file(&tmp)?;
            f.write_all(data.as_bytes())?;
            f.sync_all()?;
        }
        // Keep a last-known-good sibling before replacing the live file.
        // replace_file must never delete the live vault before the new bytes
        // are durable at the destination path (see SECURITY.md invariant).
        if self.path.exists() {
            let bak = backup_path_for(&self.path);
            // Best-effort snapshot of the previous good file. Failure here must
            // not block the save — the live file is still intact until replace.
            let _ = fs::copy(&self.path, &bak);
        }
        replace_file(&tmp, &self.path)?;
        sync_parent_dir(&self.path);
        self.note_save_pending = false;
        Ok(())
    }

    fn encrypt_note_blob(key: &MasterKey, id: &str, plain: &NotePlain) -> AppResult<String> {
        let pt = serde_json::to_vec(plain)?;
        let blob = encrypt(key, &pt, id.as_bytes())?;
        Ok(B64.encode(blob))
    }

    #[allow(dead_code)]
    fn rebuild_file_notes(&mut self) -> AppResult<()> {
        let session = self.session.as_ref().ok_or(AppError::Locked)?;
        let file = self.file.as_mut().ok_or(AppError::NotInitialized)?;
        let mut enc_notes = Vec::with_capacity(session.notes.len());
        for (id, (meta, plain)) in &session.notes {
            enc_notes.push(EncryptedNote {
                meta: meta.clone(),
                ciphertext_b64: Self::encrypt_note_blob(&session.key, id, plain)?,
            });
        }
        // stable order by updated_at desc
        enc_notes.sort_by_key(|n| std::cmp::Reverse(n.meta.updated_at));
        file.notes = enc_notes;
        Ok(())
    }

    /// Persist a single note's ciphertext + meta without re-encrypting the whole vault.
    fn persist_one_note(&mut self, id: &str) -> AppResult<()> {
        let session = self.session.as_ref().ok_or(AppError::Locked)?;
        let (meta, plain) = session.notes.get(id).ok_or(AppError::NoteNotFound)?;
        let enc = EncryptedNote {
            meta: meta.clone(),
            ciphertext_b64: Self::encrypt_note_blob(&session.key, id, plain)?,
        };
        let file = self.file.as_mut().ok_or(AppError::NotInitialized)?;
        if let Some(slot) = file.notes.iter_mut().find(|n| n.meta.id == id) {
            *slot = enc;
        } else {
            file.notes.push(enc);
        }
        file.notes
            .sort_by_key(|n| std::cmp::Reverse(n.meta.updated_at));
        self.note_save_pending = true;
        self.persist()?;
        self.touch();
        Ok(())
    }

    #[allow(dead_code)]
    fn save_unlocked(&mut self) -> AppResult<()> {
        self.rebuild_file_notes()?;
        self.persist()?;
        self.touch();
        Ok(())
    }

    /// First-run setup. Returns recovery key (show once).
    pub fn setup(&mut self, password: &str) -> AppResult<String> {
        if self.file.is_some() {
            return Err(AppError::AlreadyInitialized);
        }
        if password.chars().count() < 12 {
            return Err(AppError::Message(
                "password must be at least 12 characters".into(),
            ));
        }

        let salt = crypto::random_array::<SALT_LEN>();
        // Stable content key encrypts notes; password and recovery only wrap it.
        let content_key = MasterKey::from_bytes(crypto::random_array::<{ crypto::KEY_LEN }>());
        let pw_key = derive_key(password, &salt, ARGON2_M_KIB, ARGON2_T, ARGON2_P)?;
        let verifier = encrypt(&pw_key, b"secretsticky-ok", b"secretsticky-verifier")?;
        let password_wrapped = encrypt(&pw_key, content_key.as_bytes(), b"secretsticky-pw-wrap")?;

        let recovery = generate_recovery_key();
        let recovery_norm = normalize_recovery_key(&recovery);
        let recovery_key = derive_key(&recovery_norm, &salt, ARGON2_M_KIB, ARGON2_T, ARGON2_P)?;
        let recovery_verifier = encrypt(
            &recovery_key,
            b"secretsticky-recovery-ok",
            b"secretsticky-recovery",
        )?;
        let wrapped_master = encrypt(&recovery_key, content_key.as_bytes(), b"secretsticky-wrap")?;

        let header = VaultHeader {
            version: VAULT_VERSION,
            salt_b64: B64.encode(salt),
            verifier_b64: B64.encode(verifier),
            recovery_verifier_b64: Some(B64.encode(recovery_verifier)),
            wrapped_master_b64: Some(B64.encode(wrapped_master)),
            password_wrapped_key_b64: Some(B64.encode(password_wrapped)),
            argon2_m_kib: ARGON2_M_KIB,
            argon2_t: ARGON2_T,
            argon2_p: ARGON2_P,
            idle_lock_secs: DEFAULT_IDLE_LOCK_SECS,
        };

        self.file = Some(VaultFile {
            header,
            notes: vec![],
        });
        self.session = Some(Session {
            key: content_key,
            notes: HashMap::new(),
            idle_lock_secs: DEFAULT_IDLE_LOCK_SECS,
            last_activity: Instant::now(),
            has_recovery_key: true,
        });
        if let Err(e) = self.persist() {
            // Nothing reached the disk: stay uninitialized so setup can be tried again,
            // rather than running an unsaved vault whose recovery key was never shown.
            self.session = None;
            self.file = None;
            return Err(e);
        }
        Ok(recovery)
    }

    pub fn unlock(&mut self, password: &str) -> AppResult<()> {
        if self.session.is_some() {
            return Err(AppError::AlreadyUnlocked);
        }
        let file = self.file.as_ref().ok_or(AppError::NotInitialized)?;
        let salt = B64
            .decode(&file.header.salt_b64)
            .map_err(|e| AppError::Crypto(format!("salt: {e}")))?;
        let pw_key = derive_key(
            password,
            &salt,
            file.header.argon2_m_kib,
            file.header.argon2_t,
            file.header.argon2_p,
        )?;
        let verifier = B64
            .decode(&file.header.verifier_b64)
            .map_err(|e| AppError::Crypto(format!("verifier: {e}")))?;
        let _ = crypto::decrypt(&pw_key, &verifier, b"secretsticky-verifier")?;

        let content_key = if let Some(wrap_b64) = &file.header.password_wrapped_key_b64 {
            let wrapped = B64
                .decode(wrap_b64)
                .map_err(|e| AppError::Crypto(format!("pw wrap: {e}")))?;
            let bytes = crypto::decrypt(&pw_key, &wrapped, b"secretsticky-pw-wrap")?;
            MasterKey::from_slice(&bytes)?
        } else {
            // Legacy vault: password-derived key is the content key.
            pw_key
        };
        self.load_session(content_key, false)?;
        Ok(())
    }

    /// Unlock using the recovery key (unwraps master key).
    pub fn unlock_with_recovery(&mut self, recovery_key: &str) -> AppResult<()> {
        if self.session.is_some() {
            return Err(AppError::AlreadyUnlocked);
        }
        let file = self.file.clone().ok_or(AppError::NotInitialized)?;
        let wrapped_b64 = file
            .header
            .wrapped_master_b64
            .as_ref()
            .ok_or_else(|| AppError::Message("no recovery key configured".into()))?;

        let salt = B64
            .decode(&file.header.salt_b64)
            .map_err(|e| AppError::Crypto(format!("salt: {e}")))?;
        let norm = normalize_recovery_key(recovery_key);
        if norm.len() != 64 {
            return Err(AppError::BadPassword);
        }
        let rkey = derive_key(
            &norm,
            &salt,
            file.header.argon2_m_kib,
            file.header.argon2_t,
            file.header.argon2_p,
        )?;
        if let Some(ver_b64) = &file.header.recovery_verifier_b64 {
            let verifier = B64
                .decode(ver_b64)
                .map_err(|e| AppError::Crypto(format!("recovery verifier: {e}")))?;
            let _ = crypto::decrypt(&rkey, &verifier, b"secretsticky-recovery")?;
        }
        let wrapped = B64
            .decode(wrapped_b64)
            .map_err(|e| AppError::Crypto(format!("wrapped master: {e}")))?;
        let master_bytes = crypto::decrypt(&rkey, &wrapped, b"secretsticky-wrap")?;
        if master_bytes.len() != crypto::KEY_LEN {
            return Err(AppError::Crypto("bad wrapped master length".into()));
        }
        self.load_session(MasterKey::from_slice(&master_bytes)?, true)?;
        Ok(())
    }

    fn load_session(&mut self, key: MasterKey, has_recovery_override: bool) -> AppResult<()> {
        let file = self.file.as_ref().ok_or(AppError::NotInitialized)?;
        let mut notes = HashMap::new();
        for enc in &file.notes {
            let blob = B64
                .decode(&enc.ciphertext_b64)
                .map_err(|e| AppError::Crypto(format!("note b64: {e}")))?;
            let pt = crypto::decrypt(&key, &blob, enc.meta.id.as_bytes())?;
            let plain: NotePlain = serde_json::from_slice(&pt)?;
            notes.insert(enc.meta.id.clone(), (enc.meta.clone(), plain));
        }
        let has_recovery_key = has_recovery_override || file.header.recovery_verifier_b64.is_some();
        self.session = Some(Session {
            key,
            notes,
            idle_lock_secs: file.header.idle_lock_secs,
            last_activity: Instant::now(),
            has_recovery_key,
        });
        Ok(())
    }

    fn require_session(&mut self) -> AppResult<&mut Session> {
        self.check_idle_lock();
        self.session.as_mut().ok_or(AppError::Locked)
    }

    pub fn list_notes(&mut self) -> AppResult<Vec<NoteDto>> {
        let session = self.require_session()?;
        session.last_activity = Instant::now();
        let mut out: Vec<NoteDto> = session
            .notes
            .values()
            .map(|(meta, plain)| NoteDto {
                id: meta.id.clone(),
                title: plain.title.clone(),
                body: plain.body.clone(),
                color: meta.color.clone(),
                color_css: meta.color.as_css().to_string(),
                color_text_css: meta.color.text_css().to_string(),
                x: meta.x,
                y: meta.y,
                width: meta.width,
                height: meta.height,
                always_on_top: meta.always_on_top,
                created_at: meta.created_at,
                updated_at: meta.updated_at,
            })
            .collect();
        out.sort_by_key(|n| std::cmp::Reverse(n.updated_at));
        Ok(out)
    }

    pub fn get_note(&mut self, id: &str) -> AppResult<NoteDto> {
        let session = self.require_session()?;
        session.last_activity = Instant::now();
        let (meta, plain) = session.notes.get(id).ok_or(AppError::NoteNotFound)?;
        Ok(NoteDto {
            id: meta.id.clone(),
            title: plain.title.clone(),
            body: plain.body.clone(),
            color: meta.color.clone(),
            color_css: meta.color.as_css().to_string(),
            color_text_css: meta.color.text_css().to_string(),
            x: meta.x,
            y: meta.y,
            width: meta.width,
            height: meta.height,
            always_on_top: meta.always_on_top,
            created_at: meta.created_at,
            updated_at: meta.updated_at,
        })
    }

    pub fn create_note(&mut self, color: Option<NoteColor>) -> AppResult<NoteDto> {
        let id = Uuid::new_v4().to_string();
        let now = Utc::now();
        let meta = NoteMeta {
            id: id.clone(),
            color: color.unwrap_or_default(),
            x: 120.0,
            y: 120.0,
            // Match sticky min floor; slightly taller default for typing room.
            width: NOTE_MIN_WIDTH,
            height: NOTE_DEFAULT_HEIGHT,
            // New stickies float only when pinned (📌) — never on top by default.
            always_on_top: false,
            created_at: now,
            updated_at: now,
        };
        let plain = NotePlain {
            title: String::new(),
            body: String::new(),
        };
        {
            let session = self.require_session()?;
            session.notes.insert(id.clone(), (meta, plain));
            session.last_activity = Instant::now();
        }
        let pending = self.note_save_pending;
        if let Err(e) = self.persist_one_note(&id) {
            if let Some(session) = &mut self.session {
                session.notes.remove(&id);
            }
            if let Some(file) = &mut self.file {
                file.notes.retain(|note| note.meta.id != id);
            }
            self.note_save_pending = pending;
            return Err(e);
        }
        self.get_note(&id)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_note(
        &mut self,
        id: &str,
        title: Option<String>,
        body: Option<String>,
        color: Option<NoteColor>,
        x: Option<f64>,
        y: Option<f64>,
        width: Option<f64>,
        height: Option<f64>,
        always_on_top: Option<bool>,
    ) -> AppResult<NoteDto> {
        {
            let session = self.require_session()?;
            let (meta, plain) = session.notes.get_mut(id).ok_or(AppError::NoteNotFound)?;
            if let Some(t) = title {
                plain.title = t;
            }
            if let Some(b) = body {
                plain.body = b;
            }
            if let Some(c) = color {
                meta.color = c;
            }
            if let Some(v) = x {
                meta.x = sanitize_position(v, meta.x);
            }
            if let Some(v) = y {
                meta.y = sanitize_position(v, meta.y);
            }
            if let Some(v) = width {
                // Keep vault geometry at/above sticky min; reject NaN/inf.
                meta.width = sanitize_size(v, NOTE_MIN_WIDTH, NOTE_MAX_SIZE, meta.width);
            }
            if let Some(v) = height {
                meta.height = sanitize_size(v, NOTE_MIN_HEIGHT, NOTE_MAX_SIZE, meta.height);
            }
            if let Some(v) = always_on_top {
                meta.always_on_top = v;
            }
            meta.updated_at = Utc::now();
            session.last_activity = Instant::now();
        }
        self.persist_one_note(id)?;
        self.get_note(id)
    }

    pub fn delete_note(&mut self, id: &str) -> AppResult<()> {
        if !self.require_session()?.notes.contains_key(id) {
            return Err(AppError::NoteNotFound);
        }
        let file = self.file.as_mut().ok_or(AppError::NotInitialized)?;
        let position = file
            .notes
            .iter()
            .position(|note| note.meta.id == id)
            .ok_or(AppError::NoteNotFound)?;
        let encrypted = file.notes.remove(position);
        if let Err(e) = self.persist() {
            if let Some(file) = &mut self.file {
                file.notes.insert(position, encrypted);
            }
            return Err(e);
        }

        if let Some(session) = &mut self.session {
            if let Some((_, mut plain)) = session.notes.remove(id) {
                plain.title.zeroize();
                plain.body.zeroize();
            }
            session.last_activity = Instant::now();
        }
        Ok(())
    }

    pub fn set_idle_lock_secs(&mut self, secs: u64) -> AppResult<()> {
        // Sanitize: 0 (off) ..= 12 h ceiling, matching the manager presets.
        let secs = secs.min(MAX_IDLE_LOCK_SECS);
        let previous = {
            let session = self.require_session()?;
            session.last_activity = Instant::now();
            std::mem::replace(&mut session.idle_lock_secs, secs)
        };
        let previous_file = self
            .file
            .as_mut()
            .map(|f| std::mem::replace(&mut f.header.idle_lock_secs, secs));
        if let Err(e) = self.persist() {
            // Keep the setting that is on disk, so a later save does not write this one.
            if let Some(session) = &mut self.session {
                session.idle_lock_secs = previous;
            }
            if let (Some(f), Some(old)) = (&mut self.file, previous_file) {
                f.header.idle_lock_secs = old;
            }
            return Err(e);
        }
        Ok(())
    }

    pub fn change_password(&mut self, current: &str, new_password: &str) -> AppResult<()> {
        if new_password.chars().count() < 12 {
            return Err(AppError::Message(
                "password must be at least 12 characters".into(),
            ));
        }
        // Must already be unlocked so we have the stable content key in session.
        if self.session.is_none() {
            return Err(AppError::Locked);
        }

        let file = self.file.as_ref().ok_or(AppError::NotInitialized)?.clone();
        let salt = B64
            .decode(&file.header.salt_b64)
            .map_err(|e| AppError::Crypto(format!("salt: {e}")))?;
        let cur_pw_key = derive_key(
            current,
            &salt,
            file.header.argon2_m_kib,
            file.header.argon2_t,
            file.header.argon2_p,
        )?;
        let verifier = B64
            .decode(&file.header.verifier_b64)
            .map_err(|e| AppError::Crypto(format!("verifier: {e}")))?;
        let _ = crypto::decrypt(&cur_pw_key, &verifier, b"secretsticky-verifier")
            .map_err(|_| AppError::BadPassword)?;

        // Confirm current password unwraps the same content key the session holds
        // (or is the content key on legacy vaults).
        let content_from_pw = if let Some(wrap_b64) = &file.header.password_wrapped_key_b64 {
            let wrapped = B64
                .decode(wrap_b64)
                .map_err(|e| AppError::Crypto(format!("pw wrap: {e}")))?;
            let bytes = crypto::decrypt(&cur_pw_key, &wrapped, b"secretsticky-pw-wrap")
                .map_err(|_| AppError::BadPassword)?;
            MasterKey::from_slice(&bytes)?
        } else {
            cur_pw_key
        };
        {
            let session = self.session.as_ref().ok_or(AppError::Locked)?;
            if session.key.as_ref() != content_from_pw.as_ref() {
                return Err(AppError::BadPassword);
            }
        }

        let content_key = {
            let session = self.session.as_ref().ok_or(AppError::Locked)?;
            session.key.clone()
        };

        // Rotate password salt/KEK only. Content key + recovery wrap stay put.
        // Recovery KEK is bound to the *old* salt — must keep the same salt for
        // recovery, OR re-wrap recovery under new salt (needs recovery secret).
        // Keep salt stable so recovery key continues to work; only rotate the
        // password-derived wrap. (Salt is not secret; password strength is.)
        //
        // KDF params are shared with the recovery path (one set in the header),
        // so keep the vault's existing params: rewriting them would leave the
        // recovery key deriving with params it was not created under.
        let new_pw_key = derive_key(
            new_password,
            &salt,
            file.header.argon2_m_kib,
            file.header.argon2_t,
            file.header.argon2_p,
        )?;
        let wrapped_by_password =
            encrypt(&new_pw_key, content_key.as_bytes(), b"secretsticky-pw-wrap")?;
        let new_verifier = encrypt(&new_pw_key, b"secretsticky-ok", b"secretsticky-verifier")?;

        // Legacy vaults may lack recovery wrap of content key if content key was
        // the old password key — recovery still holds that same key bytes.
        {
            let f = self.file.as_mut().ok_or(AppError::NotInitialized)?;
            f.header.verifier_b64 = B64.encode(new_verifier);
            f.header.password_wrapped_key_b64 = Some(B64.encode(wrapped_by_password));
            // argon2_* unchanged — shared with recovery_verifier / wrapped_master.
            // salt_b64 unchanged — recovery derive_key(recovery, salt) still works.
            // wrapped_master_b64 / recovery_verifier_b64 unchanged.
        }
        {
            let session = self.session.as_mut().ok_or(AppError::Locked)?;
            session.last_activity = Instant::now();
        }
        if let Err(e) = self.persist() {
            // The new password did not reach the disk: keep the old one in memory too, so
            // a later note save cannot switch the password the person was told is unchanged.
            if let Some(f) = &mut self.file {
                f.header.verifier_b64 = file.header.verifier_b64;
                f.header.password_wrapped_key_b64 = file.header.password_wrapped_key_b64;
            }
            return Err(e);
        }
        self.touch();
        Ok(())
    }

    /// Title-only list for manager (no body plaintext over IPC).
    pub fn list_note_previews(&mut self) -> AppResult<Vec<NotePreviewDto>> {
        let session = self.require_session()?;
        session.last_activity = Instant::now();
        let mut out: Vec<NotePreviewDto> = session
            .notes
            .values()
            .map(|(meta, plain)| NotePreviewDto {
                id: meta.id.clone(),
                title: plain.title.clone(),
                color: meta.color.clone(),
                color_css: meta.color.as_css().to_string(),
                color_text_css: meta.color.text_css().to_string(),
                x: meta.x,
                y: meta.y,
                width: meta.width,
                height: meta.height,
                always_on_top: meta.always_on_top,
                created_at: meta.created_at,
                updated_at: meta.updated_at,
            })
            .collect();
        out.sort_by_key(|n| std::cmp::Reverse(n.updated_at));
        Ok(out)
    }
}

fn backup_path_for(path: &Path) -> PathBuf {
    path.with_extension("json.bak")
}

/// Where an unreadable live vault is set aside before restoring from `.bak`.
fn corrupt_path_for(path: &Path) -> PathBuf {
    path.with_extension("json.corrupt")
}

fn load_vault_file(path: &Path) -> AppResult<VaultFile> {
    let raw = fs::read_to_string(path)?;
    let file: VaultFile = serde_json::from_str(&raw)?;
    // v1 is the baseline. Additive fields use serde defaults.
    // version 0 is invalid; > current means this build must not open/write-back
    // (could strand or rewrite secrets the newer format expects).
    if file.header.version == 0 {
        return Err(AppError::Message(format!(
            "vault format version {} is invalid",
            file.header.version
        )));
    }
    if file.header.version > VAULT_VERSION {
        return Err(AppError::Message(format!(
            "vault format version {} is newer than this app supports ({}) — upgrade SecretSticky; refusing to open so saved stickies are not rewritten",
            file.header.version, VAULT_VERSION
        )));
    }
    Ok(file)
}

/// Copy/rename backup into the live vault path without deleting backup first.
fn restore_backup(bak: &Path, live: &Path) -> AppResult<()> {
    if let Some(parent) = live.parent() {
        fs::create_dir_all(parent)?;
    }
    // Prefer copy so the .bak remains if the subsequent live write fails.
    fs::copy(bak, live)?;
    Ok(())
}

/// Replace `from` → `to` without a delete-then-rename hole.
///
/// **Critical for vault safety:** older Windows code did `remove_file(to)` then
/// `rename(from, to)`. If rename failed (or the process died between the two),
/// the only copy of `vault.json` was gone. That must never happen.
fn replace_file(from: &Path, to: &Path) -> AppResult<()> {
    #[cfg(windows)]
    {
        windows_replace_file(from, to)
    }
    #[cfg(not(windows))]
    {
        // POSIX rename replaces atomically on the same filesystem.
        fs::rename(from, to)?;
        Ok(())
    }
}

#[cfg(windows)]
fn windows_replace_file(from: &Path, to: &Path) -> AppResult<()> {
    use std::os::windows::ffi::OsStrExt;

    fn wide(path: &Path) -> Vec<u16> {
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    // MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH
    // Replaces the destination in one kernel call — never deletes `to` first.
    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
    const MOVEFILE_WRITE_THROUGH: u32 = 0x8;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MoveFileExW(
            lp_existing_file_name: *const u16,
            lp_new_file_name: *const u16,
            dw_flags: u32,
        ) -> i32;
    }

    let from_w = wide(from);
    let to_w = wide(to);
    let ok = unsafe {
        MoveFileExW(
            from_w.as_ptr(),
            to_w.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if ok == 0 {
        let err = std::io::Error::last_os_error();
        return Err(AppError::Message(format!(
            "atomic vault replace failed (saved stickies left untouched): {err}"
        )));
    }
    Ok(())
}

/// Brute-force protection.
///
/// After FAIL_THRESHOLD failures within WINDOW_SECS,
/// the unlock is blocked for escalating cooldown periods
/// (COOLDOWN_1 → COOLDOWN_2 → COOLDOWN_3 → MAX_COOLDOWN).
#[derive(Debug)]
pub struct UnlockThrottle {
    failures: Vec<Instant>,
    blocked_until: Option<Instant>,
    /// How many times we've entered a cooldown (drives escalation).
    /// Reset only on successful unlock — not on window expiry alone.
    strikes: u32,
}

impl UnlockThrottle {
    const FAIL_THRESHOLD: usize = 5;
    const WINDOW_SECS: u64 = 60;
    /// Escalating cooldowns after each threshold breach (seconds).
    const COOLDOWN_STEPS: &'static [u64] = &[10, 30, 60, 300];

    pub fn new() -> Self {
        Self {
            failures: Vec::new(),
            blocked_until: None,
            strikes: 0,
        }
    }

    /// Check whether the caller is allowed to attempt an unlock.
    /// Returns an error with a human-readable retry-after message if blocked.
    pub fn check(&mut self) -> AppResult<()> {
        self.evict_stale();
        if let Some(deadline) = self.blocked_until {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if !remaining.is_zero() {
                return Err(crate::error::AppError::Message(format!(
                    "Too many failed attempts. Retry in {:.0}s.",
                    remaining.as_secs_f64().ceil()
                )));
            }
            self.blocked_until = None; // cooldown expired
        }
        Ok(())
    }

    /// Record a failed unlock attempt.  Returns the (new) total failures
    /// within the window so callers can log if they want.
    pub fn record_failure(&mut self) -> usize {
        self.failures.push(Instant::now());
        self.evict_stale();

        let count = self.failures.len();
        if count >= Self::FAIL_THRESHOLD {
            // Escalate: 1st block → 10s, 2nd → 30s, 3rd → 60s, 4th+ → 300s.
            // Previously failures were cleared at threshold while matching on
            // count 8..=12 — those arms were dead code. Strikes fix that.
            self.strikes = self.strikes.saturating_add(1);
            let tier = (self.strikes as usize - 1).min(Self::COOLDOWN_STEPS.len() - 1);
            let cooldown = Duration::from_secs(Self::COOLDOWN_STEPS[tier]);
            self.blocked_until = Some(Instant::now() + cooldown);
            self.failures.clear();
        }
        count
    }

    /// Record a successful unlock — clear all failure history and strikes.
    pub fn record_success(&mut self) {
        self.failures.clear();
        self.blocked_until = None;
        self.strikes = 0;
    }

    fn evict_stale(&mut self) {
        // `Instant - Duration` panics when the monotonic clock is younger than
        // the window (e.g. an unlock attempt shortly after boot). A panic here
        // would poison the throttle mutex and block every later unlock.
        // If the clock is younger than the window, every failure is recent.
        if let Some(cutoff) = Instant::now().checked_sub(Duration::from_secs(Self::WINDOW_SECS)) {
            self.failures.retain(|t| *t > cutoff);
        }
    }
}

/// Process-wide vault behind a mutex, with unlock throttle.
pub struct VaultState {
    pub vault: Mutex<Vault>,
    pub unlock_throttle: Mutex<UnlockThrottle>,
}

impl VaultState {
    pub fn new() -> AppResult<Self> {
        Ok(Self {
            vault: Mutex::new(Vault::open_default()?),
            unlock_throttle: Mutex::new(UnlockThrottle::new()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn home_override_prefers_flag_over_env() {
        let args = vec![
            "secretsticky.exe".to_string(),
            "--home".to_string(),
            r"C:\from-flag".to_string(),
        ];
        assert_eq!(
            home_override_from(&args, Some(r"C:\from-env")),
            Some(PathBuf::from(r"C:\from-flag"))
        );
        let equals = vec!["app".to_string(), "--home=D:\\vault".to_string()];
        assert_eq!(
            home_override_from(&equals, Some(r"C:\from-env")),
            Some(PathBuf::from(r"D:\vault"))
        );
    }

    #[test]
    fn home_ignores_empty_values_and_does_not_consume_flags() {
        assert_eq!(home_from_iter(["app", "--home=", "--other"]), None);
        assert_eq!(home_from_iter(["app", "--home", "--flag", "--x"]), None);
        assert_eq!(
            home_from_iter(["app", "--other", "--home", r"E:\notes"]),
            Some(PathBuf::from(r"E:\notes"))
        );
        let args = vec!["app".to_string()];
        assert_eq!(home_override_from(&args, Some("  ")), None);
        assert_eq!(
            home_override_from(&args, Some(r"E:\env-home")),
            Some(PathBuf::from(r"E:\env-home"))
        );
    }

    #[test]
    fn data_dir_is_parent_of_vault_path() {
        let dir = tempdir().unwrap();
        let vault = Vault::open_path(dir.path().join("vault.json")).unwrap();
        assert_eq!(vault.data_dir(), dir.path());
    }

    fn test_vault() -> (tempfile::TempDir, Vault) {
        let dir = tempdir().unwrap();
        let path = dir.path().join("vault.json");
        let v = Vault::open_path(path).unwrap();
        (dir, v)
    }

    #[test]
    fn setup_unlock_crud() {
        let (_dir, mut v) = test_vault();
        assert!(!v.status().initialized);
        let recovery = v.setup("password1234").unwrap();
        assert!(!recovery.is_empty());
        assert!(v.status().unlocked);

        let n = v.create_note(Some(NoteColor::Pink)).unwrap();
        assert_eq!(n.color, NoteColor::Pink);
        v.update_note(
            &n.id,
            Some("API".into()),
            Some("sk-test-key".into()),
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();

        v.lock();
        assert!(!v.status().unlocked);
        assert!(v.unlock("wrong-password").is_err());
        v.unlock("password1234").unwrap();
        let got = v.get_note(&n.id).unwrap();
        assert_eq!(got.title, "API");
        assert_eq!(got.body, "sk-test-key");

        v.delete_note(&n.id).unwrap();
        assert!(v.get_note(&n.id).is_err());
    }

    #[test]
    fn locked_ops_fail() {
        let (_dir, mut v) = test_vault();
        v.setup("password1234").unwrap();
        v.lock();
        assert!(v.list_notes().is_err());
        assert!(v.create_note(None).is_err());
    }

    #[test]
    fn recovery_unlock_works() {
        let (_dir, mut v) = test_vault();
        let recovery = v.setup("password1234").unwrap();
        let n = v.create_note(None).unwrap();
        v.update_note(
            &n.id,
            Some("t".into()),
            Some("secret-body".into()),
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        v.lock();
        v.unlock_with_recovery(&recovery).unwrap();
        let got = v.get_note(&n.id).unwrap();
        assert_eq!(got.body, "secret-body");
    }

    #[test]
    fn change_password_keeps_notes_and_recovery() {
        let (_dir, mut v) = test_vault();
        let recovery = v.setup("password1234").unwrap();
        let n = v.create_note(None).unwrap();
        v.update_note(
            &n.id,
            Some("API".into()),
            Some("sk-keep-me".into()),
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();

        v.change_password("password1234", "new-password-456")
            .unwrap();
        assert!(v.status().unlocked);
        assert!(v.status().has_recovery_key);

        // Old password fails; new works; recovery still works.
        v.lock();
        assert!(v.unlock("password1234").is_err());
        v.unlock("new-password-456").unwrap();
        let got = v.get_note(&n.id).unwrap();
        assert_eq!(got.body, "sk-keep-me");

        v.lock();
        v.unlock_with_recovery(&recovery).unwrap();
        let got = v.get_note(&n.id).unwrap();
        assert_eq!(got.title, "API");
        assert_eq!(got.body, "sk-keep-me");
    }

    #[test]
    fn list_previews_omit_body() {
        let (_dir, mut v) = test_vault();
        v.setup("password1234").unwrap();
        let n = v.create_note(None).unwrap();
        v.update_note(
            &n.id,
            Some("Title only".into()),
            Some("super-secret-body".into()),
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        let previews = v.list_note_previews().unwrap();
        assert_eq!(previews.len(), 1);
        assert_eq!(previews[0].title, "Title only");
        // Preview type has no body field — full get still has it.
        assert_eq!(v.get_note(&n.id).unwrap().body, "super-secret-body");
    }

    /// Stand-in for "app update then reopen": process drops Vault, opens same
    /// vault.json path, unlocks with same password — note bodies must be intact.
    /// Invariant: updates must NEVER corrupt saved stickies (SECURITY.md).
    #[test]
    fn failed_write_can_be_retried_after_lock_and_preserves_a_failed_deletion() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault.json");
        let blocked_temp = path.with_extension("json.tmp");
        let password = "test vault password";
        let mut vault = Vault::open_path(path.clone()).unwrap();
        vault.setup(password).unwrap();
        let id = vault.create_note(None).unwrap().id;

        fs::create_dir(&blocked_temp).unwrap();
        assert!(vault
            .update_note(
                &id,
                Some("pending edit".into()),
                None,
                None,
                None,
                None,
                None,
                None,
                None
            )
            .is_err());
        assert!(vault.delete_note(&id).is_err());
        assert_eq!(vault.get_note(&id).unwrap().title, "pending edit");

        vault.lock();
        assert!(!vault.status().unlocked);
        fs::remove_dir(&blocked_temp).unwrap();
        vault.retry_pending_note_save().unwrap();

        let mut reopened = Vault::open_path(path.clone()).unwrap();
        reopened.unlock(password).unwrap();
        assert_eq!(reopened.get_note(&id).unwrap().title, "pending edit");
        reopened.delete_note(&id).unwrap();
        let mut reopened = Vault::open_path(path).unwrap();
        reopened.unlock(password).unwrap();
        assert!(matches!(
            reopened.get_note(&id),
            Err(AppError::NoteNotFound)
        ));
    }

    #[test]
    fn failed_setup_save_leaves_the_vault_uninitialized_for_a_retry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault.json");
        let blocked_temp = path.with_extension("json.tmp");
        let mut vault = Vault::open_path(path.clone()).unwrap();
        fs::create_dir(&blocked_temp).unwrap();
        assert!(vault.setup("test vault password").is_err());
        let status = vault.status();
        assert!(!status.initialized && !status.unlocked);
        assert!(matches!(vault.create_note(None), Err(AppError::Locked)));

        fs::remove_dir(&blocked_temp).unwrap();
        let recovery = vault.setup("test vault password").unwrap();
        let mut reopened = Vault::open_path(path).unwrap();
        reopened.unlock_with_recovery(&recovery).unwrap();
    }

    #[test]
    fn failed_password_change_keeps_the_old_password_after_later_saves() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault.json");
        let blocked_temp = path.with_extension("json.tmp");
        let (old_pw, new_pw) = ("the old vault password", "a brand new vault password");
        let mut vault = Vault::open_path(path.clone()).unwrap();
        vault.setup(old_pw).unwrap();
        let id = vault.create_note(None).unwrap().id;

        fs::create_dir(&blocked_temp).unwrap();
        assert!(vault.change_password(old_pw, new_pw).is_err());
        assert!(vault.set_idle_lock_secs(60).is_err());
        assert_eq!(vault.status().idle_lock_secs, DEFAULT_IDLE_LOCK_SECS);
        fs::remove_dir(&blocked_temp).unwrap();
        // A later save writes the whole header: it must still be the old password's.
        vault
            .update_note(
                &id,
                Some("later".into()),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap();

        let mut reopened = Vault::open_path(path).unwrap();
        assert!(reopened.unlock(new_pw).is_err());
        reopened.unlock(old_pw).unwrap();
        assert_eq!(reopened.get_note(&id).unwrap().title, "later");
        assert_eq!(reopened.status().idle_lock_secs, DEFAULT_IDLE_LOCK_SECS);
    }

    #[cfg(unix)]
    #[test]
    fn vault_files_are_private_to_their_owner_on_unix() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let path = home.join("vault.json");
        let mut vault = Vault::open_path(path.clone()).unwrap();
        vault.setup("test vault password").unwrap();
        vault.create_note(None).unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(&backup_path_for(&path)), 0o600);
        assert_eq!(mode(&home), 0o700);
    }

    #[test]
    fn single_note_persist_survives_reload() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("vault.json");
        let id = {
            let mut v = Vault::open_path(path.clone()).unwrap();
            v.setup("password1234").unwrap();
            let n = v.create_note(Some(NoteColor::Black)).unwrap();
            v.update_note(
                &n.id,
                Some("one".into()),
                Some("body-one".into()),
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            n.id
        };
        // "Upgrade": new process loads existing AppData vault only — never wipe.
        assert!(
            path.exists(),
            "vault.json must remain on disk across restarts"
        );
        let mut v2 = Vault::open_path(path).unwrap();
        v2.unlock("password1234").unwrap();
        let got = v2.get_note(&id).unwrap();
        assert_eq!(got.body, "body-one");
        assert_eq!(got.color, NoteColor::Black);
    }

    /// Format version is intentionally stable; bump only with a reader for older files.
    #[test]
    fn vault_format_version_is_backward_compatible_baseline() {
        assert_eq!(
            VAULT_VERSION, 1,
            "bumping VAULT_VERSION requires a compatible reader for prior on-disk vaults; \
             updates must never strand saved stickies"
        );
    }

    #[test]
    fn persist_replace_overwrites_existing_vault_file() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("vault.json");
        let id = {
            let mut v = Vault::open_path(path.clone()).unwrap();
            v.setup("password1234").unwrap();
            let n = v.create_note(None).unwrap();
            // Second write must replace vault.json (Windows rename-over fails without replace).
            v.update_note(
                &n.id,
                Some("t2".into()),
                Some("body-2".into()),
                None,
                Some(200.0),
                Some(240.0),
                None,
                None,
                None,
            )
            .unwrap();
            n.id
        };
        assert!(path.exists());
        // Last-known-good sibling must exist after a replace (crash safety).
        let bak = backup_path_for(&path);
        assert!(
            bak.exists(),
            "vault.json.bak must be written before replace so a failed swap cannot strand secrets"
        );
        let mut v2 = Vault::open_path(path).unwrap();
        v2.unlock("password1234").unwrap();
        let got = v2.get_note(&id).unwrap();
        assert_eq!(got.title, "t2");
        assert_eq!(got.body, "body-2");
        assert_eq!(got.x, 200.0);
        assert_eq!(got.y, 240.0);
    }

    /// If vault.json is missing but vault.json.bak remains (classic delete-then-rename
    /// crash on older builds), open_path must restore secrets — never look uninitialized.
    ///
    /// `bak` is the pre-replace snapshot (N-1). We write the secret, then a second
    /// meta-only save so bak retains the secret while live moves ahead.
    #[test]
    fn missing_live_vault_restores_from_bak() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("vault.json");
        let bak = backup_path_for(&path);
        let id = {
            let mut v = Vault::open_path(path.clone()).unwrap();
            v.setup("password1234").unwrap();
            let n = v.create_note(None).unwrap();
            v.update_note(
                &n.id,
                Some("bak-title".into()),
                Some("bak-body-secret".into()),
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            // Second persist: bak becomes the snapshot that still has the secret body.
            v.update_note(&n.id, None, None, None, Some(150.0), None, None, None, None)
                .unwrap();
            n.id
        };
        assert!(bak.exists());
        // Simulate catastrophic mid-replace: live file gone, bak still present.
        fs::remove_file(&path).unwrap();
        assert!(!path.exists());

        let mut v2 = Vault::open_path(path.clone()).unwrap();
        assert!(
            v2.status().initialized,
            "must not treat missing live + present bak as fresh install"
        );
        assert!(path.exists(), "live vault.json must be restored from bak");
        v2.unlock("password1234").unwrap();
        let got = v2.get_note(&id).unwrap();
        assert_eq!(got.title, "bak-title");
        assert_eq!(got.body, "bak-body-secret");
    }

    /// Corrupt live file must not wipe secrets when a good bak exists.
    #[test]
    fn corrupt_live_vault_falls_back_to_bak() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("vault.json");
        let bak = backup_path_for(&path);
        let id = {
            let mut v = Vault::open_path(path.clone()).unwrap();
            v.setup("password1234").unwrap();
            let n = v.create_note(None).unwrap();
            v.update_note(
                &n.id,
                Some("good".into()),
                Some("still-here".into()),
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            // Advance live once more so bak freezes on the secret-bearing revision.
            v.update_note(&n.id, None, None, None, Some(160.0), None, None, None, None)
                .unwrap();
            n.id
        };
        // Poison the live file; bak still holds the previous good snapshot.
        fs::write(&path, "{not-json").unwrap();
        assert!(bak.exists());

        let mut v2 = Vault::open_path(path).unwrap();
        assert!(v2.status().initialized);
        v2.unlock("password1234").unwrap();
        let got = v2.get_note(&id).unwrap();
        assert_eq!(got.body, "still-here");
        assert_eq!(got.title, "good");
    }

    /// replace_file must never delete the destination before the new file is in place.
    #[test]
    fn replace_file_keeps_destination_if_source_missing() {
        let dir = tempdir().unwrap();
        let live = dir.path().join("vault.json");
        let missing = dir.path().join("nope.json.tmp");
        fs::write(&live, r#"{"keep":true}"#).unwrap();
        let err = replace_file(&missing, &live).unwrap_err();
        assert!(
            live.exists(),
            "failed replace must leave existing vault.json intact"
        );
        let body = fs::read_to_string(&live).unwrap();
        assert!(
            body.contains("keep"),
            "destination contents must survive: {err}"
        );
    }

    #[test]
    fn setup_rejects_short_password() {
        let (_dir, mut v) = test_vault();
        let err = v.setup("short").unwrap_err();
        assert!(err.to_string().contains("12"));
        assert!(!v.status().initialized);
    }

    #[test]
    fn double_setup_fails() {
        let (_dir, mut v) = test_vault();
        v.setup("password1234").unwrap();
        assert!(matches!(
            v.setup("password456"),
            Err(AppError::AlreadyInitialized)
        ));
    }

    #[test]
    fn double_unlock_fails() {
        let (_dir, mut v) = test_vault();
        v.setup("password1234").unwrap();
        assert!(matches!(
            v.unlock("password1234"),
            Err(AppError::AlreadyUnlocked)
        ));
    }

    #[test]
    fn bad_recovery_key_fails() {
        let (_dir, mut v) = test_vault();
        v.setup("password1234").unwrap();
        v.lock();
        assert!(v.unlock_with_recovery("not-a-real-key").is_err());
        assert!(v
            .unlock_with_recovery(
                "0000000000000000000000000000000000000000000000000000000000000000"
            )
            .is_err());
    }

    #[test]
    fn change_password_rejects_wrong_current() {
        let (_dir, mut v) = test_vault();
        v.setup("password1234").unwrap();
        assert!(v
            .change_password("wrong-current", "new-password-456")
            .is_err());
        // still unlocked with original
        assert!(v.status().unlocked);
        v.lock();
        v.unlock("password1234").unwrap();
    }

    #[test]
    fn change_password_rejects_short_new() {
        let (_dir, mut v) = test_vault();
        v.setup("password1234").unwrap();
        assert!(v.change_password("password1234", "short").is_err());
    }

    #[test]
    fn idle_lock_zero_never_auto_locks() {
        let (_dir, mut v) = test_vault();
        v.setup("password1234").unwrap();
        v.set_idle_lock_secs(0).unwrap();
        assert!(!v.check_idle_lock());
        assert!(v.status().unlocked);
    }

    #[test]
    fn idle_lock_triggers_after_elapsed() {
        let (_dir, mut v) = test_vault();
        v.setup("password1234").unwrap();
        v.set_idle_lock_secs(1).unwrap();
        // Force last_activity into the past.
        if let Some(s) = v.session.as_mut() {
            s.last_activity = Instant::now() - Duration::from_secs(5);
        }
        assert!(v.check_idle_lock());
        assert!(!v.status().unlocked);
    }

    #[test]
    fn tampered_ciphertext_fails_unlock_load() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("vault.json");
        {
            let mut v = Vault::open_path(path.clone()).unwrap();
            v.setup("password1234").unwrap();
            let n = v.create_note(None).unwrap();
            v.update_note(
                &n.id,
                Some("t".into()),
                Some("body".into()),
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap();
        }
        // Flip a byte in the on-disk ciphertext.
        let raw = fs::read_to_string(&path).unwrap();
        let mut file: VaultFile = serde_json::from_str(&raw).unwrap();
        assert!(!file.notes.is_empty());
        let mut bytes = B64.decode(&file.notes[0].ciphertext_b64).unwrap();
        let idx = bytes.len() - 1;
        bytes[idx] ^= 0xff;
        file.notes[0].ciphertext_b64 = B64.encode(&bytes);
        fs::write(&path, serde_json::to_string_pretty(&file).unwrap()).unwrap();

        let mut v2 = Vault::open_path(path).unwrap();
        // Password verifier still ok, but note decrypt must fail during load.
        assert!(v2.unlock("password1234").is_err());
    }

    #[test]
    fn color_css_pairs_are_nonempty() {
        for c in [
            NoteColor::Yellow,
            NoteColor::Green,
            NoteColor::Pink,
            NoteColor::Blue,
            NoteColor::Purple,
            NoteColor::Gray,
            NoteColor::Black,
            NoteColor::DarkGreen,
        ] {
            assert!(c.as_css().starts_with('#'));
            assert!(c.text_css().starts_with('#'));
        }
    }

    #[test]
    fn status_reports_counts_when_locked() {
        let (_dir, mut v) = test_vault();
        v.setup("password1234").unwrap();
        v.create_note(None).unwrap();
        v.create_note(Some(NoteColor::Blue)).unwrap();
        v.lock();
        let s = v.status();
        assert!(s.initialized);
        assert!(!s.unlocked);
        assert_eq!(s.note_count, 2);
        assert!(s.has_recovery_key);
    }

    #[test]
    fn vault_file_contains_no_plaintext_body() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("vault.json");
        {
            let mut v = Vault::open_path(path.clone()).unwrap();
            v.setup("password1234").unwrap();
            let n = v.create_note(None).unwrap();
            v.update_note(
                &n.id,
                Some("SecretTitleXYZ".into()),
                Some("SuperSecretBodyXYZ".into()),
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap();
        }
        let disk = fs::read_to_string(&path).unwrap();
        assert!(
            !disk.contains("SuperSecretBodyXYZ"),
            "body must not appear in vault.json"
        );
        assert!(
            !disk.contains("SecretTitleXYZ"),
            "title must not appear in vault.json"
        );
        assert!(disk.contains("ciphertext_b64"));
    }

    #[test]
    fn unlock_throttle_allows_under_threshold() {
        let mut t = UnlockThrottle::new();
        for _ in 0..4 {
            assert!(t.check().is_ok());
            t.record_failure();
        }
        // 4 failures — still allowed
        assert!(t.check().is_ok());
    }

    #[test]
    fn unlock_throttle_blocks_after_threshold() {
        let mut t = UnlockThrottle::new();
        for _ in 0..5 {
            let _ = t.check();
            t.record_failure();
        }
        let err = t.check().unwrap_err().to_string();
        assert!(
            err.to_lowercase().contains("too many") || err.to_lowercase().contains("retry"),
            "unexpected message: {err}"
        );
    }

    #[test]
    fn unlock_throttle_success_clears_failures() {
        let mut t = UnlockThrottle::new();
        for _ in 0..4 {
            t.record_failure();
        }
        t.record_success();
        assert!(t.check().is_ok());
        // Can fail again without immediate block
        for _ in 0..4 {
            t.record_failure();
        }
        assert!(t.check().is_ok());
    }

    #[test]
    fn unlock_throttle_escalates_cooldown() {
        let mut t = UnlockThrottle::new();
        // First block at 5 failures → 10s tier (strike 1)
        for _ in 0..5 {
            t.record_failure();
        }
        let err1 = t.check().unwrap_err().to_string();
        assert!(
            err1.contains("10"),
            "first cooldown should be ~10s, got: {err1}"
        );

        // Expire cooldown; failures already cleared by record_failure
        t.blocked_until = Some(Instant::now() - Duration::from_secs(1));
        assert!(t.check().is_ok());

        // Second block → 30s tier (strike 2)
        for _ in 0..5 {
            t.record_failure();
        }
        let err2 = t.check().unwrap_err().to_string();
        assert!(
            err2.contains("30"),
            "second cooldown should escalate to ~30s, got: {err2}"
        );

        // Success resets strikes
        t.record_success();
        for _ in 0..5 {
            t.record_failure();
        }
        let err3 = t.check().unwrap_err().to_string();
        assert!(
            err3.contains("10"),
            "after success, cooldown should reset to 10s, got: {err3}"
        );
    }

    #[test]
    fn get_missing_note_errors() {
        let (_dir, mut v) = test_vault();
        v.setup("password1234").unwrap();
        assert!(matches!(
            v.get_note("00000000-0000-0000-0000-000000000000"),
            Err(AppError::NoteNotFound)
        ));
    }

    #[test]
    fn delete_missing_note_errors() {
        let (_dir, mut v) = test_vault();
        v.setup("password1234").unwrap();
        assert!(matches!(
            v.delete_note("00000000-0000-0000-0000-000000000000"),
            Err(AppError::NoteNotFound)
        ));
    }

    #[test]
    fn update_geometry_and_always_on_top() {
        let (_dir, mut v) = test_vault();
        v.setup("password1234").unwrap();
        let n = v.create_note(Some(NoteColor::Blue)).unwrap();
        v.update_note(
            &n.id,
            None,
            None,
            Some(NoteColor::Purple),
            Some(10.0),
            Some(20.0),
            Some(400.0),
            Some(300.0),
            Some(true),
        )
        .unwrap();
        let got = v.get_note(&n.id).unwrap();
        assert_eq!(got.color, NoteColor::Purple);
        assert_eq!(got.x, 10.0);
        assert_eq!(got.y, 20.0);
        assert_eq!(got.width, 400.0);
        assert_eq!(got.height, 300.0);
        assert!(got.always_on_top);
    }

    #[test]
    fn list_notes_sorted_by_updated() {
        let (_dir, mut v) = test_vault();
        v.setup("password1234").unwrap();
        let a = v.create_note(None).unwrap();
        let b = v.create_note(None).unwrap();
        // Touch a so it becomes most recently updated
        v.update_note(
            &a.id,
            Some("later".into()),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        let list = v.list_notes().unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id, a.id, "most recently updated first");
        assert_eq!(list[1].id, b.id);
    }

    #[test]
    fn update_clamps_geometry_to_min_max() {
        let (_dir, mut v) = test_vault();
        v.setup("password1234").unwrap();
        let n = v.create_note(None).unwrap();
        // Below min → floor
        v.update_note(
            &n.id,
            None,
            None,
            None,
            None,
            None,
            Some(10.0),
            Some(10.0),
            None,
        )
        .unwrap();
        let got = v.get_note(&n.id).unwrap();
        assert_eq!(got.width, NOTE_MIN_WIDTH);
        assert_eq!(got.height, NOTE_MIN_HEIGHT);

        // Above max → ceiling
        v.update_note(
            &n.id,
            None,
            None,
            None,
            None,
            None,
            Some(5000.0),
            Some(5000.0),
            None,
        )
        .unwrap();
        let got = v.get_note(&n.id).unwrap();
        assert_eq!(got.width, NOTE_MAX_SIZE);
        assert_eq!(got.height, NOTE_MAX_SIZE);
    }

    #[test]
    fn create_note_default_geometry_and_not_always_on_top() {
        let (_dir, mut v) = test_vault();
        v.setup("password1234").unwrap();
        let n = v.create_note(None).unwrap();
        assert_eq!(n.width, NOTE_MIN_WIDTH);
        assert_eq!(n.height, NOTE_DEFAULT_HEIGHT);
        assert!(!n.always_on_top, "new notes float only when pinned");
        assert_eq!(n.color, NoteColor::Yellow);
        assert_eq!(n.x, 120.0);
        assert_eq!(n.y, 120.0);
    }

    #[test]
    fn set_idle_lock_secs_persists_across_lock() {
        let (_dir, mut v) = test_vault();
        v.setup("password1234").unwrap();
        v.set_idle_lock_secs(42).unwrap();
        assert_eq!(v.status().idle_lock_secs, 42);
        v.lock();
        assert_eq!(v.status().idle_lock_secs, 42);
        v.unlock("password1234").unwrap();
        assert_eq!(v.status().idle_lock_secs, 42);
    }

    #[test]
    fn set_idle_lock_secs_requires_unlock() {
        let (_dir, mut v) = test_vault();
        v.setup("password1234").unwrap();
        v.lock();
        assert!(matches!(v.set_idle_lock_secs(10), Err(AppError::Locked)));
    }

    #[test]
    fn set_idle_lock_secs_clamps_to_ceiling() {
        let (_dir, mut v) = test_vault();
        v.setup("password1234").unwrap();
        v.set_idle_lock_secs(MAX_IDLE_LOCK_SECS + 9999).unwrap();
        assert_eq!(v.status().idle_lock_secs, MAX_IDLE_LOCK_SECS);
        v.set_idle_lock_secs(0).unwrap();
        assert_eq!(v.status().idle_lock_secs, 0);
    }

    #[test]
    fn lock_then_wrong_password_keeps_locked() {
        let (_dir, mut v) = test_vault();
        v.setup("password1234").unwrap();
        v.lock();
        assert!(v.unlock("definitely-wrong").is_err());
        assert!(!v.status().unlocked);
        // Correct password still works after a failed attempt
        v.unlock("password1234").unwrap();
        assert!(v.status().unlocked);
    }

    #[test]
    fn empty_title_and_body_roundtrip() {
        let (_dir, mut v) = test_vault();
        v.setup("password1234").unwrap();
        let n = v.create_note(None).unwrap();
        assert_eq!(n.title, "");
        assert_eq!(n.body, "");
        v.update_note(
            &n.id,
            Some("".into()),
            Some("".into()),
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        let got = v.get_note(&n.id).unwrap();
        assert_eq!(got.title, "");
        assert_eq!(got.body, "");
    }

    #[test]
    fn color_css_matches_frontend_palette() {
        // Must stay in lockstep with src/types.ts COLORS
        let expected: &[(&str, &str, &str)] = &[
            ("yellow", "#ffe566", "#1a1508"),
            ("green", "#b8e08a", "#14210f"),
            ("pink", "#f5a8c0", "#2a0f18"),
            ("blue", "#7ec4f5", "#0c1a28"),
            ("purple", "#c79be0", "#1c0f24"),
            ("gray", "#d4d4d8", "#18181b"),
            ("black", "#121212", "#fafafa"),
            ("darkgreen", "#163d2c", "#ecfdf5"),
        ];
        let colors = [
            NoteColor::Yellow,
            NoteColor::Green,
            NoteColor::Pink,
            NoteColor::Blue,
            NoteColor::Purple,
            NoteColor::Gray,
            NoteColor::Black,
            NoteColor::DarkGreen,
        ];
        for (c, (name, bg, fg)) in colors.iter().zip(expected.iter()) {
            assert_eq!(c.as_css(), *bg, "{name} bg");
            assert_eq!(c.text_css(), *fg, "{name} fg");
        }
    }

    #[test]
    fn unicode_password_and_note_content() {
        let (_dir, mut v) = test_vault();
        // 12+ unicode scalar values
        let pw = "пароль🔐ok-extra"; // cyrillic + emoji
        assert!(pw.chars().count() >= 12);
        v.setup(pw).unwrap();
        let n = v.create_note(None).unwrap();
        v.update_note(
            &n.id,
            Some("标题 🔑".into()),
            Some("こんにちは — café".into()),
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        v.lock();
        v.unlock(pw).unwrap();
        let got = v.get_note(&n.id).unwrap();
        assert_eq!(got.title, "标题 🔑");
        assert_eq!(got.body, "こんにちは — café");
    }

    #[test]
    fn wrong_password_is_bad_password_not_crypto() {
        let (_dir, mut v) = test_vault();
        v.setup("password1234").unwrap();
        v.lock();
        let err = v.unlock("wrong-password").unwrap_err();
        assert!(
            matches!(err, AppError::BadPassword),
            "wrong password must surface as BadPassword, got: {err:?}"
        );
        assert!(!v.status().unlocked);
    }

    #[test]
    fn unlock_not_initialized_errors() {
        let (_dir, mut v) = test_vault();
        assert!(matches!(
            v.unlock("password1234"),
            Err(AppError::NotInitialized)
        ));
        assert!(matches!(
            v.unlock_with_recovery("abcd"),
            Err(AppError::NotInitialized)
        ));
    }

    #[test]
    fn operations_require_unlock() {
        let (_dir, mut v) = test_vault();
        v.setup("password1234").unwrap();
        let id = v.create_note(None).unwrap().id;
        v.lock();
        assert!(matches!(v.list_notes(), Err(AppError::Locked)));
        assert!(matches!(v.list_note_previews(), Err(AppError::Locked)));
        assert!(matches!(v.get_note(&id), Err(AppError::Locked)));
        assert!(matches!(v.create_note(None), Err(AppError::Locked)));
        assert!(matches!(
            v.update_note(
                &id,
                Some("x".into()),
                None,
                None,
                None,
                None,
                None,
                None,
                None
            ),
            Err(AppError::Locked)
        ));
        assert!(matches!(v.delete_note(&id), Err(AppError::Locked)));
    }

    #[test]
    fn delete_note_removes_from_disk() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("vault.json");
        let id = {
            let mut v = Vault::open_path(path.clone()).unwrap();
            v.setup("password1234").unwrap();
            let n = v.create_note(None).unwrap();
            v.update_note(
                &n.id,
                Some("gone".into()),
                Some("bye".into()),
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            n.id
        };
        {
            let mut v = Vault::open_path(path.clone()).unwrap();
            v.unlock("password1234").unwrap();
            v.delete_note(&id).unwrap();
            assert!(matches!(v.get_note(&id), Err(AppError::NoteNotFound)));
            assert_eq!(v.list_notes().unwrap().len(), 0);
        }
        let mut v2 = Vault::open_path(path).unwrap();
        v2.unlock("password1234").unwrap();
        assert_eq!(v2.list_notes().unwrap().len(), 0);
        assert_eq!(v2.status().note_count, 0);
    }

    #[test]
    fn recovery_key_accepts_spaced_and_dashed_input() {
        let (_dir, mut v) = test_vault();
        let recovery = v.setup("password1234").unwrap();
        v.lock();
        // Insert extra spaces / mixed case — normalize_recovery_key must accept.
        let spaced = recovery
            .chars()
            .flat_map(|c| [c, ' '])
            .collect::<String>()
            .to_lowercase();
        v.unlock_with_recovery(&spaced).unwrap();
        assert!(v.status().unlocked);
        v.lock();
        v.unlock_with_recovery(&recovery.to_lowercase()).unwrap();
        assert!(v.status().unlocked);
    }

    #[test]
    fn touch_resets_idle_timer() {
        let (_dir, mut v) = test_vault();
        v.setup("password1234").unwrap();
        v.set_idle_lock_secs(10).unwrap();
        // Close to (but not past) the deadline: touch must push it back out.
        if let Some(s) = v.session.as_mut() {
            s.last_activity = Instant::now() - Duration::from_secs(8);
        }
        v.touch();
        let elapsed = v.session.as_ref().unwrap().last_activity.elapsed();
        assert!(
            elapsed < Duration::from_secs(2),
            "touch must refresh activity"
        );
        assert!(!v.check_idle_lock());
        assert!(v.status().unlocked);
    }

    #[test]
    fn update_rejects_non_finite_geometry() {
        let (_dir, mut v) = test_vault();
        v.setup("password1234").unwrap();
        let n = v.create_note(None).unwrap();
        let before = v.get_note(&n.id).unwrap();

        v.update_note(
            &n.id,
            None,
            None,
            None,
            Some(f64::NAN),
            Some(f64::INFINITY),
            Some(f64::NAN),
            Some(f64::NEG_INFINITY),
            None,
        )
        .unwrap();
        let got = v.get_note(&n.id).unwrap();
        assert_eq!(got.x, before.x, "NaN x must keep previous");
        assert_eq!(got.y, before.y, "inf y must keep previous");
        assert_eq!(got.width, before.width, "NaN width must keep previous");
        assert_eq!(got.height, before.height, "inf height must keep previous");
        assert!(got.width.is_finite() && got.height.is_finite());
    }

    #[test]
    fn sanitize_size_and_position_helpers() {
        assert_eq!(
            sanitize_size(10.0, NOTE_MIN_WIDTH, NOTE_MAX_SIZE, 400.0),
            NOTE_MIN_WIDTH
        );
        assert_eq!(
            sanitize_size(5000.0, NOTE_MIN_WIDTH, NOTE_MAX_SIZE, 400.0),
            NOTE_MAX_SIZE
        );
        assert_eq!(
            sanitize_size(f64::NAN, NOTE_MIN_WIDTH, NOTE_MAX_SIZE, 400.0),
            400.0
        );
        assert_eq!(
            sanitize_size(f64::INFINITY, NOTE_MIN_WIDTH, NOTE_MAX_SIZE, 400.0),
            400.0
        );
        assert_eq!(sanitize_position(12.5, 0.0), 12.5);
        assert_eq!(sanitize_position(f64::NAN, 99.0), 99.0);
        assert_eq!(sanitize_position(f64::NEG_INFINITY, 99.0), 99.0);
    }

    #[test]
    fn list_previews_sorted_and_omit_secret_fields() {
        let (_dir, mut v) = test_vault();
        v.setup("password1234").unwrap();
        let a = v.create_note(None).unwrap();
        let b = v.create_note(Some(NoteColor::Pink)).unwrap();
        v.update_note(
            &a.id,
            Some("alpha-secret-title".into()),
            Some("alpha-body-should-not-leak".into()),
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        // Touch b last so it sorts first
        v.update_note(
            &b.id,
            Some("beta".into()),
            Some("beta-body".into()),
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        let previews = v.list_note_previews().unwrap();
        assert_eq!(previews.len(), 2);
        assert_eq!(previews[0].id, b.id);
        assert_eq!(previews[1].id, a.id);
        assert_eq!(previews[1].title, "alpha-secret-title");
        // Compile-time: NotePreviewDto has no body — runtime JSON must not either.
        let json = serde_json::to_string(&previews).unwrap();
        assert!(!json.contains("alpha-body-should-not-leak"));
        assert!(!json.contains("beta-body"));
        assert!(!json.contains("\"body\""));
    }

    #[test]
    fn legacy_vault_without_password_wrap_still_unlocks() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("vault.json");
        let note_id = {
            let mut v = Vault::open_path(path.clone()).unwrap();
            v.setup("password1234").unwrap();
            let n = v.create_note(None).unwrap();
            v.update_note(
                &n.id,
                Some("legacy".into()),
                Some("body".into()),
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            n.id
        };
        // Strip password_wrapped_key_b64 and re-encrypt notes under the
        // password-derived key (true pre-wrap layout).
        let raw = fs::read_to_string(&path).unwrap();
        let mut file: VaultFile = serde_json::from_str(&raw).unwrap();
        file.header.password_wrapped_key_b64 = None;
        let salt = B64.decode(&file.header.salt_b64).unwrap();
        let pw_key = derive_key(
            "password1234",
            &salt,
            file.header.argon2_m_kib,
            file.header.argon2_t,
            file.header.argon2_p,
        )
        .unwrap();
        for note in &mut file.notes {
            let plain = NotePlain {
                title: "legacy".into(),
                body: "body".into(),
            };
            note.ciphertext_b64 = Vault::encrypt_note_blob(&pw_key, &note.meta.id, &plain).unwrap();
        }
        fs::write(&path, serde_json::to_string_pretty(&file).unwrap()).unwrap();

        let mut v = Vault::open_path(path).unwrap();
        v.unlock("password1234").unwrap();
        assert!(v.status().unlocked);
        let got = v.get_note(&note_id).unwrap();
        assert_eq!(got.title, "legacy");
        assert_eq!(got.body, "body");
    }

    #[test]
    fn touch_after_idle_deadline_does_not_revive_session() {
        let (_dir, mut v) = test_vault();
        v.setup("password1234").unwrap();
        v.set_idle_lock_secs(1).unwrap();
        if let Some(s) = v.session.as_mut() {
            s.last_activity = Instant::now() - Duration::from_secs(5);
        }
        v.touch();
        assert!(
            v.is_idle_lock_due(),
            "activity after the deadline must not postpone auto-lock"
        );
    }

    #[test]
    fn idle_lock_inside_vault_call_flags_ui_teardown_once() {
        let (_dir, mut v) = test_vault();
        v.setup("password1234").unwrap();
        let id = v.create_note(None).unwrap().id;
        v.set_idle_lock_secs(1).unwrap();
        if let Some(s) = v.session.as_mut() {
            s.last_activity = Instant::now() - Duration::from_secs(5);
        }
        // A sticky save after the deadline locks inside the vault call...
        assert!(matches!(v.get_note(&id), Err(AppError::Locked)));
        assert!(!v.status().unlocked);
        // ...and the app layer is told exactly once to close stickies.
        assert!(v.take_idle_lock_needs_ui());
        assert!(!v.take_idle_lock_needs_ui());
    }

    #[test]
    fn manual_lock_clears_pending_idle_ui_flag() {
        let (_dir, mut v) = test_vault();
        v.setup("password1234").unwrap();
        v.set_idle_lock_secs(1).unwrap();
        if let Some(s) = v.session.as_mut() {
            s.last_activity = Instant::now() - Duration::from_secs(5);
        }
        assert!(v.check_idle_lock());
        v.lock();
        assert!(!v.take_idle_lock_needs_ui());
    }

    #[test]
    fn change_password_keeps_vault_kdf_params_for_recovery() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("vault.json");
        // Build a vault whose header uses non-default (cheaper) KDF params,
        // as an older or future build might have written.
        let recovery = {
            let mut v = Vault::open_path(path.clone()).unwrap();
            v.setup("password1234").unwrap()
        };
        let raw = fs::read_to_string(&path).unwrap();
        let mut file: VaultFile = serde_json::from_str(&raw).unwrap();
        let salt = B64.decode(&file.header.salt_b64).unwrap();
        let (m, t, p) = (8 * 1024, 1, 1);
        let rkey = derive_key(
            &normalize_recovery_key(&recovery),
            &salt,
            ARGON2_M_KIB,
            ARGON2_T,
            ARGON2_P,
        )
        .unwrap();
        let content = crypto::decrypt(
            &rkey,
            &B64.decode(file.header.wrapped_master_b64.as_ref().unwrap())
                .unwrap(),
            b"secretsticky-wrap",
        )
        .unwrap();
        let content = MasterKey::from_slice(&content).unwrap();
        let pw = derive_key("password1234", &salt, m, t, p).unwrap();
        let rk = derive_key(&normalize_recovery_key(&recovery), &salt, m, t, p).unwrap();
        file.header.argon2_m_kib = m;
        file.header.argon2_t = t;
        file.header.argon2_p = p;
        file.header.verifier_b64 =
            B64.encode(encrypt(&pw, b"secretsticky-ok", b"secretsticky-verifier").unwrap());
        file.header.password_wrapped_key_b64 =
            Some(B64.encode(encrypt(&pw, content.as_bytes(), b"secretsticky-pw-wrap").unwrap()));
        file.header.recovery_verifier_b64 =
            Some(B64.encode(
                encrypt(&rk, b"secretsticky-recovery-ok", b"secretsticky-recovery").unwrap(),
            ));
        file.header.wrapped_master_b64 =
            Some(B64.encode(encrypt(&rk, content.as_bytes(), b"secretsticky-wrap").unwrap()));
        fs::write(&path, serde_json::to_string_pretty(&file).unwrap()).unwrap();

        let mut v = Vault::open_path(path.clone()).unwrap();
        v.unlock("password1234").unwrap();
        v.change_password("password1234", "new-password-456")
            .unwrap();
        v.lock();
        v.unlock("new-password-456").unwrap();
        v.lock();
        v.unlock_with_recovery(&recovery)
            .expect("recovery key must keep working after a password change");
    }

    #[test]
    fn corrupt_live_vault_is_kept_aside_when_restoring_bak() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("vault.json");
        {
            let mut v = Vault::open_path(path.clone()).unwrap();
            v.setup("password1234").unwrap();
            v.create_note(None).unwrap();
        }
        fs::write(&path, "{not-json").unwrap();
        let v2 = Vault::open_path(path.clone()).unwrap();
        assert!(v2.status().initialized);
        let corrupt = corrupt_path_for(&path);
        assert_eq!(fs::read_to_string(corrupt).unwrap(), "{not-json");
    }

    #[test]
    fn unlock_throttle_evict_never_panics() {
        // Exercise eviction directly; must be safe regardless of clock age.
        let mut t = UnlockThrottle::new();
        t.failures.push(Instant::now());
        t.evict_stale();
        assert_eq!(t.failures.len(), 1);
    }

    #[test]
    fn empty_password_rejected_on_setup_and_change() {
        let (_dir, mut v) = test_vault();
        assert!(matches!(v.setup(""), Err(AppError::Message(_))));
        assert!(matches!(v.setup("short"), Err(AppError::Message(_))));
        v.setup("password1234").unwrap();
        assert!(matches!(
            v.change_password("password1234", "tiny"),
            Err(AppError::Message(_))
        ));
    }
}

// SPDX-FileCopyrightText: 2026 Zexin Yuan <gpm@yzx9.xyz>
//
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::path::{Path, PathBuf};
use std::{fmt, io};

use serde_json;
use tokio::fs;

use crate::config_lock::ConfigLock;
use crate::crypto;
use crate::error::{Error, ErrorCode};
use crate::identity::{IdentityType, classify_identity};
use crate::seal::Seal;
use crate::signing::AuthenticityConfig;
use crate::storage::{GitAuth, pick_auth};

/// Default commit author name used when none is configured. Single source of
/// the value — read by the commit fallback and surfaced to the UI for display.
pub(crate) const DEFAULT_COMMIT_NAME: &str = "gpm";
/// Default commit author email used when none is configured.
pub(crate) const DEFAULT_COMMIT_EMAIL: &str = "gpm@local";

/// Default seconds a revealed password stays in the DOM before auto-clear.
/// Used when `view_clear_secs` is `None` (the field is absent, e.g. an older
/// config predating the setting).
pub const DEFAULT_VIEW_CLEAR_SECS: u64 = 45;
/// Default seconds the clipboard holds a copied password before auto-clear.
/// Used when `clipboard_clear_secs` is `None`.
pub const DEFAULT_CLIPBOARD_CLEAR_SECS: u64 = 45;

/// How the app auto-locks the identity cache.
///
/// `Immediate` (the default) is the no-cache, per-operation mode: the identity
/// is wiped right after each secret access rather than held for a session. The
/// UI splits this from the hard "lock overlay" transition so a just-revealed
/// password can stay on screen until its own view-clear timer. `Idle(n)` is the
/// classic session model (wipe after `n` seconds of inactivity); `Never` keeps
/// the identity cached until a manual lock.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, Default, ts_rs::TS,
)]
#[serde(rename_all = "lowercase")]
pub enum LockMode {
    /// Per-operation: wipe the identity immediately after each secret access.
    /// No idle timer is armed.
    #[default]
    Immediate,
    /// Session: keep the identity cached, wipe after `n` seconds of inactivity.
    Idle(#[ts(type = "number")] u64),
    /// Never auto-lock; the identity stays cached until a manual lock.
    Never,
}

impl LockMode {
    /// Whether this is the default variant ([`LockMode::Immediate`]). Used to
    /// skip the field from `repo.json` when unset, so a config that never
    /// touched the setting is byte-identical to one written before the field
    /// existed.
    #[must_use]
    pub fn is_default(&self) -> bool {
        matches!(self, Self::Immediate)
    }
}

/// Atomic write: write data to a temp file then rename over the target.
///
/// Prevents file corruption if the write fails mid-operation. Used for every
/// sealed slot here (identity, `app_id_pass`, `repo.json`, the `app.json`
/// behavior slot — each written after its `.seal()`) and, via the app shell,
/// for the plaintext `pref.json` and `.sync_attention` marker.
///
/// The temp name is made unique per call (`<name>.<pid>.<counter>.tmp`), so
/// two concurrent saves to the same target never write the same temp file
/// (the pre-suffix fixed `.tmp` could commit one writer's content under the
/// other's rename). Stale temps from a crashed process are swept best-effort
/// at startup alongside the seal migration.
///
/// # Errors
///
/// Returns an error if the temp write or the rename fails (e.g. disk full,
/// permission denied).
pub async fn save_atomic(path: &Path, data: &[u8]) -> Result<(), Error> {
    static TMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = TMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let file_name = path
        .file_name()
        .map_or_else(|| "gpm".to_string(), |s| s.to_string_lossy().into_owned());
    let temp_path = path.with_file_name(format!("{file_name}.{}.{}.tmp", std::process::id(), n));
    if let Err(e) = fs::write(&temp_path, data).await {
        // A failed temp write (ENOSPC/EACCES) must not strand the partial temp;
        // the startup sweep only catches the process-death case.
        let _ = fs::remove_file(&temp_path).await;
        return Err(e.into());
    }
    match fs::rename(&temp_path, path).await {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = fs::remove_file(&temp_path).await;
            Err(e.into())
        }
    }
}

/// Best-effort sweep of orphaned temp files (`*.tmp`, any writer) in the
/// config dir. Runs at startup next to the seal migration: a `save_atomic`
/// interrupted by a process death leaves its temp behind forever otherwise.
///
/// Race window: a LIVE writer's in-flight temp (created, rename pending) can
/// be caught by the sweep — the deletion turns that one save into a loud
/// error, never corruption. Only temps older than a grace window are swept to
/// shrink that window to process-death leftovers (a live writer's temp is
/// milliseconds old; a crashed one's is at least one app-restart old).
#[allow(clippy::case_sensitive_file_extension_comparisons)] // ".tmp" is our naming, not an extension
pub(crate) fn sweep_tmp_files(config_dir: &Path) {
    const GRACE: std::time::Duration = std::time::Duration::from_mins(1);
    let Ok(entries) = std::fs::read_dir(config_dir) else {
        return;
    };
    let cutoff = std::time::SystemTime::now()
        .checked_sub(GRACE)
        .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.ends_with(".tmp") {
            continue;
        }
        // Only stale temps: modified before the grace cutoff. An unreadable
        // mtime keeps the file (fail-safe, never sweeps live data).
        let Ok(meta) = entry.metadata() else { continue };
        let Ok(modified) = meta.modified() else {
            continue;
        };
        if modified < cutoff {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Configuration and identity persistence for a password store.
///
/// This is the **sealed-files tier** of gpm's two persistence tiers: (1) Git —
/// the age-encrypted repository of secrets; (2) sealed files — `repo.json`,
/// `identity`, and the sealed merged `app.json` (all app preferences), owned
/// here. The secrets themselves live in tier 1 (the on-disk clone this config
/// points at); tier 2 is local metadata that never leaves the device. (R074
/// collapsed the former plaintext `pref.json` tier into the sealed `app.json`,
/// so the config tier holds zero plaintext.)
///
/// Manages storage of the age identity and repository-scoped configuration in
/// an app-private directory. On Android, this is app-private storage; on
/// desktop, it's the standard config directory. R064 splits the seal into two
/// keys (the `master_seal` / `vault_seal` fields): the auth-free `master_seal`
/// seals `repo.json` + `app.json`; the biometric-gated `vault_seal` seals
/// `identity` + `app_id_pass`. On desktop the keys are `None` so both seals
/// are plaintext passthroughs.
#[derive(Debug)]
#[allow(clippy::struct_field_names)] // `config_dir` is a deliberate, clear name
pub struct Config {
    config_dir: PathBuf,
    /// Auth-free AEAD layer — seals non-secret metadata (`repo.json`,
    /// `app.json`). Backed by the permanent auth-free **master key** (R064).
    /// `None` ⇒ plaintext passthrough (desktop / tests).
    master_seal: Seal,
    /// Auth-gated AEAD layer — seals the age `identity` and its passphrase slot
    /// (`app_id_pass`). Backed by the **vault key** (biometric when App Lock is
    /// on). `None` ⇒ plaintext passthrough (desktop / tests).
    vault_seal: Seal,
}

impl Config {
    /// Create a new config instance rooted at the given directory.
    ///
    /// `master_key` seeds both seals — it seals `repo.json` + `app.json` via
    /// `master_seal` and `identity`/`app_id_pass` via `vault_seal` (R064
    /// initializes both to this same key until a distinct vault key is threaded
    /// in). Pass `None` for plaintext passthrough (desktop / tests).
    ///
    /// **R064 bridge:** both the auth-free `master_seal` (metadata) and the
    /// auth-gated `vault_seal` (identity) are initialized to the same injected
    /// key, so behavior is identical to the pre-split single seal. A later
    /// chunk threads a distinct vault key so `vault_seal` gates the identity
    /// while `master_seal` stays auth-free.
    #[must_use]
    pub fn new(config_dir: PathBuf, master_key: Option<[u8; 32]>) -> Self {
        Self {
            config_dir,
            master_seal: Seal::new(master_key),
            vault_seal: Seal::new(master_key),
        }
    }

    /// Replace the seal master key at runtime. Used by the app-launch
    /// biometric lock to inject the key after the unlock prompt (retrieved from
    /// the biometric-gated Keystore) and to wipe it (`None`) when the process is
    /// backgrounded, so a locked store's envelopes fail `SealKeyUnavailable`
    /// until the next unlock. On desktop the key stays `None` (passthrough).
    ///
    /// **R064:** sets **`master_seal` only** (the auth-free metadata key). The
    /// vault key is injected separately via [`set_vault_key`](Self::set_vault_key);
    /// callers that need both seals keyed pair the two calls explicitly.
    pub fn set_master_key(&self, master_key: Option<[u8; 32]>) {
        self.master_seal.set_key(master_key);
    }

    /// Replace the vault key at runtime (R064). The vault key gates `identity` +
    /// `app_id_pass` (the age identity). Today it is the biometric key when App Lock
    /// is on, and equals the master key when App Lock is off (no separate vault key
    /// exists then). Injected after the unlock prompt (`Some`); wiped on `do_app_lock`
    /// (`None`) so a locked app cannot read the identity even from a memory snapshot.
    /// On desktop it stays `None` (passthrough).
    pub fn set_vault_key(&self, vault_key: Option<[u8; 32]>) {
        self.vault_seal.set_key(vault_key);
    }

    /// Whether a master key is currently in memory (i.e. a real metadata envelope can
    /// be produced right now). Delegates to [`Seal::has_key`]: `false` on desktop
    /// (passthrough) and while the app-launch lock holds the key wiped. The
    /// `m0004`/`m0005`/`m0006` metadata migrations gate their sealed `app.json` write
    /// on this so they never write plaintext where an envelope is expected, and never
    /// defer on desktop.
    #[must_use]
    pub fn has_master_key(&self) -> bool {
        self.master_seal.has_key()
    }

    /// Whether a vault key is currently in memory — i.e. a real `identity` /
    /// `app_id_pass` envelope can be produced. The m0007 vault-key migration gates on
    /// this (analogous to how the metadata migrations gate on `has_master_key`).
    /// `false` on desktop (passthrough) and while the app-launch lock holds the vault
    /// key wiped. While the app shell bridges vault = master, this tracks the master.
    #[must_use]
    pub fn has_vault_key(&self) -> bool {
        self.vault_seal.has_key()
    }

    /// The current master seal key, if any — for transferring an injected key
    /// onto a facade built mid-session (see [`Seal::key`]). `None` on
    /// desktop/tests (passthrough).
    #[must_use]
    pub fn master_key(&self) -> Option<[u8; 32]> {
        self.master_seal.key()
    }

    /// The current vault seal key, if any — for transferring an injected key
    /// (e.g. the m0007-minted vault) onto a facade built mid-session (see
    /// [`Seal::key`]). `None` on desktop/tests (passthrough) and while the
    /// app-launch lock holds it wiped.
    #[must_use]
    pub fn vault_key(&self) -> Option<[u8; 32]> {
        self.vault_seal.key()
    }

    /// Get the config directory used by this instance.
    #[must_use]
    pub fn config_dir(&self) -> &Path {
        &self.config_dir
    }

    fn identity_path(&self) -> PathBuf {
        self.config_dir.join("identity")
    }

    fn repo_config_path(&self) -> PathBuf {
        self.config_dir.join("repo.json")
    }

    /// Save the age identity to local storage.
    ///
    /// If `passphrase` is `Some`, the identity is encrypted with age scrypt
    /// before writing. If `None`, the identity is stored as plaintext.
    /// Uses atomic write (temp file + rename) to prevent corruption.
    ///
    /// The caller is responsible for zeroizing the identity bytes after this call.
    ///
    /// # Errors
    ///
    /// Returns an error if the config directory cannot be created, encryption
    /// fails, or the file cannot be written.
    pub async fn save_identity(
        &self,
        identity: &[u8],
        passphrase: Option<&str>,
    ) -> Result<(), Error> {
        fs::create_dir_all(&self.config_dir).await?;

        let inner = match passphrase {
            Some(pw) if !pw.is_empty() => crypto::encrypt_identity(pw, identity)?,
            _ => identity.to_vec(),
        };
        let sealed = self.vault_seal.seal("identity", &inner)?;

        save_atomic(&self.identity_path(), &sealed).await
    }

    /// Check if the stored identity file is passphrase-encrypted.
    ///
    /// Returns `false` if no identity file exists.
    pub async fn is_identity_encrypted(&self) -> bool {
        match self.load_identity().await {
            Ok(bytes) => classify_identity(&bytes) == IdentityType::AgeEncrypted,
            // A real read error (permission denied, corrupt file) is
            // indistinguishable from "no identity yet" here — log it so the
            // false negative leaves a trace instead of vanishing silently.
            Err(e) => {
                log::warn!("config: identity load failed, reporting not-encrypted: {e}");
                false
            }
        }
    }

    /// Load the age identity from local storage.
    ///
    /// The caller **must** zeroize the returned bytes after use.
    ///
    /// # Errors
    ///
    /// Returns an error if no identity has been configured or the file cannot
    /// be read.
    pub async fn load_identity(&self) -> Result<Vec<u8>, Error> {
        self.unseal_identity(&self.read_identity().await?)
    }

    pub(crate) async fn read_identity(&self) -> Result<Vec<u8>, Error> {
        let path = self.identity_path();
        if !path.exists() {
            return Err(Error::new(
                ErrorCode::NoIdentity,
                "No identity configured. Run setup first.",
            ));
        }
        Ok(fs::read(&path).await?)
    }

    pub(crate) fn unseal_identity(&self, raw: &[u8]) -> Result<Vec<u8>, Error> {
        self.vault_seal.unseal("identity", raw)
    }

    /// Delete the stored identity.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be removed.
    pub async fn delete_identity(&self) -> Result<(), Error> {
        let path = self.identity_path();
        if path.exists() {
            fs::remove_file(path).await?;
        }
        Ok(())
    }

    /// Path of the optional identity-passphrase slot used by the app-launch
    /// biometric gate's identity-auto-unlock opt-in (RFC 0028). When that opt-in
    /// is on, the identity passphrase is AEAD-sealed under the **vault key**
    /// here — so a successful app-unlock (which retrieves the vault key via one
    /// biometric prompt) can unlock the identity with NO second prompt. The
    /// vault key (biometric-gated when app-lock is on) gates this slot, so the
    /// passphrase is effectively behind the single app-unlock biometric.
    fn app_identity_pass_path(&self) -> PathBuf {
        self.config_dir.join("app_id_pass")
    }

    /// Seal `passphrase` under the **vault key** into the identity-pass slot.
    /// No-op-equivalent on desktop (the key is `None` ⇒ passthrough, so the
    /// slot stores plaintext — acceptable since desktop has no app-lock).
    ///
    /// The caller is responsible for zeroizing `passphrase` after this call.
    ///
    /// # Errors
    ///
    /// Returns an error if the config directory cannot be created, the AEAD
    /// seal fails, or the file cannot be written.
    pub async fn save_app_identity_pass(&self, passphrase: &[u8]) -> Result<(), Error> {
        fs::create_dir_all(&self.config_dir).await?;
        let sealed = self.vault_seal.seal("app_identity_pass", passphrase)?;
        save_atomic(&self.app_identity_pass_path(), &sealed).await
    }

    /// Load the sealed identity passphrase. The caller **must** zeroize the
    /// returned bytes after use. Returns [`ErrorCode::NoIdentity`] if the slot
    /// is absent (the opt-in was never enabled, or cleared).
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be read or the AEAD unseal fails
    /// (e.g. `SealKeyUnavailable` while the master key is wiped).
    pub async fn load_app_identity_pass(&self) -> Result<Vec<u8>, Error> {
        let path = self.app_identity_pass_path();
        if !path.exists() {
            return Err(Error::new(
                ErrorCode::NoIdentity,
                "No app identity passphrase stored",
            ));
        }
        let raw = fs::read(&path).await?;
        self.vault_seal.unseal("app_identity_pass", &raw)
    }

    /// Clear the identity-passphrase slot (best-effort). Used when the opt-in is
    /// disabled or self-healing a stale sealed passphrase.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be removed.
    pub async fn clear_app_identity_pass(&self) -> Result<(), Error> {
        let path = self.app_identity_pass_path();
        if path.exists() {
            fs::remove_file(path).await?;
        }
        Ok(())
    }

    /// Re-seal the vault-tier files (`identity` + `app_id_pass`) from the
    /// auth-free `master_seal` to the biometric `vault_seal` — the App-Lock
    /// **enable** (and m0007 upgrader) path. Both seals must be keyed:
    /// `master_seal` with the master (reads the identity where it lives today),
    /// `vault_seal` with the freshly-minted vault key (writes it). Each file is
    /// decrypted with `master_seal` and re-encrypted with `vault_seal` via an
    /// atomic write; the plaintext never touches disk.
    ///
    /// R064 crash-safe ordering: the caller creates the vault alias (so the vault
    /// key is recoverable) BEFORE invoking this, so a mid-rekey crash leaves the
    /// identity readable under the master — the resume check finishes the move.
    /// The per-file idempotency ([`rekey_seal_pair`]) makes resuming a partial
    /// master→vault move converge without error.
    ///
    /// # Errors
    ///
    /// Returns an error if a vault-tier file cannot be read, re-sealed by
    /// `vault_seal` (`SealKeyUnavailable` if the vault key is not loaded), or
    /// written. A file already under the vault is skipped (idempotent); a file
    /// under neither seal surfaces its `master_seal` error — see
    /// [`rekey_seal_pair`].
    pub async fn rekey_identity_to_vault(&self) -> Result<(), Error> {
        self.rekey_seal_pair(&self.master_seal, &self.vault_seal)
            .await
    }

    /// Re-seal the vault-tier files from the `vault_seal` back to the
    /// `master_seal` — the App-Lock **disable** path. `vault_seal` keyed with
    /// the biometric vault (reads), `master_seal` with the auth-free master
    /// (writes).
    ///
    /// # Errors
    ///
    /// Returns an error if a vault-tier file cannot be read, re-sealed by
    /// `master_seal`, or written. A file already under `master_seal` is skipped
    /// (idempotent); a file under neither seal surfaces its `vault_seal` error —
    /// see [`rekey_seal_pair`].
    pub async fn rekey_identity_to_master(&self) -> Result<(), Error> {
        self.rekey_seal_pair(&self.vault_seal, &self.master_seal)
            .await
    }

    /// Whether the `identity` file currently unseals under `master_seal` — the
    /// R064 crash-safety + m0007 idempotency probe. `true` ⇒ identity is still
    /// under the auth-free master (a half-finished enable/disable, or a
    /// pre-m0007 upgrader); `false` ⇒ it is under the vault (already migrated),
    /// the master key is not loaded, or the file is absent/unreadable. Never
    /// prompts and never errors — callers treat `false` as "not under master."
    ///
    /// # Security
    ///
    /// Materializes the age-identity **plaintext** into a transient `Vec<u8>`
    /// (via the always-keyed `master_seal`) — this is NOT a cheap metadata
    /// probe. Every caller today runs post-auth (`app_unlock`, `m0007`). The
    /// headless worker must NEVER call this: its `master_seal` is permanently
    /// keyed, so a worker call would read the identity headlessly and defeat the
    /// vault gate the master/vault split exists to enforce.
    pub async fn is_identity_under_master(&self) -> bool {
        let Ok(raw) = fs::read(self.identity_path()).await else {
            return false;
        };
        self.master_seal.unseal("identity", &raw).is_ok()
    }

    /// Whether an `identity` file exists on disk (regardless of which seal keys
    /// it). m0007 gates the legacy-alias delete on this: a vault key is only
    /// minted when identity exists, so deleting the legacy alias is safe only
    /// then — if identity is absent (e.g. a pre-upgrade `reset_config` cleared
    /// the file but left the keystore alias), the legacy alias must stay as the
    /// unlock fallback to avoid a session lockout.
    #[must_use]
    pub fn has_identity(&self) -> bool {
        self.identity_path().exists()
    }

    /// Read each vault-tier file via `from`, re-seal via `to`, write atomically.
    /// A missing file (e.g. `app_id_pass` when the auto-unlock opt-in is off) is
    /// skipped — nothing to re-seal.
    ///
    /// **Idempotent per file (R064 crash-safety):** if `from` cannot unseal a
    /// file it is retried under `to`; a file that already opens under `to` (a
    /// prior partial re-key finished it) is skipped, so a half-done master↔vault
    /// move self-finishes on re-run instead of aborting. A file that opens under
    /// neither seal surfaces its `from` error.
    async fn rekey_seal_pair(&self, from: &Seal, to: &Seal) -> Result<(), Error> {
        for (path, name) in [
            (self.identity_path(), "identity"),
            (self.app_identity_pass_path(), "app_identity_pass"),
        ] {
            let raw = match fs::read(&path).await {
                Ok(raw) => raw,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            };
            let plain = match from.unseal(name, &raw) {
                Ok(p) => p,
                // `from` can't open it — usually already under `to` (a partial
                // re-key finished this file). Confirm via `to`; if it opens,
                // skip so the whole call stays re-runnable. Under neither seal
                // ⇒ surface the original `from` error.
                Err(from_err) => match to.unseal(name, &raw) {
                    Ok(_) => continue,
                    Err(_) => return Err(from_err),
                },
            };
            let sealed = to.seal(name, &plain)?;
            save_atomic(&path, &sealed).await?;
        }
        Ok(())
    }

    /// Path of the sealed app-config slot — `app.json`. Pre-R074 this held only
    /// the behavior prefs (sealed under AAD `"app_behavior"`); R074's `m0008`
    /// collapses the plaintext `pref.json` into this same file as a single sealed
    /// merged config (AAD `"app_config"`). The slot is distinguished from the
    /// legacy behavior-only shape by AAD, not by path. Same file name as the
    /// legacy plaintext `app.json`. Deliberately NOT cleared by `clear_all` —
    /// app prefs survive `reset_config`.
    fn app_behavior_path(&self) -> PathBuf {
        self.config_dir.join("app.json")
    }

    /// Seal `bytes` (a serialized behavior config) under the master key into the
    /// app-behavior slot. Passthrough-plaintext on desktop (key `None`), matching
    /// the other sealed slots. The app shell serializes its `BehaviorConfig` and
    /// passes the bytes here; rustpass stays independent of that type.
    ///
    /// **History:** pre-R074 this was the only app-config slot; R074's `m0008`
    /// collapses the plaintext `pref.json` + this sealed behavior slot into a
    /// single sealed merged config written by [`save_app_config`](Self::save_app_config).
    /// The historical migrations (`m0005`/`m0006`) still write the behavior-only
    /// slot via this method for schema-<8 upgraders, so it stays.
    ///
    /// # Errors
    ///
    /// Returns an error if the config directory cannot be created, the AEAD seal
    /// fails (`SealKeyUnavailable` if the key was wiped mid-session), or the file
    /// cannot be written.
    pub async fn save_app_behavior(&self, bytes: &[u8]) -> Result<(), Error> {
        fs::create_dir_all(&self.config_dir).await?;
        let sealed = self.master_seal.seal("app_behavior", bytes)?;
        save_atomic(&self.app_behavior_path(), &sealed).await
    }

    /// Read + unseal the app-behavior slot. Returns [`ErrorCode::NoIdentity`] if
    /// the slot is absent (fresh install, or pre-split before `m0004` runs).
    ///
    /// Single AAD (`"app_behavior"`) — unlike [`Self::load_app_config`], there is
    /// no dual-AAD fallback here. During the R074 transition a caller that still
    /// reaches for this (the headless worker's old-world `reload_behavior` while
    /// `pref.json` exists) can hit `SealTampered` if `m0008` has already re-sealed
    /// `app.json` under `"app_config"` but not yet deleted `pref.json` (a crash
    /// window that persists until the next foreground launch finishes `m0008`).
    /// Callers soft-fail on `SealTampered`; the only observable effect is a
    /// read-only background pull under default `autosync` — accepted for the
    /// transition (low impact, narrow window).
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be read or the AEAD unseal fails
    /// (e.g. `SealKeyUnavailable` while the master key is wiped, or
    /// `SealTampered` on a corrupted/tampered file).
    pub async fn load_app_behavior(&self) -> Result<Vec<u8>, Error> {
        let path = self.app_behavior_path();
        if !path.exists() {
            return Err(Error::new(
                ErrorCode::NoIdentity,
                "No app behavior config stored",
            ));
        }
        let raw = fs::read(&path).await?;
        self.master_seal.unseal("app_behavior", &raw)
    }

    /// Seal `bytes` (a serialized **merged** app config — display + behavior) under
    /// the master key into the app-config slot, the R074 post-collapse single
    /// sealed home of all app prefs. Same on-disk path as the legacy behavior slot
    /// ([`app_behavior_path`](Self::app_behavior_path)); the slot is distinguished
    /// by AAD (`"app_config"` vs `"app_behavior"`), so a merged write does not
    /// collide with a behavior-only read. Passthrough-plaintext on desktop.
    ///
    /// # Errors
    ///
    /// Returns an error if the config directory cannot be created, the AEAD seal
    /// fails (`SealKeyUnavailable` if the key was wiped mid-session), or the file
    /// cannot be written.
    pub async fn save_app_config(&self, bytes: &[u8]) -> Result<(), Error> {
        fs::create_dir_all(&self.config_dir).await?;
        let sealed = self.master_seal.seal("app_config", bytes)?;
        save_atomic(&self.app_behavior_path(), &sealed).await
    }

    /// Read + unseal the merged app-config slot. Returns [`ErrorCode::NoIdentity`]
    /// if the slot is absent (fresh install).
    ///
    /// **Dual-AAD read (R074):** the merged config is sealed under `"app_config"`,
    /// but a file last written before the collapse — or mid-`m0008`, before the
    /// re-seal lands — still carries the legacy `"app_behavior"` tag. Try the new
    /// tag first; on a tag mismatch (`SealTampered`) fall back to the legacy tag,
    /// so the transition reads either shape. (On desktop/passthrough there is no
    /// real AEAD, so the first read always succeeds.) A genuinely tampered/corrupt
    /// file fails under both tags and surfaces the final `SealTampered`.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be read or the AEAD unseal fails.
    pub async fn load_app_config(&self) -> Result<Vec<u8>, Error> {
        let path = self.app_behavior_path();
        if !path.exists() {
            return Err(Error::new(ErrorCode::NoIdentity, "No app config stored"));
        }
        let raw = fs::read(&path).await?;
        match self.master_seal.unseal("app_config", &raw) {
            // A key-availability failure is not tag-related — surface it as-is so
            // the caller (e.g. a pre-unlock read) sees `SealKeyUnavailable`, not a
            // misleading fallback `SealTampered`.
            Ok(b) => Ok(b),
            Err(e) if e.code == "SEAL_KEY_UNAVAILABLE" => Err(e),
            // Wrong AAD (legacy `app_behavior` tag) ⇒ retry under the legacy tag.
            // (Any other error — e.g. a transient `StoreError`/poisoned lock — also
            // lands here and surfaces as the SECOND unseal's error code; callers
            // already treat a non-`NO_IDENTITY`/non-`SEAL_KEY_UNAVAILABLE` failure
            // as `Corrupt`/halt, so no error class is masked.)
            Err(_) => self.master_seal.unseal("app_behavior", &raw),
        }
    }

    /// Save repository configuration (URL + local path) for the age crypto
    /// backend.
    ///
    /// Convenience wrapper for the age/clone setup case; the GPG create path
    /// uses [`Self::save_repo_config_with_crypto`] with `BackendKind::Gpg`.
    ///
    /// # Errors
    ///
    /// Returns an error if the config directory cannot be created or the file
    /// cannot be written.
    pub async fn save_repo_config(
        &self,
        url: &str,
        auth: &GitAuth,
        local_path: &str,
    ) -> Result<(), Error> {
        self.save_repo_config_with_crypto(url, auth, local_path, crypto::BackendKind::Age)
            .await
    }

    /// Save repository configuration (URL + local path) with an explicit crypto
    /// backend kind. The single `GitAuth → RepoConfig fields` decomposition site
    /// (the reverse of `to_git_auth`, which resolves through `pick_auth`); the
    /// serialized shape stays flat `pat`/`ssh_key`/`ssh_passphrase`, so no
    /// on-disk migration. `username` is intentionally not persisted — see
    /// `GitAuth::from_ssh`. `crypto` is `BackendKind::Age` for the age/clone
    /// setup paths and `BackendKind::Gpg` for the GPG create path.
    ///
    /// # Errors
    ///
    /// Returns an error if the config directory cannot be created or the file
    /// cannot be written.
    pub async fn save_repo_config_with_crypto(
        &self,
        url: &str,
        auth: &GitAuth,
        local_path: &str,
        crypto: crypto::BackendKind,
    ) -> Result<(), Error> {
        // Decompose the in-memory auth into the persisted flat fields.
        let (pat, ssh_key, ssh_passphrase) = match auth {
            GitAuth::None => (None, None, None),
            GitAuth::Pat(token) => (Some(token.as_str()), None, None),
            GitAuth::Ssh {
                private_key,
                passphrase,
                ..
            } => (None, Some(private_key.as_str()), passphrase.as_deref()),
        };
        let config = RepoConfig {
            url: url.to_string(),
            pat: pat.map(String::from),
            ssh_key: ssh_key.map(String::from),
            ssh_passphrase: ssh_passphrase.map(String::from),
            local_path: local_path.to_string(),
            // Setup never pins the default — left `None` so an uncustomized
            // identity auto-tracks the shipped default across versions.
            commit_user_name: None,
            commit_user_email: None,
            // The identity-auto-unlock opt-in is off at setup; the user enables
            // it from Settings.
            unlock_identity_with_app: false,
            authenticity: AuthenticityConfig::default(),
            // Setup always configures the git built-in; an `ext:` backend is
            // chosen only by its own (0046) setup path via `save_repo_config_full`.
            backend: None,
            crypto,
        };
        // Delegate to the LOCKED full-write entry so setup writes serialize
        // against concurrent writers (a worker migration, another setup).
        self.save_repo_config_locked(&config).await
    }

    /// The single locked read-modify-write entry for `repo.json` (R097).
    ///
    /// Acquires the cross-process [`ConfigLock`], loads the CURRENT config
    /// inside the critical section (so the mutation applies to the latest
    /// committed state, never a stale pre-lock snapshot), runs `f`, and —
    /// only when `f` reports [`UpdateOutcome::Changed`] — saves. `Unchanged`
    /// returns without touching the file (debounce/idempotence preserved).
    /// If `f` errors, nothing is written and the lock is released with the
    /// error propagated.
    ///
    /// This is the ONLY public RMW path: every field-mutating writer must go
    /// through it, so interleaved writers can never drop each other's
    /// fields. Do not call it while already holding the lock
    /// (non-reentrant). The lock is held across the inner `.await`s — the
    /// critical section is one file read + AEAD seal + rename (microseconds),
    /// far under the 5 s acquire deadline.
    ///
    /// # Errors
    ///
    /// Propagates lock acquisition failure ([`ErrorCode::ConfigBusy`] past
    /// the deadline), load errors, `f`'s error as-is, and save errors.
    pub async fn update_repo_config<T>(
        &self,
        f: impl FnOnce(&mut RepoConfig) -> Result<UpdateOutcome<T>, Error>,
    ) -> Result<T, Error> {
        let _guard = ConfigLock::acquire(self.config_dir()).await?;
        let mut rc = self.load_repo_config().await?;
        match f(&mut rc)? {
            UpdateOutcome::Changed(out) => {
                self.save_repo_config_full(&rc).await?;
                Ok(out)
            }
            UpdateOutcome::Unchanged(out) => Ok(out),
        }
    }

    /// Public locked full write: replaces `repo.json` wholesale under the
    /// [`ConfigLock`]. Used by the setup paths (a fresh clone/create knows
    /// the whole config) and by integration tests seeding a config directly.
    ///
    /// # Errors
    ///
    /// Returns an error if the lock cannot be acquired, the config directory
    /// cannot be created, or the file cannot be written.
    pub async fn save_repo_config_locked(&self, config: &RepoConfig) -> Result<(), Error> {
        let _guard = ConfigLock::acquire(self.config_dir()).await?;
        self.save_repo_config_full(config).await
    }

    /// Persist a full [`RepoConfig`] atomically. **Caller must already hold
    /// the [`ConfigLock`]** — this is the lock-scoped sink behind
    /// [`update_repo_config`](Self::update_repo_config) and
    /// [`save_repo_config_locked`](Self::save_repo_config_locked); there is
    /// no unlocked public writer left.
    ///
    /// # Errors
    ///
    /// Returns an error if the config directory cannot be created or the file
    /// cannot be written.
    pub(crate) async fn save_repo_config_full(&self, config: &RepoConfig) -> Result<(), Error> {
        fs::create_dir_all(&self.config_dir).await?;
        let json = serde_json::to_string_pretty(config)?;
        let sealed = self.master_seal.seal("repo_config", json.as_bytes())?;
        save_atomic(&self.repo_config_path(), &sealed).await
    }

    /// Read + unseal `repo.json` and deserialize into `T`. The default view is
    /// [`RepoConfig`] (the slimmed repo-scoped shape); the config-scope migration
    /// reads the legacy shape via a `LegacyRepoConfig` view to recover fields the
    /// slimmed `RepoConfig` drops on deserialize (serde ignores unknown fields).
    ///
    /// # Errors
    ///
    /// Returns an error if no config exists, the file cannot be read, the AEAD
    /// unseal fails (key unavailable / tag mismatch), or the JSON is malformed.
    pub async fn load_repo_config_as<T: serde::de::DeserializeOwned>(&self) -> Result<T, Error> {
        let path = self.repo_config_path();
        if !path.exists() {
            return Err(Error::new(
                ErrorCode::NoRepo,
                "No repository configured. Run setup first.",
            ));
        }
        let raw = fs::read(&path).await?;
        let json = self.master_seal.unseal("repo_config", &raw)?;
        Ok(serde_json::from_slice(&json)?)
    }

    /// Load the repo-scoped config. Thin wrapper over
    /// [`load_repo_config_as`](Self::load_repo_config_as) for the common case.
    ///
    /// # Errors
    ///
    /// See [`load_repo_config_as`](Self::load_repo_config_as).
    pub async fn load_repo_config(&self) -> Result<RepoConfig, Error> {
        let mut cfg: RepoConfig = self.load_repo_config_as().await?;
        // #41 back-compat: normalize any lowercase GPG identity strings a user
        // persisted before the uppercase fix (trusted-key fingerprints + dismissed
        // GPG-issuer signer fingerprints). SSH fingerprints are left untouched.
        // TODO(#41, 1.0.0): remove once affected configs are re-saved uppercase.
        cfg.authenticity.normalize_gpg_identifiers();
        Ok(cfg)
    }

    /// Check if setup is complete (both identity and repo config exist).
    #[must_use]
    pub fn is_configured(&self) -> bool {
        self.identity_path().exists() && self.repo_config_path().exists()
    }

    /// Check if repo config exists (identity may or may not be present).
    #[must_use]
    pub fn repo_config_exists(&self) -> bool {
        self.repo_config_path().exists()
    }

    /// Clear all stored configuration.
    ///
    /// # Errors
    ///
    /// Returns an error if the files cannot be removed.
    pub async fn clear_all(&self) -> Result<(), Error> {
        // The repo.json deletion takes the ConfigLock so it cannot interleave
        // with a concurrent writer's rename (which would resurrect a file the
        // user just reset away). The other two files are single-writer slots.
        {
            let _guard = ConfigLock::acquire(self.config_dir()).await?;
            if self.repo_config_path().exists() {
                fs::remove_file(self.repo_config_path()).await?;
            }
        }
        if self.identity_path().exists() {
            fs::remove_file(self.identity_path()).await?;
        }
        // The sealed identity-passphrase slot is repo-scoped (paired with the
        // identity above), so a repo reset clears it too — leaving the at-rest
        // master key (app-scoped, Keystore) untouched.
        if self.app_identity_pass_path().exists() {
            fs::remove_file(self.app_identity_pass_path()).await?;
        }
        Ok(())
    }

    /// Migrate private files onto the current seal envelope.
    ///
    /// For each file: seal plaintext, and re-wrap any legacy-magic (`GPMATR1`)
    /// envelope as `GPMSEL1`. No-op when no master key is configured (desktop /
    /// tests), for current-magic envelopes, and for missing files. Each change
    /// is verified by roundtrip then committed atomically, so a crash leaves the
    /// prior bytes intact. Routes each file to its seal (R064): `repo_config`
    /// → `master_seal`; `identity` + the optional identity-auto-unlock passphrase
    /// slot (file `app_id_pass`, AAD `app_identity_pass`) → `vault_seal`. While
    /// the two seals are bridged to the same key this is transparent; once they
    /// split, a vault-key arrival must re-run any soft-skipped legacy re-wrap.
    ///
    /// When the master key is absent (App Lock deferred at cold start), legacy
    /// re-wraps soft-skip rather than error — see [`wrap_if_needed`].
    ///
    /// # Errors
    ///
    /// Returns an error if a file cannot be read, sealed/unsealed, or written.
    pub async fn migrate_seal(&self) -> Result<(), Error> {
        // Startup hook: sweep orphaned save_atomic temps (a crashed writer's
        // leftovers) — runs before anything might mistake them for live files.
        sweep_tmp_files(&self.config_dir);
        // The repo_config wrap runs under the ConfigLock — an envelope rewrite
        // is still a read→seal(stale bytes)→rename that could clobber a
        // concurrent content writer (R097). The vault-tier files are not
        // repo.json; single-writer slots, no config lock.
        {
            let _guard = ConfigLock::acquire(self.config_dir()).await?;
            self.wrap_if_needed(&self.master_seal, &self.repo_config_path(), "repo_config")
                .await?;
        }
        self.wrap_if_needed(&self.vault_seal, &self.identity_path(), "identity")
            .await?;
        self.wrap_if_needed(
            &self.vault_seal,
            &self.app_identity_pass_path(),
            "app_identity_pass",
        )
        .await?;
        Ok(())
    }

    /// Repo-only variant of [`migrate_seal`] for the headless background worker
    /// (R064): wraps ONLY `repo_config` under `master_seal`, skipping the
    /// vault-tier files (`identity`, `app_id_pass`). The worker is pull-only —
    /// it never decrypts the identity — so it must not touch vault-tier files
    /// (sealed under the distinct vault key it does not hold), and doing so
    /// would surface `SealKeyUnavailable`/`SealTampered` from [`wrap_if_needed`]
    /// when the vault key is absent. See [`Store::migrate_repo_seal`].
    ///
    /// # Errors
    ///
    /// Returns an error if `repo_config` cannot be read, sealed/unsealed, or
    /// written.
    pub async fn migrate_repo_seal(&self) -> Result<(), Error> {
        // Same ConfigLock discipline as migrate_seal's repo_config wrap.
        let _guard = ConfigLock::acquire(self.config_dir()).await?;
        self.wrap_if_needed(&self.master_seal, &self.repo_config_path(), "repo_config")
            .await
    }

    /// One-time content migration: make `repo.json`'s `crypto` field explicit.
    ///
    /// A legacy `repo.json` (written when `crypto` was `Option<String>` and age
    /// stores omitted it) has no `crypto` key. The `BackendKind` deserializer
    /// already loads such a record as `Age`, but the on-disk file stays absent —
    /// and a read-only user (the primary `copy_password` persona) never triggers
    /// a config re-persist that would write it. This rewrites the field to
    /// explicit `"age"` once, so every store's on-disk representation is honest
    /// regardless of usage pattern.
    ///
    /// This is a *content* read-modify-write, so it runs INSIDE the
    /// [`ConfigLock`] like every other repo.json writer (R097): the probe read
    /// and the rewrite are one critical section, and a concurrent writer
    /// (foreground command or headless worker) either finishes before the
    /// probe or waits until the rewrite lands — no lost update either way.
    /// The `repo_lock` the caller additionally holds serializes the two
    /// migration paths (foreground vs headless worker) against each other;
    /// lock order is `repo_lock` → `config_lock`.
    ///
    /// Detection uses a [`serde_json::Value`] presence-probe (the only way to
    /// tell an absent key from an explicit `null`): absent → migrate; an
    /// explicit `null` (corruption) or any present value → no-op, so a `null`
    /// is left for the strict typed load to error rather than silently
    /// normalized. The rewrite mutates the [`serde_json::Value`] in place (adding
    /// the `crypto` key) rather than round-tripping through [`RepoConfig`]: that
    /// preserves any unknown/forward-compat fields a newer gpm may have written
    /// and is robust to a legacy JSON missing other fields. Re-serialized +
    /// re-sealed under AAD `repo_config` (cosmetic key reordering in a sealed
    /// file no one reads raw). Idempotent (write-once); soft-skips `NO_REPO` /
    /// `SEAL_KEY_UNAVAILABLE` (App Lock), mirroring `wrap_if_needed`.
    ///
    /// # Errors
    ///
    /// Soft-skips (`Ok`) on `NO_REPO` / `SEAL_KEY_UNAVAILABLE`; otherwise
    /// propagates lock/load/save errors.
    pub async fn normalize_repo_config_crypto(&self) -> Result<(), Error> {
        let _guard = ConfigLock::acquire(self.config_dir()).await?;
        let mut probe: serde_json::Value = match self.load_repo_config_as().await {
            Ok(v) => v,
            Err(e) if e.code == "NO_REPO" || e.code == "SEAL_KEY_UNAVAILABLE" => return Ok(()),
            Err(e) => return Err(e),
        };
        // Only an absent `crypto` key (legacy age store) is migrated. A non-object
        // (malformed repo.json), an explicit null (corruption — left for the
        // strict typed load to error), or any present value ("age"/"gpg") is a
        // no-op. Mutate the parsed object in place (preserves any unknown
        // forward-compat fields), then re-serialize + re-seal under AAD repo_config.
        let Some(obj) = probe.as_object_mut() else {
            return Ok(());
        };
        if obj.contains_key("crypto") {
            return Ok(());
        }
        obj.insert(
            "crypto".to_string(),
            serde_json::Value::String("age".to_string()),
        );
        let json = serde_json::to_string_pretty(&probe)?;
        let sealed = self.master_seal.seal("repo_config", json.as_bytes())?;
        save_atomic(&self.repo_config_path(), &sealed).await?;
        Ok(())
    }

    /// If `path` holds plaintext, seal it; if it holds a legacy-magic envelope,
    /// re-wrap it under the current magic. No-op for current-magic envelopes and
    /// missing files.
    ///
    /// A legacy re-wrap whose master key is absent (App Lock deferred at cold
    /// start) **soft-skips** — returns `Ok(())` with the file untouched — so the
    /// startup migrate stays a clean no-op under App Lock; conversion then runs
    /// via the one-shot post-unlock migrate in `applock::app_unlock`. A tampered
    /// envelope (wrong key) still propagates as [`ErrorCode::SealTampered`].
    async fn wrap_if_needed(&self, seal: &Seal, path: &Path, name: &str) -> Result<(), Error> {
        if !path.exists() {
            return Ok(());
        }
        let raw = fs::read(path).await?;
        if crate::seal::is_envelope(&raw) {
            // TODO: v1.0.x — remove this legacy re-wrap branch with LEGACY_MAGIC.
            if crate::seal::is_legacy_envelope(&raw) {
                // Soft-skip SealKeyUnavailable: key absent = App Lock deferred
                // at cold start, expected, not an error. Tampered propagates.
                let plain = match seal.unseal(name, &raw) {
                    Ok(p) => p,
                    Err(e) if e.code == "SEAL_KEY_UNAVAILABLE" => return Ok(()),
                    Err(e) => return Err(e),
                };
                let resealed = seal.seal(name, &plain)?;
                // Verify the roundtrip before committing, so a broken re-wrap
                // never overwrites a readable envelope.
                if seal.unseal(name, &resealed)? != plain {
                    return Err(Error::new(
                        ErrorCode::StoreError,
                        "seal migration roundtrip check failed",
                    ));
                }
                save_atomic(path, &resealed).await?;
            }
            return Ok(());
        }
        let sealed = seal.seal(name, &raw)?;
        // Verify the roundtrip before committing, so a broken seal never
        // overwrites readable plaintext.
        if seal.unseal(name, &sealed)? != raw {
            return Err(Error::new(
                ErrorCode::StoreError,
                "seal migration roundtrip check failed",
            ));
        }
        save_atomic(path, &sealed).await
    }
}

/// Skip-helper for the default-`false` bool flags on [`RepoConfig`]: keeps
/// `repo.json` free of those keys when the flag was never toggled, so an older
/// config (written before the field existed) is byte-identical to a fresh one.
/// Takes `&bool` (not by value) because serde's `skip_serializing_if` requires a
/// `fn(&T) -> bool`.
#[must_use]
#[allow(clippy::trivially_copy_pass_by_ref)] // serde skip_serializing_if needs &T
fn is_false(b: &bool) -> bool {
    !*b
}

/// Whether a [`Config::update_repo_config`] mutation made a change that must
/// be persisted, or the config is already in the desired state (no write).
/// Writers with an idempotent no-op path (a duplicate trusted key, an
/// unchanged crypto kind) report [`Self::Unchanged`] so the file is not
/// rewritten.
#[derive(Debug)]
pub enum UpdateOutcome<T> {
    /// Persist the mutated config after the closure returns.
    Changed(T),
    /// Skip the write entirely; the closure saw nothing to do.
    Unchanged(T),
}

/// Repository configuration persisted to disk.
#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct RepoConfig {
    /// Remote repository URL.
    pub url: String,
    /// Optional personal access token for HTTPS authentication.
    pub pat: Option<String>,
    /// Optional SSH private key for SSH authentication.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub ssh_key: Option<String>,
    /// Optional passphrase for encrypted SSH key.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub ssh_passphrase: Option<String>,
    /// Local filesystem path where the repo is cloned.
    pub local_path: String,
    /// Optional git commit author name; `None` uses the app default.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub commit_user_name: Option<String>,
    /// Optional git commit author email; `None` uses the app default.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub commit_user_email: Option<String>,
    /// Whether a successful app-unlock should also unlock the identity session
    /// (no separate identity prompt on the next copy/show). Independent of the
    /// auto-lock timing presets and only meaningful when the app-launch biometric
    /// gate is enabled; defaults off. Read after the app-unlock injects the master key.
    #[serde(default, skip_serializing_if = "is_false")]
    pub unlock_identity_with_app: bool,
    /// Repository authenticity config (verification mode + trusted signing
    /// keys + ignored issues). Skipped from serialization when default so
    /// users who never enable authenticity see no change to `repo.json`'s
    /// shape.
    #[serde(default, skip_serializing_if = "AuthenticityConfig::is_default")]
    pub authenticity: AuthenticityConfig,
    /// Which storage backend this store uses. `None` (the default) means the
    /// built-in git backend; `"ext:<name>"` selects an extension backend the
    /// app registered at startup. Lives in sealed `repo.json`, so it is
    /// unreadable until app unlock — resolved post-unlock, not at `Store::new`.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub backend: Option<String>,
    /// Which crypto backend this store uses (`Age` or `Gpg`). Always serialized
    /// — the on-disk migration (`normalize_repo_config_crypto`) makes the field
    /// explicit for every store, including read-only ones that never re-save
    /// config (the primary `copy_password` persona). A legacy `repo.json`
    /// lacking the field still deserializes to `Age` via `BackendKind::default()`
    /// (forward-defensive insurance — see the `TODO(1.0)` below). Lives in sealed
    /// `repo.json`, unreadable until app unlock — resolved post-unlock, not at
    /// `Store::new`. (No `ext:` crypto namespace: both backends are
    /// rustpass-internal pure-Rust, so selection is a typed match, not a
    /// registry lookup.)
    // TODO(1.0): once normalize_repo_config_crypto has shipped broadly, consider
    // dropping the serde(default) absent→Age tolerance.
    #[serde(default)]
    pub crypto: crypto::BackendKind,
}

/// Redacts credential fields and sanitizes `url` — a pasted remote may embed
/// credentials (`https://user:pat@host/...`), and the derived `Debug` would
/// print `pat`/`ssh_key`/`ssh_passphrase` plus that credentialed URL verbatim.
/// Mirrors `rustpass::Secret`. Serde (`Serialize`/`Deserialize`) is unaffected —
/// only `Debug` changes.
impl fmt::Debug for RepoConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RepoConfig")
            .field("url", &redact_url(&self.url))
            .field("pat", &self.pat.as_ref().map(|_| "[REDACTED]"))
            .field("ssh_key", &self.ssh_key.as_ref().map(|_| "[REDACTED]"))
            .field(
                "ssh_passphrase",
                &self.ssh_passphrase.as_ref().map(|_| "[REDACTED]"),
            )
            .field("local_path", &self.local_path)
            .field("commit_user_name", &self.commit_user_name)
            .field("commit_user_email", &self.commit_user_email)
            .field("unlock_identity_with_app", &self.unlock_identity_with_app)
            .field("authenticity", &self.authenticity)
            .field("backend", &self.backend)
            .field("crypto", &self.crypto)
            .finish()
    }
}

/// A safe-to-export redacted projection of [`RepoConfig`] for the diagnostics
/// bundle. Credentials are reduced to their *presence* (`"[REDACTED]"`); the URL
/// is stripped of userinfo via [`redact_url`]; everything else (commit identity,
/// authenticity config, backend choices, local path) ships verbatim — public key
/// material is public, and the user is exporting their own config. Serialized as
/// JSON (cleaner for support than the `Debug` impl, which stays for logging).
#[derive(Debug, Clone, serde::Serialize)]
pub struct RedactedRepoConfig {
    /// Remote URL with any `user:pass@` userinfo stripped ([`redact_url`]).
    pub url: String,
    /// `"[REDACTED]"` when a PAT is configured, omitted when absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pat: Option<&'static str>,
    /// `"[REDACTED]"` when an SSH key is configured, omitted when absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ssh_key: Option<&'static str>,
    /// `"[REDACTED]"` when an SSH passphrase is configured, omitted when absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ssh_passphrase: Option<&'static str>,
    /// Local filesystem path of the cloned repo.
    pub local_path: String,
    /// Optional git commit author name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit_user_name: Option<String>,
    /// Optional git commit author email.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit_user_email: Option<String>,
    /// Whether app-unlock also unlocks the identity session.
    pub unlock_identity_with_app: bool,
    /// Authenticity config (mode + trusted public keys). Public key material;
    /// shipped verbatim.
    pub authenticity: AuthenticityConfig,
    /// Storage backend selection (`None` = built-in git).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    /// Crypto backend selection (`"age"` / `"gpg"`), always present.
    pub crypto: crypto::BackendKind,
}

/// Strip any `user:pass@` userinfo from a URL so a credentialed remote cannot
/// leak through `Debug`. Keeps scheme + host + port + path/query for diagnostics.
/// A non-URL string (no `://`) is returned unchanged.
///
/// `pub` so the app layer can sanitize a pasted remote before logging it
/// (a setup URL may embed a PAT).
// TODO: SCP-style ssh syntax (`user:pass@host:path`, no `://`) is returned
// unchanged — gpm's SSH remotes authenticate via key, not an embedded password,
// so this is near-zero likelihood, but extend here if embedded-password SCP
// remotes ever appear.
#[must_use]
pub fn redact_url(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    // The authority ends at the first path/query/fragment delimiter.
    let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(auth_end);
    // `user:pass@host[:port]` → keep only the host[:port] after the last `@`.
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    format!("{scheme}://{host}{tail}")
}

impl RepoConfig {
    /// Build a [`GitAuth`](crate::storage::GitAuth) from stored credentials.
    ///
    /// Delegates to [`pick_auth`](crate::storage::pick_auth): SSH key takes
    /// priority if both PAT and SSH key are present.
    #[must_use]
    pub fn to_git_auth(&self) -> GitAuth {
        pick_auth(
            self.pat.as_deref(),
            self.ssh_key.as_deref(),
            self.ssh_passphrase.as_deref(),
        )
    }

    /// Build a [`RedactedRepoConfig`] safe to ship in a diagnostics export:
    /// credentials reduced to presence (`"[REDACTED]"`), URL userinfo stripped via
    /// [`redact_url`], non-secret fields verbatim. See [`RedactedRepoConfig`].
    #[must_use]
    pub fn redacted(&self) -> RedactedRepoConfig {
        RedactedRepoConfig {
            url: redact_url(&self.url),
            pat: self.pat.as_ref().map(|_| "[REDACTED]"),
            ssh_key: self.ssh_key.as_ref().map(|_| "[REDACTED]"),
            ssh_passphrase: self.ssh_passphrase.as_ref().map(|_| "[REDACTED]"),
            local_path: self.local_path.clone(),
            commit_user_name: self.commit_user_name.clone(),
            commit_user_email: self.commit_user_email.clone(),
            unlock_identity_with_app: self.unlock_identity_with_app,
            authenticity: self.authenticity.clone(),
            backend: self.backend.clone(),
            crypto: self.crypto,
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::Mutex;

    /// R064 rekey: identity + `app_id_pass` round-trip master↔vault. Both files
    /// move seal-to-seal without the plaintext touching disk, and load cleanly
    /// under the destination seal. Mirrors enable (master→vault) then disable
    /// (vault→master); the keys differ, so a no-op (un-rekeyed) load would fail.
    #[tokio::test]
    async fn rekey_identity_round_trips_master_vault() {
        let dir = tempfile::tempdir().unwrap();
        let master = crate::seal::generate_master_key().unwrap();
        let vault = crate::seal::generate_master_key().unwrap();
        assert_ne!(master, vault, "test keys must differ");

        let cfg = Config::new(dir.path().to_path_buf(), Some(master));
        // Config::new bridges vault_seal = master_seal, so identity is "under the
        // master" pre-enable (vault_seal currently holds the master).
        cfg.save_identity(b"the-identity", None).await.unwrap();
        cfg.save_app_identity_pass(b"the-passphrase").await.unwrap();

        // Enable: switch vault_seal to a distinct vault key, rekey master→vault.
        cfg.set_vault_key(Some(vault));
        cfg.rekey_identity_to_vault().await.unwrap();
        assert_eq!(cfg.load_identity().await.unwrap(), b"the-identity");
        assert_eq!(
            cfg.load_app_identity_pass().await.unwrap(),
            b"the-passphrase"
        );

        // Disable: rekey vault→master, collapse vault_seal back to master.
        cfg.rekey_identity_to_master().await.unwrap();
        cfg.set_vault_key(Some(master));
        assert_eq!(cfg.load_identity().await.unwrap(), b"the-identity");
    }

    /// Regression (R064 review): a crash mid-disable leaves `identity` under
    /// the master but `app_id_pass` under the vault. The `app_unlock` resume
    /// re-runs `rekey_identity_to_vault` on that mixed state. Pre-fix the call
    /// errored (`SealTampered` on `app_id_pass`, already under the vault) and
    /// bricked that unlock attempt; post-fix the idempotent per-file re-key
    /// skips the already-migrated `app_id_pass` and finishes `identity`,
    /// converging without error.
    #[tokio::test]
    async fn rekey_identity_to_vault_converges_on_partial_state() {
        let dir = tempfile::tempdir().unwrap();
        let master = crate::seal::generate_master_key().unwrap();
        let vault = crate::seal::generate_master_key().unwrap();
        assert_ne!(master, vault, "test keys must differ");

        let cfg = Config::new(dir.path().to_path_buf(), Some(master));
        cfg.save_identity(b"the-identity", None).await.unwrap();
        cfg.save_app_identity_pass(b"the-passphrase").await.unwrap();

        // A completed enable: both vault-tier files under the vault key.
        cfg.set_vault_key(Some(vault));
        cfg.rekey_identity_to_vault().await.unwrap();

        // Crash mid-disable: `identity` moved back to master, `app_id_pass`
        // stranded under the vault. (rekey_identity_to_master moves identity
        // first; fake the crash by re-planting only identity under master.)
        let cfg_master = Config::new(dir.path().to_path_buf(), Some(master));
        cfg_master
            .save_identity(b"the-identity", None)
            .await
            .unwrap();

        // Resume re-runs master→vault. Pre-fix: Err on app_id_pass; post-fix:
        // identity re-keyed to vault, app_id_pass skipped (already there).
        cfg.rekey_identity_to_vault()
            .await
            .expect("idempotent re-key must converge on a partial state");

        // Both under the vault, readable via the vault key.
        assert_eq!(cfg.load_identity().await.unwrap(), b"the-identity");
        assert_eq!(
            cfg.load_app_identity_pass().await.unwrap(),
            b"the-passphrase"
        );
    }

    /// `migrate_repo_seal` (the headless worker's repo-only migration) must
    /// skip the vault-tier files. Identity sits PLAINTEXT on disk and `vault_seal`
    /// is wiped (the pull-only worker posture: it holds only the auth-free
    /// master). A full `migrate_seal` would try to wrap that plaintext via the
    /// wiped `vault_seal` ⇒ `SEAL_KEY_UNAVAILABLE`; the repo-only variant must
    /// touch only `repo_config`, leaving identity untouched and error-free.
    #[tokio::test]
    async fn migrate_repo_seal_skips_vault_tier_files() {
        let dir = tempfile::tempdir().unwrap();
        let master = crate::seal::generate_master_key().unwrap();
        let cfg = Config::new(dir.path().to_path_buf(), Some(master));
        std::fs::write(cfg.identity_path(), b"plaintext-identity").unwrap();
        cfg.set_vault_key(None); // pull-only worker: no vault key in memory

        cfg.migrate_repo_seal()
            .await
            .expect("repo-only migrate skips vault-tier files");

        assert_eq!(
            std::fs::read(cfg.identity_path()).unwrap(),
            b"plaintext-identity",
            "identity untouched by repo-only migrate",
        );
    }

    /// Pins `is_identity_under_master`'s bool in each residence — the input the
    /// m0007 mint-gate reads. identity under master ⇒ true (mint runs); under a
    /// distinct vault ⇒ false (mint skipped, existing vault preserved).
    #[tokio::test]
    async fn is_identity_under_master_reflects_seal_residence() {
        let dir = tempfile::tempdir().unwrap();
        let master = crate::seal::generate_master_key().unwrap();
        let vault = crate::seal::generate_master_key().unwrap();
        assert_ne!(master, vault);
        let cfg = Config::new(dir.path().to_path_buf(), Some(master));
        // identity under master (the bridge) ⇒ true.
        cfg.save_identity(b"id", None).await.unwrap();
        assert!(cfg.is_identity_under_master().await);
        // moved under the distinct vault ⇒ false.
        cfg.set_vault_key(Some(vault));
        cfg.rekey_identity_to_vault().await.unwrap();
        assert!(!cfg.is_identity_under_master().await);
        // moved back to master (vault_seal=vault reads, master_seal=master writes) ⇒ true.
        cfg.rekey_identity_to_master().await.unwrap();
        cfg.set_vault_key(Some(master));
        assert!(cfg.is_identity_under_master().await);
    }

    #[test]
    fn debug_redacts_credentials_and_url() {
        let cfg = RepoConfig {
            url: "https://alice:hunter2@git.example.com/org/repo.git".to_string(),
            pat: Some("ghp_TOKEN".to_string()),
            ssh_key: Some("-----BEGIN OPENSSH PRIVATE KEY-----".to_string()),
            ssh_passphrase: Some("ssh-pass".to_string()),
            local_path: "/tmp/repo".to_string(),
            ..Default::default()
        };
        let out = format!("{cfg:?}");
        // Credential fields are redacted.
        assert!(
            out.contains("[REDACTED]"),
            "pat/ssh fields should redact: {out}"
        );
        assert!(!out.contains("ghp_TOKEN"), "PAT leaked into Debug: {out}");
        assert!(
            !out.contains("BEGIN OPENSSH PRIVATE KEY"),
            "ssh key leaked into Debug: {out}"
        );
        assert!(!out.contains("ssh-pass"), "ssh passphrase leaked: {out}");
        // The credentialed URL's userinfo is stripped; host/path kept.
        assert!(!out.contains("alice"), "url userinfo leaked: {out}");
        assert!(!out.contains("hunter2"), "url password leaked: {out}");
        assert!(
            out.contains("git.example.com/org/repo.git"),
            "url host/path should remain for diagnostics: {out}"
        );
        // Serialize still carries the plaintext credentials across IPC (mirrors
        // identity.rs's serialize-transparent assertions — only Debug changed).
        let json = serde_json::to_string(&cfg).expect("serializes");
        assert!(
            json.contains("ghp_TOKEN"),
            "Serialize must carry PAT: {json}"
        );
        assert!(
            json.contains("BEGIN OPENSSH PRIVATE KEY"),
            "Serialize must carry ssh key: {json}"
        );
        assert!(
            json.contains("alice:hunter2"),
            "Serialize must carry the credentialed URL verbatim: {json}"
        );
    }

    #[test]
    fn redacted_json_redacts_credentials_and_url() {
        let cfg = RepoConfig {
            url: "https://alice:hunter2@git.example.com/org/repo.git".to_string(),
            pat: Some("ghp_TOKEN".to_string()),
            ssh_key: Some("-----BEGIN OPENSSH PRIVATE KEY-----".to_string()),
            ssh_passphrase: Some("ssh-pass".to_string()),
            local_path: "/tmp/repo".to_string(),
            commit_user_email: Some("dev@example.com".to_string()),
            ..Default::default()
        };
        let json = serde_json::to_string(&cfg.redacted()).expect("redacted serializes");
        // Credentials are reduced to presence, never the value.
        assert!(
            json.contains("[REDACTED]"),
            "presence marker missing: {json}"
        );
        assert!(
            !json.contains("ghp_TOKEN"),
            "PAT leaked into redacted JSON: {json}"
        );
        assert!(
            !json.contains("BEGIN OPENSSH PRIVATE KEY"),
            "ssh key leaked into redacted JSON: {json}"
        );
        assert!(
            !json.contains("ssh-pass"),
            "ssh passphrase leaked into redacted JSON: {json}"
        );
        // URL userinfo stripped; host/path kept.
        assert!(!json.contains("alice"), "url userinfo leaked: {json}");
        assert!(!json.contains("hunter2"), "url password leaked: {json}");
        assert!(
            json.contains("git.example.com/org/repo.git"),
            "url host/path should remain: {json}"
        );
        // Non-secret fields DO ship (this is the user's own, deliberately exported).
        assert!(
            json.contains("dev@example.com"),
            "commit email should ship (non-secret): {json}"
        );
    }

    #[test]
    fn redacted_json_omits_absent_credentials() {
        // No credentials configured: the credential keys are absent from the JSON.
        let cfg = RepoConfig {
            url: "https://git.example.com/org/repo.git".to_string(),
            ..Default::default()
        };
        let json = serde_json::to_string(&cfg.redacted()).expect("redacted serializes");
        // Quote the key names: a bare "pat" substring would match "local_path".
        assert!(
            !json.contains("\"pat\""),
            "absent PAT key should be omitted: {json}"
        );
        assert!(
            !json.contains("\"ssh_key\""),
            "absent ssh_key should be omitted: {json}"
        );
        assert!(
            !json.contains("[REDACTED]"),
            "no credential present => no redaction marker: {json}"
        );
    }

    #[test]
    fn redact_url_strips_userinfo_only() {
        // Credentialed → host/path kept, userinfo gone.
        assert_eq!(
            redact_url("https://u:p@host/repo.git"),
            "https://host/repo.git"
        );
        // Port preserved.
        assert_eq!(
            redact_url("ssh://git:pass@host:22/path"),
            "ssh://host:22/path"
        );
        // No userinfo → unchanged.
        assert_eq!(redact_url("https://host/repo.git"), "https://host/repo.git");
        // No scheme → unchanged.
        assert_eq!(redact_url("just-a-path"), "just-a-path");
    }

    /// `setup::clone_repo`'s failure path logs `redact_url(&err.to_string())`,
    /// and a git2 error message may echo the pasted remote. A credentialed URL
    /// embedded in surrounding error text must still be scrubbed (and the rest
    /// of the message preserved) so the credential never reaches the log.
    #[test]
    fn redact_url_scrubs_credentials_embedded_in_string() {
        let token = "ghp_logguardSECRET";
        let msg = format!("invalid url: https://alice:{token}@example.com/o/r.git");
        let redacted = redact_url(&msg);
        assert!(!redacted.contains(token), "token leaked: {redacted}");
        assert!(
            redacted.contains("example.com/o/r.git"),
            "host/path dropped: {redacted}"
        );
        assert!(
            redacted.contains("invalid url:"),
            "prefix dropped: {redacted}"
        );
    }

    /// Runtime guard for the "never log a secret" invariant: the
    /// setup clone path logs `redact_url(&repo_url)`, so a credentialed URL
    /// must arrive redacted. This drives the exact log shape `setup::clone_repo`
    /// emits and asserts the embedded token never reaches the persisted line.
    #[test]
    fn redacted_url_log_line_omits_credentials() {
        static CAPTURED: Mutex<Vec<String>> = Mutex::new(Vec::new());
        struct Capture;
        impl log::Log for Capture {
            fn enabled(&self, _: &log::Metadata) -> bool {
                true
            }
            fn log(&self, r: &log::Record) {
                if let Ok(mut v) = CAPTURED.lock() {
                    v.push(format!("{}", r.args()));
                }
            }
            fn flush(&self) {}
        }
        static LOGGER: Capture = Capture;
        // The `log` facade is inert without a logger; install ours (ignore the
        // error if another test already installed one this process).
        let _ = log::set_logger(&LOGGER);
        log::set_max_level(log::LevelFilter::Trace);

        let token = "ghp_logguard_SECRETVALUE";
        let url = format!("https://alice:{token}@example.com/o/r.git");
        log::info!("setup: clone {}", redact_url(&url));

        let lines = CAPTURED.lock().expect("capture lock");
        let mine: Vec<&String> = lines
            .iter()
            .filter(|l| l.contains("setup: clone"))
            .collect();
        assert!(!mine.is_empty(), "captured no setup: clone line");
        for l in &mine {
            assert!(!l.contains(token), "token leaked into log line: {l}");
            assert!(
                l.contains("example.com"),
                "host/path dropped from log line: {l}"
            );
        }
    }

    fn create_config() -> (Config, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::new(dir.path().to_path_buf(), None);
        (config, dir)
    }

    #[tokio::test]
    async fn save_load_identity_roundtrip() {
        let (config, _dir) = create_config();
        let identity = b"AGE-SECRET-KEY-1TEST1234567890";

        config.save_identity(identity, None).await.unwrap();
        let loaded = config.load_identity().await.unwrap();

        assert_eq!(loaded, identity);
    }

    #[tokio::test]
    async fn save_load_encrypted_identity_roundtrip() {
        let _crypto = crate::test_crypto_gate::crypto_permit().await;
        let (config, _dir) = create_config();
        let identity = b"AGE-SECRET-KEY-1TEST1234567890";

        config
            .save_identity(identity, Some("test-passphrase"))
            .await
            .unwrap();

        assert!(
            config.is_identity_encrypted().await,
            "identity should be encrypted"
        );

        let loaded = config.load_identity().await.unwrap();
        assert!(loaded.starts_with(b"-----BEGIN AGE ENCRYPTED FILE-----"));

        let decrypted = crypto::decrypt_identity("test-passphrase", &loaded).unwrap();
        assert_eq!(decrypted, identity);
    }

    #[tokio::test]
    async fn save_identity_empty_passphrase_stores_plaintext() {
        let (config, _dir) = create_config();
        let identity = b"AGE-SECRET-KEY-1TEST1234567890";

        config.save_identity(identity, Some("")).await.unwrap();
        assert!(
            !config.is_identity_encrypted().await,
            "empty passphrase should store plaintext"
        );

        let loaded = config.load_identity().await.unwrap();
        assert_eq!(loaded, identity);
    }

    #[tokio::test]
    async fn is_identity_encrypted_false_when_no_identity() {
        let (config, _dir) = create_config();
        assert!(!config.is_identity_encrypted().await);
    }

    #[tokio::test]
    async fn load_identity_missing() {
        let (config, _dir) = create_config();

        let err = config.load_identity().await.unwrap_err();
        assert_eq!(err.code, "NO_IDENTITY");
    }

    #[tokio::test]
    async fn delete_identity_removes_file() {
        let (config, _dir) = create_config();

        config.save_identity(b"test-identity", None).await.unwrap();
        assert!(config.identity_path().exists());

        config.delete_identity().await.unwrap();
        assert!(!config.identity_path().exists());

        let err = config.load_identity().await.unwrap_err();
        assert_eq!(err.code, "NO_IDENTITY");
    }

    #[tokio::test]
    async fn save_load_repo_config_roundtrip() {
        let (config, _dir) = create_config();

        config
            .save_repo_config(
                "https://example.com/repo.git",
                &GitAuth::from_pat("pat-token"),
                "/local/repo",
            )
            .await
            .unwrap();

        let cfg = config.load_repo_config().await.unwrap();
        assert_eq!(cfg.url, "https://example.com/repo.git");
        assert_eq!(cfg.pat, Some(String::from("pat-token")));
        assert_eq!(cfg.local_path, "/local/repo");
    }

    #[tokio::test]
    async fn repo_config_with_pat() {
        let (config, _dir) = create_config();

        config
            .save_repo_config(
                "https://example.com/repo.git",
                &GitAuth::from_pat("my-secret-pat"),
                "/local/path",
            )
            .await
            .unwrap();

        let cfg = config.load_repo_config().await.unwrap();
        assert_eq!(cfg.pat, Some(String::from("my-secret-pat")));
    }

    #[tokio::test]
    async fn repo_config_without_pat() {
        let (config, _dir) = create_config();

        config
            .save_repo_config(
                "https://example.com/repo.git",
                &GitAuth::None,
                "/local/path",
            )
            .await
            .unwrap();

        let cfg = config.load_repo_config().await.unwrap();
        assert_eq!(cfg.pat, None);
    }

    /// `RepoConfig::crypto` is a typed `BackendKind`, always serialized as
    /// `"age"`/`"gpg"`. This deliberately discards the prior byte-identical-
    /// legacy-stores invariant: the on-disk migration makes the field explicit
    /// for every store, so age stores are no longer byte-identical to pre-field
    /// configs. A legacy JSON lacking `crypto` still deserializes to `Age`
    /// (forward-defensive `BackendKind::default()`); an explicit `null` or an
    /// unknown value is corruption and hard-errors at deserialize.
    #[test]
    fn repo_config_crypto_field_always_present() {
        // Default RepoConfig serializes crypto explicitly as "age".
        let default_json = serde_json::to_string(&RepoConfig::default()).unwrap();
        assert!(
            default_json.contains("\"crypto\":\"age\""),
            "default RepoConfig must serialize crypto explicitly: {default_json}"
        );
        assert_eq!(
            serde_json::from_str::<RepoConfig>(&default_json)
                .unwrap()
                .crypto,
            crypto::BackendKind::Age
        );

        // A legacy JSON with NO crypto field still loads as Age (the serde default).
        let legacy: RepoConfig = serde_json::from_str(r#"{"url":"u","local_path":"p"}"#).unwrap();
        assert_eq!(legacy.crypto, crypto::BackendKind::Age);

        // Explicit gpg round-trips.
        let gpg_json = serde_json::to_string(&RepoConfig {
            crypto: crypto::BackendKind::Gpg,
            ..Default::default()
        })
        .unwrap();
        assert!(
            gpg_json.contains("\"crypto\":\"gpg\""),
            "explicit gpg must serialize: {gpg_json}"
        );
        assert_eq!(
            serde_json::from_str::<RepoConfig>(&gpg_json)
                .unwrap()
                .crypto,
            crypto::BackendKind::Gpg
        );

        // An unknown crypto value is corruption → hard deserialize error.
        serde_json::from_str::<RepoConfig>(r#"{"url":"u","local_path":"p","crypto":"quux"}"#)
            .expect_err("unknown crypto value must not deserialize");
        // An explicit null is corruption → hard deserialize error.
        serde_json::from_str::<RepoConfig>(r#"{"url":"u","local_path":"p","crypto":null}"#)
            .expect_err("explicit null crypto must not deserialize");
    }

    #[tokio::test]
    async fn normalize_repo_config_crypto_migrates_absent_to_age() {
        let dir = tempfile::tempdir().unwrap();
        let key = crate::seal::generate_master_key().unwrap();
        std::fs::create_dir_all(dir.path()).unwrap();
        // Legacy repo.json: no `crypto` field (a pre-typed-BackendKind age
        // store), carrying an unknown forward-compat field a NEWER gpm may
        // have written — the in-place Value mutation must preserve it.
        let legacy = r#"{"url":"https://x/repo","local_path":"/p","future_field":42}"#;
        std::fs::write(dir.path().join("repo.json"), legacy).unwrap();
        let cfg = Config::new(dir.path().to_path_buf(), Some(key));
        cfg.migrate_seal().await.unwrap(); // seal the plaintext, as production would

        // Before: crypto is absent on disk (loads as Age only via the serde default).
        let before: serde_json::Value = cfg.load_repo_config_as().await.unwrap();
        assert!(
            before.get("crypto").is_none(),
            "precondition: legacy file has no crypto field"
        );

        cfg.normalize_repo_config_crypto().await.unwrap();

        // After: crypto is explicit "age" on disk, and still loads as Age.
        let after: serde_json::Value = cfg.load_repo_config_as().await.unwrap();
        assert_eq!(
            after.get("crypto").and_then(serde_json::Value::as_str),
            Some("age")
        );
        // The unknown field survives the rewrite (forward-compat claim pinned:
        // a future refactor to a typed round-trip would silently drop it).
        assert_eq!(after.get("future_field"), Some(&serde_json::json!(42)));
        assert_eq!(
            cfg.load_repo_config().await.unwrap().crypto,
            crypto::BackendKind::Age
        );

        // Idempotent: a second normalize is a no-op (write-once).
        let bytes_before = std::fs::read(dir.path().join("repo.json")).unwrap();
        cfg.normalize_repo_config_crypto().await.unwrap();
        let bytes_after = std::fs::read(dir.path().join("repo.json")).unwrap();
        assert_eq!(bytes_before, bytes_after, "second normalize is a no-op");
    }

    #[tokio::test]
    async fn normalize_repo_config_crypto_leaves_gpg_store_untouched() {
        // CRITICAL regression: a GPG store (crypto already explicit "gpg") must
        // NOT be rewritten — the migration must never clobber a gpg store to age.
        let dir = tempfile::tempdir().unwrap();
        let key = crate::seal::generate_master_key().unwrap();
        std::fs::create_dir_all(dir.path()).unwrap();
        let gpg = r#"{"url":"https://x/repo","local_path":"/p","crypto":"gpg"}"#;
        std::fs::write(dir.path().join("repo.json"), gpg).unwrap();
        let cfg = Config::new(dir.path().to_path_buf(), Some(key));
        cfg.migrate_seal().await.unwrap();

        let bytes_before = std::fs::read(dir.path().join("repo.json")).unwrap();
        cfg.normalize_repo_config_crypto().await.unwrap();
        let bytes_after = std::fs::read(dir.path().join("repo.json")).unwrap();
        assert_eq!(
            bytes_before, bytes_after,
            "a gpg store must not be touched by the migration"
        );
        assert_eq!(
            cfg.load_repo_config().await.unwrap().crypto,
            crypto::BackendKind::Gpg
        );
    }

    #[tokio::test]
    async fn normalize_repo_config_crypto_leaves_explicit_null_alone() {
        // An explicit null is corruption — the migration leaves it for the strict
        // typed load to error, rather than silently normalizing to age (C1A).
        let dir = tempfile::tempdir().unwrap();
        let key = crate::seal::generate_master_key().unwrap();
        std::fs::create_dir_all(dir.path()).unwrap();
        let null_crypto = r#"{"url":"https://x/repo","local_path":"/p","crypto":null}"#;
        std::fs::write(dir.path().join("repo.json"), null_crypto).unwrap();
        let cfg = Config::new(dir.path().to_path_buf(), Some(key));
        cfg.migrate_seal().await.unwrap();

        let bytes_before = std::fs::read(dir.path().join("repo.json")).unwrap();
        cfg.normalize_repo_config_crypto().await.unwrap(); // no-op
        let bytes_after = std::fs::read(dir.path().join("repo.json")).unwrap();
        assert_eq!(
            bytes_before, bytes_after,
            "explicit null must be left untouched"
        );
        cfg.load_repo_config()
            .await
            .expect_err("null crypto must fail the typed load");
    }

    /// R097: two concurrent RMW writers through `update_repo_config`, each
    /// mutating a DIFFERENT field, must both land — the loser applies its
    /// increment on the fresh in-lock snapshot instead of overwriting with a
    /// stale pre-lock read. This is the exact lost-update #57 describes,
    /// now serialized by the [`ConfigLock`].
    #[tokio::test]
    async fn update_repo_config_concurrent_writers_both_land() {
        let (config, _dir) = create_config();
        config
            .save_repo_config("https://x/repo", &GitAuth::None, "/p")
            .await
            .unwrap();

        let a = async {
            config
                .update_repo_config(|rc| {
                    rc.pat = Some("pat-a".to_string());
                    Ok(UpdateOutcome::Changed(()))
                })
                .await
        };
        let b = async {
            config
                .update_repo_config(|rc| {
                    rc.commit_user_name = Some("User B".to_string());
                    Ok(UpdateOutcome::Changed(()))
                })
                .await
        };
        let (ra, rb) = tokio::join!(a, b);
        ra.expect("writer a");
        rb.expect("writer b");

        let rc = config.load_repo_config().await.unwrap();
        assert_eq!(
            rc.pat.as_deref(),
            Some("pat-a"),
            "writer a's field must land"
        );
        assert_eq!(
            rc.commit_user_name.as_deref(),
            Some("User B"),
            "writer b's field must survive writer a's commit"
        );
    }

    /// R097 error path: a closure that fails mid-update must leave the file
    /// untouched, release the lock (next acquire succeeds immediately), and
    /// propagate the error — never a dirty write or a stranded lock.
    #[tokio::test]
    async fn update_repo_config_closure_err_writes_nothing_and_releases() {
        let (config, _dir) = create_config();
        config
            .save_repo_config("https://x/repo", &GitAuth::None, "/p")
            .await
            .unwrap();
        let before = std::fs::read(config.repo_config_path()).unwrap();

        let err = config
            .update_repo_config(|_rc| -> Result<UpdateOutcome<()>, Error> {
                Err(Error::new(ErrorCode::ConfigError, "reject"))
            })
            .await
            .expect_err("closure error must propagate");
        assert_eq!(err.code, "CONFIG_ERROR");

        let after = std::fs::read(config.repo_config_path()).unwrap();
        assert_eq!(before, after, "no write on closure error");
        // Lock released: a follow-up update succeeds without contention.
        config
            .update_repo_config(|rc| {
                rc.pat = Some("after-err".to_string());
                Ok(UpdateOutcome::Changed(()))
            })
            .await
            .expect("lock was released after the error path");
    }

    /// R097 `Unchanged`: a no-op mutation must not rewrite the file — the
    /// byte-identical debounce `save_identity`'s crypto guard relies on.
    #[tokio::test]
    async fn update_repo_config_unchanged_leaves_file_untouched() {
        let (config, _dir) = create_config();
        config
            .save_repo_config("https://x/repo", &GitAuth::None, "/p")
            .await
            .unwrap();
        let before = std::fs::read(config.repo_config_path()).unwrap();

        let out = config
            .update_repo_config(|_rc| Ok(UpdateOutcome::Unchanged(42)))
            .await
            .unwrap();
        assert_eq!(out, 42, "Unchanged still returns the closure's value");

        let after = std::fs::read(config.repo_config_path()).unwrap();
        assert_eq!(before, after, "Unchanged must not rewrite repo.json");
    }

    /// The startup sweep removes only STALE temps: a fresh in-flight temp
    /// (inside the grace window) survives; an old one is deleted; non-temp
    /// files (repo.json, the lockfile) are never touched.
    #[tokio::test]
    async fn sweep_tmp_files_only_removes_stale_temps() {
        let dir = tempfile::tempdir().unwrap();
        let stale = dir.path().join("repo.json.123.0.tmp");
        let fresh = dir.path().join("app.json.456.7.tmp");
        std::fs::write(&stale, b"old").unwrap();
        std::fs::write(&fresh, b"new").unwrap();
        std::fs::write(dir.path().join("repo.json"), b"cfg").unwrap();
        std::fs::write(dir.path().join("gpm_config.lock"), b"").unwrap();
        // Backdate the stale temp beyond the grace window.
        let old_time = std::time::SystemTime::now() - std::time::Duration::from_mins(2);
        std::fs::File::options()
            .write(true)
            .open(&stale)
            .unwrap()
            .set_modified(old_time)
            .unwrap();

        sweep_tmp_files(dir.path());

        assert!(!stale.exists(), "stale temp must be swept");
        assert!(fresh.exists(), "in-flight temp must survive the sweep");
        assert!(dir.path().join("repo.json").exists(), "config untouched");
        assert!(
            dir.path().join("gpm_config.lock").exists(),
            "lockfile untouched"
        );
    }

    #[test]
    fn is_configured_false_initially() {
        let (config, _dir) = create_config();

        assert!(!config.is_configured());
    }

    #[tokio::test]
    async fn is_configured_true_after_setup() {
        let (config, _dir) = create_config();

        config.save_identity(b"test-identity", None).await.unwrap();
        config
            .save_repo_config(
                "https://example.com/repo.git",
                &GitAuth::None,
                "/local/path",
            )
            .await
            .unwrap();

        assert!(config.is_configured());
    }

    #[tokio::test]
    async fn clear_all_removes_everything() {
        let (config, _dir) = create_config();

        config.save_identity(b"test-identity", None).await.unwrap();
        config
            .save_repo_config(
                "https://example.com/repo.git",
                &GitAuth::from_pat("pat"),
                "/local/path",
            )
            .await
            .unwrap();
        assert!(config.is_configured());

        config.clear_all().await.unwrap();

        assert!(!config.is_configured());
        let identity_err = config.load_identity().await.unwrap_err();
        assert_eq!(identity_err.code, "NO_IDENTITY");
        let repo_err = config.load_repo_config().await.unwrap_err();
        assert_eq!(repo_err.code, "NO_REPO");
    }

    #[tokio::test]
    async fn overwrite_identity() {
        let (config, _dir) = create_config();

        config.save_identity(b"first-identity", None).await.unwrap();
        config
            .save_identity(b"second-identity", None)
            .await
            .unwrap();

        let loaded = config.load_identity().await.unwrap();
        assert_eq!(loaded, b"second-identity");
    }

    #[tokio::test]
    async fn partial_setup_identity_only() {
        let (config, _dir) = create_config();

        config.save_identity(b"test-identity", None).await.unwrap();
        assert!(
            !config.is_configured(),
            "should not be configured without repo config"
        );
    }

    #[tokio::test]
    async fn partial_setup_repo_only() {
        let (config, _dir) = create_config();

        config
            .save_repo_config(
                "https://example.com/repo.git",
                &GitAuth::None,
                "/local/path",
            )
            .await
            .unwrap();
        assert!(
            !config.is_configured(),
            "should not be configured without identity"
        );
    }

    #[tokio::test]
    async fn repo_config_with_ssh_key() {
        let (config, _dir) = create_config();

        config
            .save_repo_config(
                "git@github.com:user/repo.git",
                &GitAuth::from_ssh(
                    "-----BEGIN OPENSSH PRIVATE KEY-----\ntest-key\n-----END OPENSSH PRIVATE KEY-----",
                    Some("passphrase123"),
                ),
                "/local/path",
            )
            .await
            .unwrap();

        let cfg = config.load_repo_config().await.unwrap();
        assert_eq!(cfg.url, "git@github.com:user/repo.git");
        assert_eq!(cfg.pat, None);
        assert!(cfg.ssh_key.is_some(), "ssh_key should be set");
        assert!(
            cfg.ssh_key.as_ref().unwrap().contains("BEGIN OPENSSH"),
            "ssh_key should contain key data"
        );
        assert_eq!(cfg.ssh_passphrase, Some(String::from("passphrase123")));
    }

    #[tokio::test]
    async fn repo_config_backward_compat_no_ssh_fields() {
        let (config, _dir) = create_config();

        // Simulate old config JSON without ssh_key/ssh_passphrase fields
        std::fs::create_dir_all(&config.config_dir).unwrap();
        let old_json =
            r#"{"url":"https://example.com/repo.git","pat":"my-token","local_path":"/local/path"}"#;
        std::fs::write(config.repo_config_path(), old_json).unwrap();

        let cfg = config.load_repo_config().await.unwrap();
        assert_eq!(cfg.url, "https://example.com/repo.git");
        assert_eq!(cfg.pat, Some(String::from("my-token")));
        assert_eq!(
            cfg.ssh_key, None,
            "ssh_key should default to None for old config"
        );
        assert_eq!(
            cfg.ssh_passphrase, None,
            "ssh_passphrase should default to None for old config"
        );
    }

    #[test]
    fn to_git_auth_returns_ssh_when_key_present() {
        let cfg = RepoConfig {
            url: "git@github.com:user/repo.git".to_string(),
            pat: Some("some-token".to_string()),
            ssh_key: Some("test-key".to_string()),
            ssh_passphrase: Some("test-pass".to_string()),
            local_path: "/local".to_string(),
            ..Default::default()
        };

        let auth = cfg.to_git_auth();
        match auth {
            GitAuth::Ssh {
                username,
                private_key,
                passphrase,
            } => {
                assert_eq!(username, "git");
                assert_eq!(private_key, "test-key");
                assert_eq!(passphrase, Some("test-pass".to_string()));
            }
            _ => panic!("expected GitAuth::Ssh, got {auth:?}"),
        }
    }

    #[test]
    fn to_git_auth_returns_pat_when_no_ssh_key() {
        let cfg = RepoConfig {
            url: "https://example.com/repo.git".to_string(),
            pat: Some("my-token".to_string()),
            ssh_key: None,
            ssh_passphrase: None,
            local_path: "/local".to_string(),
            ..Default::default()
        };

        let auth = cfg.to_git_auth();
        match auth {
            GitAuth::Pat(token) => assert_eq!(token, "my-token"),
            _ => panic!("expected GitAuth::Pat, got {auth:?}"),
        }
    }

    #[test]
    fn to_git_auth_returns_none_when_no_credentials() {
        let cfg = RepoConfig {
            url: "https://example.com/public-repo.git".to_string(),
            pat: None,
            ssh_key: None,
            ssh_passphrase: None,
            local_path: "/local".to_string(),
            ..Default::default()
        };

        let auth = cfg.to_git_auth();
        assert!(
            matches!(auth, GitAuth::None),
            "expected GitAuth::None, got {auth:?}"
        );
    }

    #[test]
    fn to_git_auth_ssh_overrides_pat() {
        // When both PAT and SSH key are present, SSH takes priority
        let cfg = RepoConfig {
            url: "git@github.com:user/repo.git".to_string(),
            pat: Some("ignored-token".to_string()),
            ssh_key: Some("ssh-key".to_string()),
            ssh_passphrase: None,
            local_path: "/local".to_string(),
            ..Default::default()
        };

        let auth = cfg.to_git_auth();
        assert!(
            matches!(auth, GitAuth::Ssh { .. }),
            "SSH should take priority over PAT"
        );
    }

    #[tokio::test]
    async fn repo_config_ssh_key_without_passphrase() {
        let (config, _dir) = create_config();

        config
            .save_repo_config(
                "git@github.com:user/repo.git",
                &GitAuth::from_ssh("test-key", None),
                "/local/path",
            )
            .await
            .unwrap();

        let cfg = config.load_repo_config().await.unwrap();
        assert_eq!(cfg.ssh_key, Some(String::from("test-key")));
        assert_eq!(cfg.ssh_passphrase, None);
    }

    #[tokio::test]
    async fn repo_config_ssh_fields_not_serialized_when_none() {
        let (config, _dir) = create_config();

        config
            .save_repo_config(
                "https://example.com/repo.git",
                &GitAuth::from_pat("pat"),
                "/local/path",
            )
            .await
            .unwrap();

        // Read raw JSON to verify ssh fields are omitted
        let json = std::fs::read_to_string(config.repo_config_path()).unwrap();
        assert!(
            !json.contains("ssh_key"),
            "ssh_key should not appear in JSON when None"
        );
        assert!(
            !json.contains("ssh_passphrase"),
            "ssh_passphrase should not appear in JSON when None"
        );
    }

    #[tokio::test]
    async fn repo_config_commit_identity_roundtrip() {
        let (config, _dir) = create_config();

        std::fs::create_dir_all(&config.config_dir).unwrap();
        let rc = RepoConfig {
            url: "https://example.com/repo.git".to_string(),
            pat: None,
            ssh_key: None,
            ssh_passphrase: None,
            local_path: "/local/path".to_string(),
            commit_user_name: Some("Alice".to_string()),
            commit_user_email: Some("alice@example.com".to_string()),
            ..Default::default()
        };
        config.save_repo_config_full(&rc).await.unwrap();

        let cfg = config.load_repo_config().await.unwrap();
        assert_eq!(cfg.commit_user_name.as_deref(), Some("Alice"));
        assert_eq!(cfg.commit_user_email.as_deref(), Some("alice@example.com"));
    }

    #[tokio::test]
    async fn repo_config_backward_compat_no_commit_identity() {
        let (config, _dir) = create_config();

        // Old config JSON written before commit identity existed.
        std::fs::create_dir_all(&config.config_dir).unwrap();
        let old_json =
            r#"{"url":"https://example.com/repo.git","pat":"my-token","local_path":"/local/path"}"#;
        std::fs::write(config.repo_config_path(), old_json).unwrap();

        let cfg = config.load_repo_config().await.unwrap();
        assert_eq!(cfg.commit_user_name, None);
        assert_eq!(cfg.commit_user_email, None);
    }

    #[tokio::test]
    async fn repo_config_commit_identity_omitted_when_none() {
        let (config, _dir) = create_config();

        config
            .save_repo_config(
                "https://example.com/repo.git",
                &GitAuth::from_pat("pat"),
                "/local/path",
            )
            .await
            .unwrap();

        let json = std::fs::read_to_string(config.repo_config_path()).unwrap();
        assert!(!json.contains("commit_user_name"));
        assert!(!json.contains("commit_user_email"));
    }

    #[tokio::test]
    async fn repo_config_backend_round_trip() {
        let (config, _dir) = create_config();
        std::fs::create_dir_all(&config.config_dir).unwrap();
        let rc = RepoConfig {
            url: "https://x/repo".to_string(),
            local_path: "/p".to_string(),
            backend: Some("ext:cloud-folder".to_string()),
            ..Default::default()
        };
        config.save_repo_config_full(&rc).await.unwrap();
        let cfg = config.load_repo_config().await.unwrap();
        assert_eq!(cfg.backend.as_deref(), Some("ext:cloud-folder"));
    }

    #[tokio::test]
    async fn repo_config_backend_omitted_when_none() {
        let (config, _dir) = create_config();
        config
            .save_repo_config("https://x/repo", &GitAuth::None, "/p")
            .await
            .unwrap();
        // No master key ⇒ passthrough, so the JSON is readable plaintext.
        let json = std::fs::read_to_string(config.repo_config_path()).unwrap();
        assert!(
            !json.contains("backend"),
            "backend must not be serialized when None (git default)"
        );
        let cfg = config.load_repo_config().await.unwrap();
        assert_eq!(cfg.backend, None);
    }

    #[tokio::test]
    async fn repo_config_backend_defaults_none_for_old_config() {
        // A config written before the `backend` field existed deserializes as
        // None (git) — backward compat.
        let (config, _dir) = create_config();
        std::fs::create_dir_all(&config.config_dir).unwrap();
        let old_json = r#"{"url":"https://x/repo","local_path":"/p"}"#;
        std::fs::write(config.repo_config_path(), old_json).unwrap();
        let cfg = config.load_repo_config().await.unwrap();
        assert_eq!(
            cfg.backend, None,
            "old config without backend deserializes as None (git)"
        );
    }

    #[tokio::test]
    async fn creates_config_dir_when_missing() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("a/b/c");
        let config = Config::new(nested.clone(), None);

        assert!(!nested.exists(), "precondition: dir does not exist");
        config.save_identity(b"test", None).await.unwrap();
        assert!(
            nested.exists(),
            "save_identity should create the config dir"
        );
    }

    #[tokio::test]
    async fn migrate_seal_wraps_plaintext_and_roundtrips() {
        let dir = tempfile::tempdir().unwrap();
        let key = crate::seal::generate_master_key().unwrap();

        // Simulate a pre-migration plaintext repo.json on disk.
        std::fs::create_dir_all(dir.path()).unwrap();
        let plaintext = r#"{"url":"https://x/repo","pat":"secret","local_path":"/p"}"#;
        std::fs::write(dir.path().join("repo.json"), plaintext).unwrap();
        assert!(
            !crate::seal::is_envelope(&std::fs::read(dir.path().join("repo.json")).unwrap()),
            "precondition: plaintext file"
        );

        let cfg = Config::new(dir.path().to_path_buf(), Some(key));
        cfg.migrate_seal().await.unwrap();

        // The file is now an seal envelope, and still loads correctly.
        let raw = std::fs::read(dir.path().join("repo.json")).unwrap();
        assert!(
            crate::seal::is_envelope(&raw),
            "repo.json should be wrapped"
        );
        let rc = cfg.load_repo_config().await.unwrap();
        assert_eq!(rc.url, "https://x/repo");
        assert_eq!(rc.pat.as_deref(), Some("secret"));

        // Idempotent: a second migration is a no-op (already wrapped).
        cfg.migrate_seal().await.unwrap();
    }

    #[tokio::test]
    async fn migrate_seal_rewraps_legacy_envelope() {
        // A pre-rename on-disk envelope carries the GPMATR1 magic. Build one by
        // sealing with the current key, then patching the 7-byte magic back —
        // the magic is a plaintext prefix (not AEAD-authenticated), so the tag
        // still verifies and this faithfully reproduces an old file.
        let dir = tempfile::tempdir().unwrap();
        let key = crate::seal::generate_master_key().unwrap();
        std::fs::create_dir_all(dir.path()).unwrap();

        let plaintext = br#"{"url":"https://x/repo","pat":"secret","local_path":"/p"}"#;
        let sealer = Seal::new(Some(key));
        let mut legacy = sealer.seal("repo_config", plaintext).unwrap();
        assert!(legacy.starts_with(b"GPMSEL1"));
        legacy.get_mut(..7).unwrap().copy_from_slice(b"GPMATR1");
        std::fs::write(dir.path().join("repo.json"), &legacy).unwrap();
        assert!(crate::seal::is_legacy_envelope(&legacy));

        let cfg = Config::new(dir.path().to_path_buf(), Some(key));
        cfg.migrate_seal().await.unwrap();

        // Re-wrapped to the current magic, still decryptable to the same bytes.
        let raw = std::fs::read(dir.path().join("repo.json")).unwrap();
        assert!(
            raw.starts_with(b"GPMSEL1"),
            "should be re-wrapped to GPMSEL1"
        );
        assert!(!crate::seal::is_legacy_envelope(&raw));
        let rc = cfg.load_repo_config().await.unwrap();
        assert_eq!(rc.url, "https://x/repo");
        assert_eq!(rc.pat.as_deref(), Some("secret"));

        // Idempotent: a second migration is a no-op (now current magic).
        cfg.migrate_seal().await.unwrap();
    }

    #[tokio::test]
    async fn migrate_seal_soft_skips_legacy_when_key_absent() {
        // App-Lock cold start: the master key is NOT injected yet, but a legacy
        // envelope already sits on disk. The migrate must soft-skip (Ok, file
        // untouched), NOT error — the post-unlock migrate converts it once the
        // key arrives. Regression for the App-Lock cold-start timing.
        let dir = tempfile::tempdir().unwrap();
        let key = crate::seal::generate_master_key().unwrap();
        std::fs::create_dir_all(dir.path()).unwrap();

        let plaintext = br#"{"url":"https://x/repo","pat":"secret","local_path":"/p"}"#;
        let sealer = Seal::new(Some(key));
        let mut legacy = sealer.seal("repo_config", plaintext).unwrap();
        legacy.get_mut(..7).unwrap().copy_from_slice(b"GPMATR1");
        std::fs::write(dir.path().join("repo.json"), &legacy).unwrap();

        // Config built WITHOUT the key (App Lock deferred at cold start).
        let cfg = Config::new(dir.path().to_path_buf(), None);
        // Must not error — the soft-skip returns Ok.
        cfg.migrate_seal().await.unwrap();

        // File untouched — still the legacy envelope, readable later via dual-read.
        let raw = std::fs::read(dir.path().join("repo.json")).unwrap();
        assert!(
            crate::seal::is_legacy_envelope(&raw),
            "soft-skip leaves the file untouched"
        );
        assert_eq!(raw, legacy);
    }

    #[tokio::test]
    async fn passthrough_migrate_is_noop_on_plaintext() {
        // No master key ⇒ migration must leave plaintext files untouched.
        let (cfg, dir) = create_config();
        cfg.save_repo_config("https://x/repo", &GitAuth::from_pat("pat"), "/p")
            .await
            .unwrap();
        cfg.migrate_seal().await.unwrap();
        let raw = std::fs::read(dir.path().join("repo.json")).unwrap();
        assert!(
            !crate::seal::is_envelope(&raw),
            "passthrough must not wrap files"
        );
    }

    #[tokio::test]
    async fn app_identity_pass_slot_roundtrip_under_master_key() {
        // The identity-auto-unlock slot seals the passphrase under the master
        // key (None here ⇒ passthrough, mirroring desktop; the seal/open path is
        // what matters). With a real key the AAD binding protects it.
        let (config, _dir) = create_config();
        let pass = b"correct horse battery staple";

        config.save_app_identity_pass(pass).await.unwrap();
        assert_eq!(config.load_app_identity_pass().await.unwrap(), pass);

        // Clearing removes the slot.
        config.clear_app_identity_pass().await.unwrap();
        let err = config.load_app_identity_pass().await.unwrap_err();
        assert_eq!(err.code, "NO_IDENTITY");
    }

    #[tokio::test]
    async fn app_identity_pass_slot_bound_to_master_key() {
        // A passphrase sealed under one master key cannot be opened under
        // another (or with the key absent once it has been used) — the AAD +
        // AEAD tag enforce that the slot stays under its sealing key.
        let dir = tempfile::tempdir().unwrap();
        let key = crate::seal::generate_master_key().unwrap();
        let sealed_cfg = Config::new(dir.path().to_path_buf(), Some(key));
        sealed_cfg
            .save_app_identity_pass(b"secret-pass")
            .await
            .unwrap();

        // Opens under the same key.
        assert_eq!(
            sealed_cfg.load_app_identity_pass().await.unwrap(),
            b"secret-pass"
        );

        // A different key (a fresh store pointing at the same dir) cannot open
        // the slot the first key sealed.
        let other_key = crate::seal::generate_master_key().unwrap();
        let other_cfg = Config::new(dir.path().to_path_buf(), Some(other_key));
        let err = other_cfg.load_app_identity_pass().await.unwrap_err();
        assert_eq!(err.code, "SEAL_TAMPERED");
    }

    /// R074 merged-config slot: `save_app_config` / `load_app_config` round-trip
    /// under a real key (the merged `AppConfig` is sealed under AAD `"app_config"`).
    #[tokio::test]
    async fn app_config_slot_round_trips_under_master_key() {
        let dir = tempfile::tempdir().unwrap();
        let key = crate::seal::generate_master_key().unwrap();
        let cfg = Config::new(dir.path().to_path_buf(), Some(key));
        let payload = br#"{"locale":"zh-CN","autosync":false,"schema_version":8}"#;
        cfg.save_app_config(payload).await.unwrap();
        // Sealed ⇒ the on-disk bytes are NOT the plaintext.
        let on_disk = std::fs::read(cfg.app_behavior_path()).unwrap();
        assert!(crate::seal::is_envelope(&on_disk));
        assert_ne!(&on_disk[..], &payload[..]);
        // Round-trips back to the exact bytes.
        assert_eq!(cfg.load_app_config().await.unwrap(), payload);
    }

    /// Dual-AAD read (R074 D10): a file sealed under the legacy `"app_behavior"`
    /// tag (the pre-collapse behavior-only slot) is still readable via
    /// `load_app_config`, which falls back to the legacy tag. This is the
    /// transition read `m0008` + the worker rely on before the re-seal lands.
    #[tokio::test]
    async fn load_app_config_falls_back_to_legacy_app_behavior_tag() {
        let dir = tempfile::tempdir().unwrap();
        let key = crate::seal::generate_master_key().unwrap();
        let cfg = Config::new(dir.path().to_path_buf(), Some(key));
        // Write the OLD behavior-only slot (AAD app_behavior), as m0005/m0006 do.
        let behavior = br#"{"lock_mode":{"idle":120},"autosync":false}"#;
        cfg.save_app_behavior(behavior).await.unwrap();
        // load_app_config must still read it (dual-AAD fallback).
        assert_eq!(cfg.load_app_config().await.unwrap(), behavior);
    }

    /// A genuinely tampered merged-config file fails under BOTH AAD tags and
    /// surfaces `SealTampered` (never a silent success from the fallback).
    #[tokio::test]
    async fn app_config_slot_tampered_surfaces_seal_tampered() {
        let dir = tempfile::tempdir().unwrap();
        let key = crate::seal::generate_master_key().unwrap();
        let cfg = Config::new(dir.path().to_path_buf(), Some(key));
        cfg.save_app_config(b"merged").await.unwrap();
        let mut tampered = std::fs::read(cfg.app_behavior_path()).unwrap();
        if let Some(b) = tampered.last_mut() {
            *b ^= 0xff;
        }
        std::fs::write(cfg.app_behavior_path(), &tampered).unwrap();
        let err = cfg.load_app_config().await.unwrap_err();
        assert_eq!(err.code, "SEAL_TAMPERED");
    }

    /// An absent merged-config slot reads as `NoIdentity` (fresh install), not an
    /// error — matching `load_app_behavior`'s absent semantics.
    #[tokio::test]
    async fn load_app_config_no_identity_when_absent() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = Config::new(dir.path().to_path_buf(), None);
        assert_eq!(cfg.load_app_config().await.unwrap_err().code, "NO_IDENTITY");
    }

    /// Desktop passthrough (no key): both write paths are plaintext identity, and
    /// `load_app_config` reads them back verbatim (no real AEAD ⇒ no tag check).
    #[tokio::test]
    async fn load_app_config_passthrough_on_desktop() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = Config::new(dir.path().to_path_buf(), None);
        cfg.save_app_config(b"merged-plaintext").await.unwrap();
        assert_eq!(cfg.load_app_config().await.unwrap(), b"merged-plaintext");
        // The legacy-tagged write is also readable (passthrough ignores AAD).
        cfg.save_app_behavior(b"behavior-plaintext").await.unwrap();
        assert_eq!(cfg.load_app_config().await.unwrap(), b"behavior-plaintext");
    }

    #[tokio::test]
    async fn repo_config_unlock_identity_with_app_roundtrip() {
        let (config, _dir) = create_config();
        std::fs::create_dir_all(&config.config_dir).unwrap();
        let rc = RepoConfig {
            url: "https://example.com/repo.git".to_string(),
            local_path: "/local/path".to_string(),
            unlock_identity_with_app: true,
            ..Default::default()
        };
        config.save_repo_config_full(&rc).await.unwrap();

        let cfg = config.load_repo_config().await.unwrap();
        assert!(cfg.unlock_identity_with_app);
    }

    #[tokio::test]
    async fn repo_config_unlock_identity_with_app_omitted_when_false() {
        let (config, _dir) = create_config();
        std::fs::create_dir_all(&config.config_dir).unwrap();
        let rc = RepoConfig {
            url: "https://example.com/repo.git".to_string(),
            local_path: "/local/path".to_string(),
            // The flag is left at its default (false).
            ..Default::default()
        };
        config.save_repo_config_full(&rc).await.unwrap();

        let json = std::fs::read_to_string(config.repo_config_path()).unwrap();
        assert!(
            !json.contains("unlock_identity_with_app"),
            "false flag must not be serialized"
        );
    }

    #[tokio::test]
    async fn repo_config_unlock_identity_with_app_default_false_for_old_config() {
        let (config, _dir) = create_config();
        // A config written before the flag existed.
        std::fs::create_dir_all(&config.config_dir).unwrap();
        let old_json = r#"{"url":"https://example.com/repo.git","pat":"t","local_path":"/p"}"#;
        std::fs::write(config.repo_config_path(), old_json).unwrap();

        let cfg = config.load_repo_config().await.unwrap();
        assert!(!cfg.unlock_identity_with_app);
    }
}

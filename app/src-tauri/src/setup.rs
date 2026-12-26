// SPDX-FileCopyrightText: 2026 Zexin Yuan <gpm@yzx9.xyz>
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Setup & identity commands — repo clone, identity pick / verify / save, and
//! the auth-state snapshot the router guard reads.

use std::sync::Arc;

use rustpass::crypto::{CryptoBackend, GpgBackend};
use rustpass::error::ErrorCode;
use rustpass::identity::{IdentityType, classify_identity};
use rustpass::ssh;
use rustpass::{Error, IdentityInfo, KeyType, Recipient, Store};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, State};
use tauri_plugin_file_picker::{FilePickerError, FilePickerExt};
use zeroize::Zeroizing;

use crate::AppState;
use crate::identity::{LockEventReason, emit_lock_state};

// ---------------------------------------------------------------------------
// Tauri-IPC types (not in rustpass — these are UI-layer concerns)
// ---------------------------------------------------------------------------

/// Returned by `list_recipients` — public key info for setup step 2.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct RecipientInfo {
    public_key: String,
    comment: Option<String>,
    key_type: String,
}

/// Returned by `get_auth_state` — atomic auth snapshot for router guard.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct AuthState {
    /// True if both identity and repo config exist.
    configured: bool,
    /// True if the stored identity requires a passphrase (age-encrypted or encrypted SSH).
    encrypted: bool,
    /// True if the identity cache is populated (passphrase provided).
    unlocked: bool,
    /// Identity type string (`x25519`, `ssh_ed25519`, `ssh_rsa`, `age_encrypted`,
    /// `post_quantum`, `unknown`) — lets the UI branch on whether the identity
    /// is an SSH key.
    identity_type: String,
}

/// Returned by `validate_identity` — identity type and encryption status.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct IdentityInfoResult {
    pub(crate) key_type: String,
    pub(crate) encrypted: bool,
    /// Derived public recipient (`Some` when derivation needs no passphrase;
    /// `None` for encrypted SSH awaiting unlock). Lets setup match against
    /// `.age-recipients` live, before "Complete Setup".
    pub(crate) recipient: Option<String>,
}

/// Returned by `pick_identity_file` — identity metadata only. The file contents
/// are held in backend state and never sent to the `WebView`.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct PickedIdentityResult {
    key_type: String,
    encrypted: bool,
    filename: Option<String>,
    /// Derived public key (recipient). `Some` only when the identity is already
    /// usable (unencrypted); `None` until a passphrase is verified.
    recipient: Option<String>,
    /// GPG key's primary user id (e.g. `Jordan <jordan@example.com>`), shown
    /// before the passphrase prompt. `None` for non-GPG identities.
    user_id: Option<String>,
    /// GPG key's full fingerprint (shown alongside the uid). `None` for non-GPG.
    fingerprint: Option<String>,
    /// GPG membership probe: `Some(true)`/`Some(false)` if the identity's
    /// membership in the cloned store's recipients was determined, `None` when
    /// there is no store / no recipients. Drives the GPG tab's match badge; the
    /// authoritative gate is `save_identity`. `None` for non-GPG identities.
    is_recipient: Option<bool>,
}

/// Returned by `verify_picked_identity` — the public key now that the encrypted
/// identity has been unlocked.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct VerifiedIdentityResult {
    pub(crate) recipient: String,
    pub(crate) key_type: String,
}

/// Which kind of identity [`generate_identity`] should mint for the create flow.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum CreateIdentityKind {
    /// Native x25519 age identity.
    Age,
    /// Native hybrid ML-KEM-768 + X25519 age identity.
    Pq,
    /// ed25519 SSH keypair.
    Ssh,
}

impl From<Recipient> for RecipientInfo {
    fn from(r: Recipient) -> Self {
        Self {
            public_key: r.public_key,
            comment: r.comment,
            key_type: match r.key_type {
                KeyType::X25519 => "x25519".to_string(),
                KeyType::SshEd25519 => "ssh_ed25519".to_string(),
                KeyType::SshRsa => "ssh_rsa".to_string(),
                KeyType::Plugin => "plugin".to_string(),
                KeyType::PostQuantum => "post_quantum".to_string(),
                KeyType::Gpg => "gpg".to_string(),
            },
        }
    }
}

/// A file-picked identity awaiting save.
///
/// Does not derive `Debug` — `identity` is secret. Held in `AppState` while the
/// user supplies its passphrase; the frontend only ever sees metadata (via
/// `PickedIdentityResult` / `VerifiedIdentityResult`).
pub(crate) struct PendingIdentity {
    /// The usable identity text `Store::save_identity` receives. For an
    /// age-encrypted upload this is replaced with the decrypted bare key after
    /// verification.
    pub(crate) identity: Zeroizing<String>,
    /// Type + encryption status of the *current* identity (updated to
    /// unencrypted after an age-encrypted identity is decrypted at verify time).
    pub(crate) info: IdentityInfo,
}

enum StagedIdentity {
    WrappedAge(Zeroizing<Vec<u8>>),
    Key(PendingIdentity),
}

#[derive(Default)]
struct SlotState {
    generation: u64,
    staged: Option<StagedIdentity>,
}

/// A clear, pick or mint invalidates any earlier in-flight verification.
#[derive(Default)]
pub(crate) struct IdentitySlot(std::sync::Mutex<SlotState>);

impl IdentitySlot {
    fn begin(&self) -> (u64, Option<StagedIdentity>) {
        let mut slot = self.0.lock().expect("pending_identity lock poisoned");
        slot.generation = slot.generation.wrapping_add(1);
        (slot.generation, slot.staged.take())
    }

    fn finish(&self, generation: u64, identity: StagedIdentity) -> Result<(), Error> {
        let mut slot = self.0.lock().expect("pending_identity lock poisoned");
        if slot.generation != generation {
            return Err(Error::new(
                ErrorCode::Cancelled,
                "Identity selection changed",
            ));
        }
        slot.staged = Some(identity);
        Ok(())
    }

    fn clear(&self) {
        self.begin();
    }

    fn gpg_key(&self) -> Result<Zeroizing<String>, Error> {
        let slot = self.0.lock().expect("pending_identity lock poisoned");
        match slot.staged.as_ref() {
            Some(StagedIdentity::Key(key)) if key.info.key_type == KeyType::Gpg => {
                Ok(key.identity.clone())
            }
            _ => Err(Error::new(
                ErrorCode::NoIdentity,
                "No GPG identity staged — import a key first",
            )),
        }
    }

    pub(crate) fn take_key(&self) -> Option<PendingIdentity> {
        match self.begin().1 {
            Some(StagedIdentity::Key(key)) => Some(key),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn stage_key(&self, key: PendingIdentity) {
        let (generation, _) = self.begin();
        self.finish(generation, StagedIdentity::Key(key)).unwrap();
    }
}

// ---------------------------------------------------------------------------
// Tauri commands
// ---------------------------------------------------------------------------

/// Resolve the facade the auth/configured-state commands read from: the active
/// repo facade once a repository is registered, else the device facade. After the
/// m0010 relocation the repo's `identity`/`repo.json` live at
/// `config_dir/repositories/<id>/` (the registry facade), while `state.store`
/// (the device facade at `config_dir`) holds only `app.json` — so reading
/// `state.store` directly reports `configured: false` forever, looping the router
/// guard (`router-guards.ts`) to `/setup` after every completed setup. The
/// device-facade fallback covers the pre-setup window, when the repo's files
/// still sit at the config root before [`register_first_repo`] relocates them.
pub(crate) fn active_or_device_facade(state: &AppState) -> Arc<Store> {
    state
        .registry
        .active_facade()
        .unwrap_or_else(|| Arc::clone(&state.store))
}

/// Get the authentication state as a single atomic snapshot.
#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
pub(crate) async fn get_auth_state(state: State<'_, AppState>) -> Result<AuthState, Error> {
    // Read off the active repo facade (post-relocate), not the device facade.
    let store = active_or_device_facade(&state);
    let itype = store.identity_type().await;
    Ok(AuthState {
        configured: store.is_configured(),
        encrypted: store.is_identity_encrypted().await,
        unlocked: store.is_unlocked(),
        identity_type: identity_type_string(itype),
    })
}

/// Check if the app has been configured (identity + repo exist) on the active
/// repo facade (post-relocate), not the device facade.
#[tauri::command]
#[allow(clippy::needless_pass_by_value, clippy::unnecessary_wraps)]
pub(crate) fn is_configured(state: State<'_, AppState>) -> Result<bool, Error> {
    Ok(active_or_device_facade(&state).is_configured())
}

/// Check if the active repo has been cloned (step 1 done, identity may be
/// missing), reading off the registry facade post-relocate.
#[tauri::command]
#[allow(clippy::needless_pass_by_value, clippy::unnecessary_wraps)]
pub(crate) fn is_repo_ready(state: State<'_, AppState>) -> Result<bool, Error> {
    Ok(active_or_device_facade(&state).is_repo_ready())
}

/// Step 1 of setup: clone the repo and save repo config (no identity).
#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
pub(crate) async fn clone_repo(
    state: State<'_, AppState>,
    app: AppHandle,
    repo_url: String,
    pat: Option<String>,
    ssh_key: Option<String>,
    ssh_passphrase: Option<String>,
) -> Result<(), Error> {
    log::info!("setup: clone {}", rustpass::config::redact_url(&repo_url));
    let store = state.store.clone();
    crate::git::run_cancellable(&state, app, move |cancel, tx, slot| async move {
        // Setup-time op (single in-flight, no `write_mu`): arm up-front so the
        // clone is cancellable. The guard disarms when the future drops.
        let _guard = crate::git::SlotGuard::arm(slot, cancel.clone());
        let auth = rustpass::pick_auth(
            pat.as_deref(),
            ssh_key.as_deref(),
            ssh_passphrase.as_deref(),
        );
        store
            .clone_only_with(&repo_url, &auth, Some(cancel), Some(tx))
            .await
    })
    .await
    // libgit2 may echo the pasted remote into its error message; route the
    // whole error string through `redact_url` so an embedded credential can't
    // reach the persisted log (no-op when the message carries no `://` URL).
    .inspect_err(|e| {
        log::warn!(
            "setup: clone failed: {}",
            rustpass::config::redact_url(&e.to_string())
        );
    })
}

/// Mint a fresh identity for the create flow and stage it in backend
/// state — the create-side analogue of [`pick_identity_file`]. Returns **only the
/// public recipient**; the secret identity never reaches the `WebView`. It is
/// saved later by [`complete_setup_from_file`], which consumes the staged copy.
///
/// `Age` and `Pq` mint classic and hybrid age keys; `Ssh` mints an ed25519 keypair, optionally
/// encrypted with `passphrase`. For both age types the `passphrase` is ignored at mint
/// time (it is applied as seal encryption by `complete_setup_from_file`).
#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
pub(crate) fn generate_identity(
    state: State<'_, AppState>,
    kind: CreateIdentityKind,
    passphrase: Option<String>,
) -> Result<String, Error> {
    generate_identity_core(&state, kind, passphrase.as_deref())
}

/// Testable core of [`generate_identity`]: mint the identity, stage it in
/// `pending_identity`, return only the recipient. Factored out because the
/// command touches nothing but `pending_identity` (no `AppHandle`, no git), so
/// it can be exercised directly with a minimal [`AppState`] and no Tauri runtime.
pub(crate) fn generate_identity_core(
    state: &AppState,
    kind: CreateIdentityKind,
    passphrase: Option<&str>,
) -> Result<String, Error> {
    log::info!("setup: generate-identity {kind:?}");
    let (generation, _) = state.pending_identity.begin();
    let (identity, recipient, info) = match kind {
        CreateIdentityKind::Age | CreateIdentityKind::Pq => {
            let (generated, key_type) = if matches!(kind, CreateIdentityKind::Pq) {
                (
                    rustpass::crypto::generate_pq_age_identity(),
                    KeyType::PostQuantum,
                )
            } else {
                (rustpass::crypto::generate_age_identity(), KeyType::X25519)
            };
            (
                generated.identity,
                generated.recipient.clone(),
                IdentityInfo {
                    key_type,
                    encrypted: false,
                    recipient: Some(generated.recipient),
                },
            )
        }
        CreateIdentityKind::Ssh => {
            let pair = ssh::generate_keypair(passphrase)?;
            let encrypted = passphrase.is_some_and(|p| !p.is_empty());
            (
                pair.private_key,
                pair.public_key.clone(),
                IdentityInfo {
                    key_type: KeyType::SshEd25519,
                    encrypted,
                    recipient: Some(pair.public_key),
                },
            )
        }
    };

    state.pending_identity.finish(
        generation,
        StagedIdentity::Key(PendingIdentity { identity, info }),
    )?;
    Ok(recipient)
}

/// Create a brand-new local gopass store, the create alternative to
/// [`clone_repo`]. Seeds `.age-recipients` with `recipient` and makes the
/// gopass "Initialized Store" commit. When `repo_url` is given it records an
/// `origin` remote (local only).
///
/// Does **not** push — the first push is a separate `push_repo` step performed
/// after [`complete_setup`], so the remote only receives the store once its
/// identity is durable (closes the orphan-recipient hole). Auth fields are
/// ignored when no `repo_url` is given.
#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
pub(crate) async fn create_store(
    state: State<'_, AppState>,
    repo_url: Option<String>,
    pat: Option<String>,
    ssh_key: Option<String>,
    ssh_passphrase: Option<String>,
    recipient: String,
) -> Result<(), Error> {
    log::info!("setup: create-store");
    let auth = rustpass::pick_auth(
        pat.as_deref(),
        ssh_key.as_deref(),
        ssh_passphrase.as_deref(),
    );
    state
        .store
        .create_store(repo_url.as_deref(), &auth, &recipient)
        .await
        .inspect_err(|e| log::warn!("setup: create-store failed: {e}"))
}

/// Create a brand-new local GPG/OpenPGP gopass store, the GPG create alternative
/// to [`clone_repo`]/[`create_store`]. Seeds `.gpg-id` + `.public-keys/<token>`
/// from the staged identity (picked + S2K-verified by [`pick_identity_file`]/
/// [`verify_picked_identity`]) and makes gopass's two init commits. When
/// `repo_url` is given it records an `origin` remote (local only).
///
/// Does **not** push (the first push is a separate `push_repo` step after
/// [`complete_setup_from_file`]) and does **not** consume the staged identity —
/// [`complete_setup_from_file`] consumes it next to persist the secret. Auth
/// fields are ignored when no `repo_url` is given.
#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
pub(crate) async fn create_gpg_store(
    state: State<'_, AppState>,
    repo_url: Option<String>,
    pat: Option<String>,
    ssh_key: Option<String>,
    ssh_passphrase: Option<String>,
) -> Result<(), Error> {
    log::info!("setup: create-gpg-store");
    // Leave the staged key for complete_setup_from_file.
    let identity = state.pending_identity.gpg_key()?;
    let auth = rustpass::pick_auth(
        pat.as_deref(),
        ssh_key.as_deref(),
        ssh_passphrase.as_deref(),
    );
    state
        .store
        .create_gpg_store(repo_url.as_deref(), &auth, &identity)
        .await
        .inspect_err(|e| log::warn!("setup: create-gpg-store failed: {e}"))
}

/// Read recipients from the cloned repository for setup step 2.
#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
pub(crate) async fn list_recipients(
    state: State<'_, AppState>,
) -> Result<Vec<RecipientInfo>, Error> {
    let recipients = state.store.list_recipients().await?;
    Ok(recipients.into_iter().map(RecipientInfo::from).collect())
}

/// Validate an identity and return its type and encryption status.
#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
pub(crate) fn validate_identity(identity: String) -> Result<IdentityInfoResult, Error> {
    let info = rustpass::recipient::validate_identity(&identity)
        .inspect_err(|e| log::warn!("setup: validate-identity failed: {e}"))?;
    let key_type = key_type_string(info.key_type).to_string();
    log::info!("setup: validate-identity {key_type}");
    Ok(IdentityInfoResult {
        key_type,
        encrypted: info.encrypted,
        recipient: info.recipient,
    })
}

/// Step 2 of setup: save the age identity and complete configuration.
///
/// The `passphrase` is used based on identity type: for native age keys it
/// optionally encrypts the identity at rest; for SSH keys it decrypts the
/// private key for recipient derivation (SSH keys are never re-encrypted by
/// gpm — they rely on their own passphrase protection, matching age's design).
#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
pub(crate) async fn complete_setup(
    state: State<'_, AppState>,
    app: AppHandle,
    identity: String,
    passphrase: Option<String>,
) -> Result<(), Error> {
    log::info!("setup: complete");
    state
        .store
        .save_identity(&identity, passphrase.as_deref())
        .await
        .inspect_err(|e| log::warn!("setup: complete failed: {e}"))?;
    register_first_repo(&state).await?;
    // Setup may leave an encrypted identity locked (the passphrase isn't cached);
    // emit the real state so the frontend shows the unlock overlay if needed. Read
    // off the active repo facade — register_first_repo just relocated the identity
    // there, so the device facade (state.store) has none and would emit a wrong
    // locked=false, hiding the overlay for an encrypted identity.
    let facade = active_or_device_facade(&state);
    emit_lock_state(&app, &facade, false, LockEventReason::Setup).await;
    Ok(())
}

/// Pick an identity file via the native picker, classify it, and hold it in
/// backend state. Returns metadata + the public key when already usable
/// (unencrypted). Encrypted identities return `recipient: None` and must be
/// unlocked via [`verify_picked_identity`] before they can be used. The file
/// contents never reach the `WebView`.
#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
pub(crate) async fn pick_identity_file(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<PickedIdentityResult, Error> {
    log::info!("setup: pick-identity-file");
    let (generation, _) = state.pending_identity.begin();
    let picked = app
        .file_picker()
        .pick()
        .await
        .map_err(map_file_picker_error)?;

    stage_picked(&state, generation, picked.bytes, picked.filename).await
}

async fn stage_picked(
    state: &AppState,
    generation: u64,
    bytes: Vec<u8>,
    filename: Option<String>,
) -> Result<PickedIdentityResult, Error> {
    let bytes = Zeroizing::new(bytes);
    if bytes.starts_with(b"age-encryption.org/v1\n")
        || classify_identity(&bytes) == IdentityType::AgeEncrypted
    {
        state
            .pending_identity
            .finish(generation, StagedIdentity::WrappedAge(bytes))?;
        return Ok(PickedIdentityResult {
            key_type: "age_encrypted".into(),
            encrypted: true,
            filename,
            recipient: None,
            user_id: None,
            fingerprint: None,
            is_recipient: None,
        });
    }
    let text = str::from_utf8(&bytes).map_err(|_| {
        Error::new(
            ErrorCode::InvalidIdentity,
            "Identity file is not valid UTF-8",
        )
    })?;
    let normalized = rustpass::identity::normalize_identity_text(text);
    let (info, recipient, gpg) = match classify_identity(normalized.as_bytes()) {
        IdentityType::X25519
        | IdentityType::PostQuantum
        | IdentityType::SshEd25519
        | IdentityType::SshRsa => {
            let info = rustpass::recipient::validate_identity(text)?;
            // validate_identity already derives the recipient when no passphrase
            // is needed; reuse it instead of deriving a second time.
            let recipient = info.recipient.clone();
            (info, recipient, None)
        }
        IdentityType::Plugin => {
            // An age plugin identity (age-plugin-yubikey, …). Recognized, but
            // decrypting with one isn't wired yet — plugin recipients are fully
            // supported. See RFC 0030 for the staged plan.
            return Err(Error::new(
                ErrorCode::PluginIdentityNotSupported,
                "age plugin identities (age-plugin-yubikey, …) aren't supported yet — \
                 plugin recipients are, but decrypting with a plugin identity is not",
            ));
        }
        IdentityType::Unknown | IdentityType::AgeEncrypted => {
            return Err(Error::new(
                ErrorCode::InvalidIdentity,
                "File is not a recognized age or SSH identity",
            ));
        }
        IdentityType::PgpSecretKey => {
            // GPG/OpenPGP secret key — stage the S2K armor and surface its public
            // metadata (uid, fingerprint, recipient, membership) for the pick
            // panel. The passphrase is verified next; the S2K armor is stored
            // byte-unchanged (GPG keeps the S2K-locked form at rest). The
            // authoritative membership gate + crypto-kind persist run in
            // `save_identity` (complete step).
            let preview = state.store.gpg_identity_preview(text).await?;
            if !preview.encrypted {
                return Err(Error::new(
                    ErrorCode::InvalidIdentity,
                    "Import a passphrase-protected GPG secret key",
                ));
            }
            let info = IdentityInfo {
                key_type: KeyType::Gpg,
                encrypted: true,
                recipient: Some(preview.recipient.clone()),
            };
            let recipient = Some(preview.recipient.clone());
            (info, recipient, Some(preview))
        }
    };

    let result = PickedIdentityResult {
        key_type: key_type_string(info.key_type).to_string(),
        encrypted: info.encrypted,
        filename,
        recipient: recipient.clone(),
        user_id: gpg.as_ref().and_then(|p| p.user_id.clone()),
        fingerprint: gpg.as_ref().map(|p| p.fingerprint.clone()),
        is_recipient: gpg.as_ref().and_then(|p| p.is_recipient),
    };

    state.pending_identity.finish(
        generation,
        StagedIdentity::Key(PendingIdentity {
            identity: Zeroizing::new(text.to_string()),
            info,
        }),
    )?;
    Ok(result)
}

/// Verify the passphrase for a picked encrypted identity and derive its public
/// key. On success the pending identity becomes usable (an age-encrypted file is
/// decrypted to the bare key). On failure the pending identity is **dropped**
/// (the file is abandoned) and `WRONG_PASSPHRASE` is returned.
#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
pub(crate) async fn verify_picked_identity(
    state: State<'_, AppState>,
    passphrase: String,
) -> Result<VerifiedIdentityResult, Error> {
    verify_picked(&state, passphrase)
        .await
        .inspect_err(|e| log::warn!("setup: verify-picked-identity failed: {e}"))
}

/// Core of [`verify_picked_identity`], taking `&AppState` directly so the
/// pending-identity state machine (success re-stores, any failure abandons the
/// file) is testable without a Tauri `State` extractor.
pub(crate) async fn verify_picked(
    state: &AppState,
    passphrase: String,
) -> Result<VerifiedIdentityResult, Error> {
    let (generation, staged) = state.pending_identity.begin();
    let staged =
        staged.ok_or_else(|| Error::new(ErrorCode::NoIdentity, "No identity file selected"))?;
    let passphrase = Zeroizing::new(passphrase);
    let (pending, recipient) = match staged {
        StagedIdentity::WrappedAge(enc) => {
            let bare = tauri::async_runtime::spawn_blocking(move || {
                rustpass::crypto::decrypt_identity(&passphrase, &enc).map(Zeroizing::new)
            })
            .await
            .map_err(|e| Error::new(ErrorCode::StoreError, e.to_string()))??;
            let pending = unwrapped_age_key(&bare)?;
            let recipient =
                pending.info.recipient.clone().ok_or_else(|| {
                    Error::new(ErrorCode::InvalidIdentity, "Missing age recipient")
                })?;
            (pending, recipient)
        }
        StagedIdentity::Key(pending) => {
            let recipient = match (pending.info.key_type, pending.info.encrypted) {
                (KeyType::SshEd25519 | KeyType::SshRsa, true) => {
                    let identity = pending.identity.clone();
                    tauri::async_runtime::spawn_blocking(move || {
                        rustpass::recipient::derive_ssh_recipient(&identity, &passphrase)
                    })
                    .await
                    .map_err(|e| Error::new(ErrorCode::StoreError, e.to_string()))??
                }
                (KeyType::Gpg, true) => {
                    GpgBackend
                        .validate_identity_passphrase(pending.identity.as_bytes(), &passphrase)
                        .await?;
                    GpgBackend.identity_recipient(&pending.identity, None)?
                }
                _ => {
                    return Err(Error::new(
                        ErrorCode::IdentityNotEncrypted,
                        "Identity is not encrypted — nothing to verify",
                    ));
                }
            };
            (pending, recipient)
        }
    };
    let key_type = key_type_string(pending.info.key_type).to_owned();
    state
        .pending_identity
        .finish(generation, StagedIdentity::Key(pending))?;
    Ok(VerifiedIdentityResult {
        recipient,
        key_type,
    })
}

fn unwrapped_age_key(bytes: &[u8]) -> Result<PendingIdentity, Error> {
    let invalid = || {
        Error::new(
            ErrorCode::InvalidIdentity,
            "Expected a single native age key",
        )
    };
    let text = str::from_utf8(bytes).map_err(|_| invalid())?;
    let mut keys = text
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.starts_with('#'));
    let key = keys.next().ok_or_else(invalid)?;
    // Only native keys are re-sealed at save. Unwrapping SSH here would discard its protection.
    if keys.next().is_some()
        || !matches!(
            classify_identity(key.as_bytes()),
            IdentityType::X25519 | IdentityType::PostQuantum
        )
    {
        return Err(invalid());
    }
    Ok(PendingIdentity {
        identity: Zeroizing::new(key.to_owned()),
        info: rustpass::recipient::validate_identity(key)?,
    })
}

/// Verify the passphrase for a pasted encrypted SSH identity and derive its
/// public recipient. Unlike [`verify_picked_identity`], the paste identity
/// lives in the `WebView` (the user typed/pasted it), so there is no pending
/// state to manage — this is a stateless check that gives live match feedback
/// before "Complete Setup".
#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
pub(crate) async fn verify_pasted_identity(
    identity: String,
    passphrase: String,
) -> Result<VerifiedIdentityResult, Error> {
    verify_pasted(identity, passphrase)
        .await
        .inspect_err(|e| log::warn!("setup: verify-pasted-identity failed: {e}"))
}

/// Testable core of [`verify_pasted_identity`]: classify, then (for encrypted
/// SSH) validate the passphrase and derive the recipient. Returns
/// [`ErrorCode::IdentityNotEncrypted`] for anything that doesn't need a
/// passphrase to derive.
pub(crate) async fn verify_pasted(
    identity: String,
    passphrase: String,
) -> Result<VerifiedIdentityResult, Error> {
    let info = rustpass::recipient::validate_identity(&identity)?;
    match (info.key_type, info.encrypted) {
        (KeyType::SshEd25519 | KeyType::SshRsa, true) => {
            let pw = passphrase;
            let identity_text = identity;
            let recipient = tauri::async_runtime::spawn_blocking(move || {
                rustpass::recipient::derive_ssh_recipient(&identity_text, &pw)
            })
            .await
            .map_err(|e| Error::new(ErrorCode::StoreError, e.to_string()))??;
            Ok(VerifiedIdentityResult {
                recipient,
                key_type: key_type_string(info.key_type).to_owned(),
            })
        }
        _ => Err(Error::new(
            ErrorCode::IdentityNotEncrypted,
            "Only encrypted SSH keys need a passphrase to verify",
        )),
    }
}

/// Step 2 (file path): save the previously picked (and, if encrypted, verified)
/// identity. The pending identity is already usable at this point.
#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
pub(crate) async fn complete_setup_from_file(
    state: State<'_, AppState>,
    app: AppHandle,
    passphrase: Option<String>,
) -> Result<(), Error> {
    let pending = state
        .pending_identity
        .take_key()
        .ok_or_else(|| Error::new(ErrorCode::NoIdentity, "No identity file selected"))?;

    log::info!("setup: complete-from-file");
    state
        .store
        .save_identity(&pending.identity, passphrase.as_deref())
        .await
        .inspect_err(|e| log::warn!("setup: complete-from-file failed: {e}"))?;
    register_first_repo(&state).await?;
    // See [`complete_setup`]: emit the real post-setup lock state off the active
    // repo facade (the identity was just relocated there, not the device facade).
    let facade = active_or_device_facade(&state);
    emit_lock_state(&app, &facade, false, LockEventReason::Setup).await;
    Ok(())
}

/// Drop any identity held from a prior `pick_identity_file` (e.g. on back /
/// unmount), so it cannot be saved later by accident.
#[tauri::command]
#[allow(clippy::needless_pass_by_value, clippy::unnecessary_wraps)]
pub(crate) fn clear_pending_identity(state: State<'_, AppState>) -> Result<(), Error> {
    log::info!("setup: clear-pending-identity");
    state.pending_identity.clear();
    Ok(())
}

/// Full setup: validate identity, clone repo, save config.
#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
#[allow(clippy::too_many_arguments)] // Tauri-injected state + app, plus the setup fields
pub(crate) async fn setup(
    state: State<'_, AppState>,
    app: AppHandle,
    repo_url: String,
    pat: Option<String>,
    ssh_key: Option<String>,
    ssh_passphrase: Option<String>,
    identity: String,
    identity_passphrase: Option<String>,
) -> Result<(), Error> {
    log::info!("setup: start");
    let store = state.store.clone();
    let result = crate::git::run_cancellable(&state, app, move |cancel, tx, slot| async move {
        // Setup-time op (single in-flight, no `write_mu`): arm up-front so the
        // configure (clone + first push) is cancellable.
        let _guard = crate::git::SlotGuard::arm(slot, cancel.clone());
        let auth = rustpass::pick_auth(
            pat.as_deref(),
            ssh_key.as_deref(),
            ssh_passphrase.as_deref(),
        );
        store
            .configure_with(
                &repo_url,
                &auth,
                &identity,
                identity_passphrase.as_deref(),
                Some(cancel),
                Some(tx),
            )
            .await
    })
    .await;
    // Adopt the configured device store into the registry (fresh installs skip
    // m0009, so without this the registry stays empty).
    if result.is_ok() {
        register_first_repo(&state)
            .await
            .inspect_err(|e| log::warn!("setup: register-first-repo failed: {e}"))?;
    }
    result.inspect_err(|e| log::warn!("setup: start failed: {e}"))
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Adopt the device store into the multi-repo registry on first-run setup:
/// mint a `RepoId`, relocate the just-created repo into `repositories/<id>/`,
/// persist `repositories`/`last_active`, and populate the live registry with a
/// facade rooted at that subdir. Fresh installs skip the m0009/m0010 migrations
/// (empty registry at first launch), so without this the registry stays empty
/// and the active-repo resolver throws on `EntryListPage`. Called from every
/// setup finalize path + the startup reconciliation.
///
/// Retry-safe: the id is persisted to `app.json` BEFORE the (id-keyed) relocate,
/// so a retry after a partial failure reuses the same id rather than orphaning
/// the half-moved repo under a stale one. [`set_first_repository`] is idempotent
/// (a non-empty `repositories` ⇒ returns the existing id unchanged).
pub(crate) async fn register_first_repo(state: &AppState) -> Result<(), Error> {
    // Idempotent: if a repository is already registered, do nothing. (The
    // startup-reconciliation caller gates on `is_empty`; the setup finalize paths
    // do not, so this is the load-bearing guard.)
    if !state.registry.is_empty() {
        return Ok(());
    }
    // Reuse a persisted id if one is already in `app.json` (a prior partial run
    // minted it); otherwise mint + persist a fresh one. Persisting first keeps
    // the id stable across retries.
    let cfg = state.app_config.get();
    let id = if let Some(id_str) = cfg.repositories.first() {
        crate::registry::RepoId::from(id_str.clone())
    } else {
        let id = crate::registry::RepoId::generate()?;
        state.app_config.set_first_repository(&id).await?;
        id
    };
    // Land the multi-repo layout: move the repo's files from the device config
    // root into `repositories/<id>/`. Idempotent — a no-op if already relocated.
    crate::relocate_repo_into_subdir(&state.store, &id).await?;
    // Register a facade rooted at the repo's new home (shared constructor +
    // seeding: keys, the persisted autosync pref, backend resolution).
    state
        .registry
        .populate(vec![id.clone()], Some(id), state.facade_builder());
    crate::seed_registry_facades(state).await;
    Ok(())
}

/// Startup self-heal for the registry half-states, schema-gated. Runs in
/// `init_state` after the migration chain attempt:
///
/// - **Adopt** — registry empty but a configured repo still sits at the config
///   root: `register_first_repo` (mint/reuse an id, relocate, register).
///   Covers a setup that died between persisting identity/config and the
///   registry write landing in `app.json`.
/// - **Finish** — a registered id exists but `repo.json` is still at the
///   config root (a `register_first_repo` that died between persisting the id
///   and moving the files): re-run the idempotent relocate for the first
///   registered id. Neither recovery may gate on registry emptiness alone —
///   the half-registered state would otherwise be unrecoverable (the facade
///   roots at an empty subdir forever and re-setup early-returns).
///
/// The schema gate mirrors the headless worker's `mid_migrate` skip: while the
/// chain is deferred (app-lock upgraders below schema 7 resume it at unlock),
/// m0009/m0010 have not run — relocating here would pull the very files the
/// pending migrations read via the config-root-rooted device facade out from
/// under the chain and wedge it at `Pending` forever. Those users are picked
/// up by the post-chain re-population in `app_unlock` instead.
pub(crate) async fn startup_reconcile(state: &AppState) -> Result<(), Error> {
    match state.app_config.peek_schema_version().await {
        crate::app_config::PeekOutcome::Version(v)
            if v < crate::migrations::APP_CONFIG_SCHEMA_VERSION =>
        {
            return Ok(()); // mid-migrate: the chain must finish first
        }
        // A present-but-unreadable app.json halts the migration engine
        // (re-setup may be required); the reconcile must not adopt past that
        // halt — the adopt path's registry write would overwrite the corrupt
        // config with cache defaults, silently dropping the user's prefs.
        crate::app_config::PeekOutcome::Corrupt => return Ok(()),
        _ => {}
    }
    let root_repo_json = crate::exists_or_err(&state.store.config_dir().join("repo.json")).await?;
    let root_identity = crate::exists_or_err(&state.store.config_dir().join("identity")).await?;
    if state.registry.is_empty() {
        if !root_repo_json {
            return Ok(()); // fresh install / pre-setup — nothing to adopt
        }
        if !root_identity {
            // A clone completed but setup never did (the user is mid-way through
            // the identity step). Adopting now would relocate `repo.json` into
            // the subdir and register the repo, after which `complete_setup`'s
            // identity save lands on the device root while `register_first_repo`
            // no-ops on the now-non-empty registry — a facade with no identity,
            // `is_configured() == false` forever, and an unrecoverable /setup
            // loop. Leave the half-setup footprint alone: `complete_setup`'s own
            // `register_first_repo` (registry still empty) does the relocate.
            return Ok(());
        }
        return register_first_repo(state).await;
    }
    // Registered but not relocated: finish the move (idempotent).
    if root_repo_json {
        let id = state
            .app_config
            .get()
            .repositories
            .first()
            .cloned()
            .map(crate::registry::RepoId::from)
            .ok_or_else(|| {
                Error::new(
                    ErrorCode::ConfigError,
                    "registered repository has no id in app.json".to_string(),
                )
            })?;
        crate::relocate_repo_into_subdir(&state.store, &id).await?;
    }
    Ok(())
}

/// Map an [`IdentityType`](rustpass::identity::IdentityType) to a stable string
/// for IPC, matching the `key_type` values returned by [`validate_identity`].
fn identity_type_string(itype: IdentityType) -> String {
    match itype {
        IdentityType::X25519 => "x25519",
        IdentityType::SshEd25519 => "ssh_ed25519",
        IdentityType::SshRsa => "ssh_rsa",
        IdentityType::AgeEncrypted => "age_encrypted",
        IdentityType::Plugin => "plugin",
        IdentityType::PostQuantum => "post_quantum",
        IdentityType::PgpSecretKey => "pgp_secret_key",
        IdentityType::Unknown => "unknown",
    }
    .to_string()
}

/// Map a [`KeyType`] to the stable IPC string used by `validate_identity` and
/// `pick_identity_file`.
fn key_type_string(key_type: KeyType) -> &'static str {
    match key_type {
        KeyType::X25519 => "x25519",
        KeyType::SshEd25519 => "ssh_ed25519",
        KeyType::SshRsa => "ssh_rsa",
        KeyType::Plugin => "plugin",
        KeyType::PostQuantum => "post_quantum",
        KeyType::Gpg => "gpg",
    }
}

/// Map a [`tauri_plugin_file_picker::FilePickerError`] into the app's IPC error
/// type, turning a Kotlin `CANCELLED` into [`ErrorCode::Cancelled`].
pub(crate) fn map_file_picker_error(e: FilePickerError) -> Error {
    let code = match e.code.as_str() {
        "CANCELLED" => ErrorCode::Cancelled,
        _ => ErrorCode::InvalidIdentity,
    };
    Error::new(code, e.message)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64};
    use std::sync::{Arc, Mutex};

    use rustpass::{KeyType, LockMode, Store};

    use crate::AppState;
    use crate::app_config::AppConfigStore;
    use crate::identity::IdleTimer;

    use super::{CreateIdentityKind, generate_identity_core};

    /// Minimal [`AppState`]. `generate_identity_core` only touches
    /// `pending_identity`, so the store / timer / pending-write are inert
    /// placeholders — no git repo or Tauri runtime needed.
    async fn pending_state() -> (AppState, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = AppState {
            store: Arc::new(Store::new(dir.path().to_path_buf(), None)),
            master_key: None,
            registry: crate::registry::RepoRegistry::empty(),
            app_config: Arc::new(AppConfigStore::new(dir.path()).await),
            app_handle: None,
            lock_timer: IdleTimer::new(),
            pending_identity: super::IdentitySlot::default(),
            lock_mode: Mutex::new(LockMode::default()),
            clipboard_clear_secs: Mutex::new(rustpass::config::DEFAULT_CLIPBOARD_CLEAR_SECS),
            clipboard_clear_handle: Mutex::new(None),
            clipboard_clear_generation: Arc::new(AtomicU64::new(0)),
            app_lock_enabled: AtomicBool::new(false),
            app_locked: Arc::new(AtomicBool::new(false)),
            gate_idle_timer: IdleTimer::new(),
            last_activity_at: Mutex::new(std::time::Instant::now()),
            cached_entry: Arc::new(Mutex::new(None)),
            entry_cache_timer: IdleTimer::new(),
            identity_coupled: AtomicBool::new(false),
            seal_migrate_state: AtomicU8::new(0),
            backend_resolve_state: AtomicU8::new(0),
            active_cancel_slot: Arc::new(Mutex::new(None)),
            verbose_timer: Mutex::new(None),
            verbose_generation: Arc::new(AtomicU64::new(0)),
        };
        (state, dir)
    }

    #[tokio::test]
    async fn picker_rejects_unprotected_gpg_instead_of_prompting_for_a_fake_passphrase() {
        use rustpass::crypto::{CryptoBackend, GpgBackend};
        let (state, _dir) = pending_state().await;
        let protected = include_bytes!("../../../crates/rustpass/tests/fixtures/gpg/secret.asc");
        let plain = GpgBackend
            .unlock_identity(protected, "test-passphrase-fixture-only")
            .await
            .unwrap();
        let (generation, _) = state.pending_identity.begin();
        let err = super::stage_picked(&state, generation, plain.to_vec(), None)
            .await
            .unwrap_err();
        assert_eq!(err.code, "INVALID_IDENTITY");
        assert!(err.message.contains("passphrase-protected"));
        assert!(state.pending_identity.take_key().is_none());
    }

    #[tokio::test]
    async fn pick_and_verify_binary_and_armored_hybrid_keys() {
        use std::io::Read;
        let _permit = crate::tests::crypto_permit().await;
        let (state, _dir) = pending_state().await;
        let key = rustpass::crypto::generate_pq_age_identity();
        let wrapped =
            rustpass::crypto::encrypt_identity("test-pass", key.identity.as_bytes()).unwrap();
        let mut binary = Vec::new();
        age::armor::ArmoredReader::new(wrapped.as_slice())
            .read_to_end(&mut binary)
            .unwrap();
        assert!(binary.starts_with(b"age-encryption.org/v1\n"));
        for bytes in [wrapped, binary] {
            let (generation, _) = state.pending_identity.begin();
            let picked = super::stage_picked(&state, generation, bytes, None)
                .await
                .unwrap();
            assert_eq!(picked.key_type, "age_encrypted");
            assert!(picked.encrypted && picked.recipient.is_none());
            let verified = super::verify_picked(&state, "test-pass".into())
                .await
                .unwrap();
            assert_eq!(verified.key_type, "post_quantum");
            assert_eq!(verified.recipient, key.recipient);
            let pending = state.pending_identity.take_key().unwrap();
            assert_eq!(pending.info.key_type, KeyType::PostQuantum);
            assert!(!pending.info.encrypted);
            let derived =
                rustpass::recipient::identity_to_recipient(&pending.identity, None).unwrap();
            assert_eq!(derived, key.recipient);
        }
    }

    #[test]
    fn unwrapping_requires_one_native_identity() {
        let ssh = rustpass::ssh::generate_keypair(None).unwrap();
        assert!(super::unwrapped_age_key(ssh.private_key.as_bytes()).is_err());
        let age = rustpass::crypto::generate_age_identity();
        let file =
            zeroize::Zeroizing::new(format!("# created: today\n{}\n", age.identity.as_str()));
        assert!(super::unwrapped_age_key(file.as_bytes()).is_ok());
        let multiple = zeroize::Zeroizing::new(file.repeat(2));
        assert!(super::unwrapped_age_key(multiple.as_bytes()).is_err());
    }

    #[tokio::test]
    async fn clear_or_replacement_invalidates_in_flight_identity() {
        let (state, _dir) = pending_state().await;
        for replace in [false, true] {
            generate_identity_core(&state, CreateIdentityKind::Age, None).unwrap();
            let (generation, pending) = state.pending_identity.begin();
            if replace {
                generate_identity_core(&state, CreateIdentityKind::Pq, None).unwrap();
            } else {
                state.pending_identity.clear();
            }
            let err = state
                .pending_identity
                .finish(generation, pending.unwrap())
                .unwrap_err();
            assert_eq!(err.code, "CANCELLED");
            assert_eq!(
                state.pending_identity.take_key().map(|p| p.info.key_type),
                replace.then_some(KeyType::PostQuantum)
            );
        }
    }

    #[tokio::test]
    async fn pq_mints_and_stages_the_matching_secret() {
        let (state, _dir) = pending_state().await;
        let recipient = generate_identity_core(&state, CreateIdentityKind::Pq, None).unwrap();
        assert!(recipient.starts_with("age1pq1"));
        let pending = state.pending_identity.take_key().unwrap();
        assert_eq!(pending.info.key_type, KeyType::PostQuantum);
        let derived = rustpass::recipient::identity_to_recipient(&pending.identity, None).unwrap();
        assert_eq!(derived, recipient);
    }

    #[tokio::test]
    async fn age_mints_and_stages_the_matching_secret() {
        let (state, _dir) = pending_state().await;
        let recipient =
            generate_identity_core(&state, CreateIdentityKind::Age, None).expect("age mint");
        assert!(recipient.starts_with("age1"), "recipient: {recipient}");

        let pending = state.pending_identity.take_key().expect("identity staged");
        assert_eq!(pending.info.key_type, KeyType::X25519);
        assert!(!pending.info.encrypted);
        // The staged secret is the matching private key — never the recipient.
        assert!(
            pending.identity.as_str().starts_with("AGE-SECRET-KEY-1"),
            "staged identity: {}",
            pending.identity.as_str()
        );
    }

    #[tokio::test]
    async fn ssh_encryption_flag_tracks_the_passphrase() {
        let (state, _dir) = pending_state().await;

        let recipient =
            generate_identity_core(&state, CreateIdentityKind::Ssh, Some("create-pass"))
                .expect("ssh mint");
        assert!(
            recipient.starts_with("ssh-ed25519 "),
            "recipient: {recipient}"
        );
        let pending = state.pending_identity.take_key().expect("identity staged");
        assert_eq!(pending.info.key_type, KeyType::SshEd25519);
        assert!(
            pending.info.encrypted,
            "a passphrase-protected SSH key must be flagged encrypted"
        );
        assert!(
            pending
                .identity
                .as_str()
                .contains("BEGIN OPENSSH PRIVATE KEY"),
            "staged identity should be a PEM"
        );

        // Without a passphrase → not encrypted.
        generate_identity_core(&state, CreateIdentityKind::Ssh, None).unwrap();
        let pending = state.pending_identity.take_key().expect("identity staged");
        assert!(!pending.info.encrypted);
    }

    #[tokio::test]
    async fn a_second_mint_overwrites_the_prior_staged_identity() {
        let (state, _dir) = pending_state().await;
        generate_identity_core(&state, CreateIdentityKind::Age, None).unwrap();
        generate_identity_core(&state, CreateIdentityKind::Ssh, None).unwrap();
        let pending = state.pending_identity.take_key().expect("identity staged");
        // The most recent mint wins (matches pick_identity_file's overwrite).
        assert_eq!(pending.info.key_type, KeyType::SshEd25519);
    }
}

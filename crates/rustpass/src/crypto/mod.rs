// SPDX-FileCopyrightText: 2026 Zexin Yuan <gpm@yzx9.xyz>
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Crypto backend abstraction.
//!
//! Home of the [`CryptoBackend`] trait — the swappable encryption-backend
//! interface, mirroring gopass's `internal/backend/crypto.go`. The sole
//! implementation today is [`AgeBackend`] (in [`age`]); `Store` holds a
//! `Box<dyn CryptoBackend>` and never touches the age library directly.
//!
//! Recipients *file* I/O is generic file I/O on
//! [`StorageBackend`](crate::storage::StorageBackend) (`read_file` /
//! `write_file_atomic`), not specific recipient methods — crypto owns the
//! recipient *format* (serialize/parse), storage owns the file. The parsed
//! recipients view is [`Store::list_recipients`].
//!
//! For now the age functions are also re-exported here so existing `crypto::`
//! callers (the Tauri command layer's `generate_age_identity`, the seal
//! `Config` layer, integration tests) keep resolving unchanged.

use std::time::Instant;

use async_trait::async_trait;
use tokio::task::spawn_blocking;
use zeroize::Zeroizing;

use crate::error::{Error, ErrorCode};
use crate::identity::{IdentityType, classify_identity};
use crate::recipient::{Recipient, parse_recipients};
use crate::storage::{FilePresence, RepoFileView};

/// The age encryption backend (a `CryptoBackend` implementation).
pub mod age;

/// The GPG/OpenPGP crypto backend (a `CryptoBackend` implementation).
pub mod gpg;

/// Low-level OpenPGP (rpgp) wrapper — the shared seam owning the `pgp` dep.
/// Holds GPG commit-signature verification (live) and the crypto primitives the
/// GPG backend routes through (`generate_keypair` stays `#[allow(dead_code)]`
/// until the setup flow consumes it).
pub mod openpgp;

#[allow(unused_imports)]
// re-export brings the age impl surface to `crypto::` for existing callers
// (src-tauri's `generate_age_identity`, integration tests, the seal
// `Config` layer). `Store` itself routes through `AgeBackend`, not these.
pub use age::*;

/// The GPG backend constructor surface (seam-tested, not yet wired into `Store`).
pub use gpg::GpgBackend;

// ── Per-backend profile ───────────────────────────────────────────────────

/// Which crypto backend a store uses. Phase 0-1 has only [`BackendKind::Age`]
/// (hardwired in `Store::new`); Phase 3 persists this in `repo.json` for
/// construction-time selection — which requires late binding, because the
/// foreground defers loading the auth-free master key until `app_unlock` under
/// App Lock, so sealed `repo.json` is unreadable at `Store::new` on a locked
/// cold start. (The master key itself is auth-free — R064 — so the headless
/// worker reads `repo.json` without a prompt; only the foreground Store defers
/// it.)
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BackendKind {
    /// The age (X25519 / SSH) crypto backend.
    Age,
    /// The GPG/OpenPGP crypto backend.
    Gpg,
}

impl BackendKind {
    /// The on-disk wire string (`"age"` / `"gpg"`), for error messages and the
    /// export manifest. Mirrors the serde `rename_all = "lowercase"` rendering
    /// without a serialize round-trip.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Age => "age",
            Self::Gpg => "gpg",
        }
    }
}

impl Default for BackendKind {
    /// age is the gopass/gpm default crypto backend, so an absent `crypto` field
    /// in a legacy `repo.json` deserializes to `Age`. The `Default` impl itself
    /// stays (it backs `RepoConfig::default`); the `#[serde(default)]` attribute
    /// that consumes it for the legacy-absent case is the removable candidate
    /// flagged by `TODO(1.0)` at the field.
    fn default() -> Self {
        Self::Age
    }
}

/// A crypto backend's secret-file extension — a typed wrapper so a bare
/// `".age"` string can't be typo'd at a storage call site. Constructed from a
/// [`CryptoProfile`] (`profile.secret_extension`) or a well-known const
/// ([`SecretExt::AGE`]); there is no public string constructor, so the on-disk
/// value stays the backend's single source of truth.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SecretExt(&'static str);

impl SecretExt {
    /// The age secret extension (`.age`). The canonical age value —
    /// [`AgeBackend::profile`] reuses this so the on-disk extension has one
    /// source. Tests reference this const instead of a raw string.
    pub const AGE: Self = Self(".age");

    /// The GPG secret extension (`.gpg`). The canonical GPG value — the future
    /// `GpgBackend::profile` reuses this so the on-disk extension has one source.
    #[allow(dead_code)] // consumed by GpgBackend (RFC 0036), not yet wired.
    pub const GPG: Self = Self(".gpg");

    /// The dotted extension, e.g. `.age` / `.gpg`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        self.0
    }
}

/// Per-backend storage-facing naming properties (gopass `crypto` profile).
///
/// Grouped behind [`CryptoBackend::profile`] so storage consumes one struct
/// rather than N accessors, and so a second backend's naming (`.gpg`,
/// `.gpg-id`, `.public-keys/`) lands in one place (RFC 0036). Runtime state
/// (held identity, keyring) lives on the backend struct, never here.
#[derive(Debug, Clone, Copy)]
pub struct CryptoProfile {
    /// Which backend this is.
    pub backend_kind: BackendKind,
    /// Secret-file extension (`.age` / `.gpg`), typed so a bare string can't be
    /// typo'd at a storage call site.
    pub secret_extension: SecretExt,
    /// Recipients-index filename — gopass `crypto.IDFile()`
    /// (`.age-recipients` / `.gpg-id`).
    pub recipients_filename: &'static str,
    /// Armored-recipient pubkey directory (GPG's `.public-keys/`); `None` for
    /// backends whose recipient strings are self-describing (age).
    pub public_keys_dir: Option<&'static str>,
}

/// The age backend's recipients-index filename — gopass's canonical name.
/// Referenced by [`AgeBackend::profile`] so it is the single source of truth
/// (production code + in-crate tests cannot drift).
pub(crate) const RECIPIENTS_FILE: &str = ".age-recipients";

/// The GPG backend's recipients-index filename — gopass's canonical `.gpg-id`,
/// one recipient id per line (`0x` + last 16 hex long key id, or a full
/// fingerprint), `#` comments allowed.
#[allow(dead_code)] // consumed by GpgBackend (RFC 0036), not yet wired.
pub(crate) const GPG_RECIPIENTS_FILE: &str = ".gpg-id";

/// The GPG backend's armored-recipient pubkey directory (gopass `.public-keys/`,
/// one file per recipient named by its `.gpg-id` token — token == filename is
/// the gopass invariant). Age has no analog (its recipient strings are
/// self-describing).
#[allow(dead_code)] // consumed by GpgBackend (RFC 0036), not yet wired.
pub(crate) const GPG_PUBLIC_KEYS_DIR: &str = ".public-keys";

fn time_unlock<T>(work: impl FnOnce() -> T) -> impl FnOnce() -> T {
    let submitted = Instant::now();
    move || {
        let started = Instant::now();
        let result = work();
        log::debug!(
            "identity: unlock worker queue_ms={} decrypt_ms={}",
            (started - submitted).as_millis(),
            started.elapsed().as_millis(),
        );
        result
    }
}

/// Swappable crypto backend (gopass `internal/backend/crypto.go` analogue).
///
/// Owns everything age-specific: encrypt/decrypt, recipient derivation, and
/// identity management. The trait is `Send + Sync` so `Box<dyn CryptoBackend>`
/// stays `Send + Sync` — required because [`crate::store::Store`] is held in a
/// Tauri `AppState` shared across async commands.
///
/// Blocking work (age encrypt/decrypt, scrypt, the SSH KDF) is the impl's
/// responsibility: each method wraps its CPU-bound step in `spawn_blocking`
/// internally, so callers await a plain `Result` with no double-`?` on the
/// `JoinError`. Pure-CPU helpers ([`CryptoBackend::identity_recipient`] and
/// [`CryptoBackend::identity_requires_passphrase`]) stay synchronous.
#[async_trait]
pub trait CryptoBackend: Send + Sync {
    /// Per-backend storage-facing naming (extension, recipients filename,
    /// `.public-keys/` dir, kind). Storage consumes this to map entry names to
    /// `<name><ext>` and to locate the recipients index — kept on the backend
    /// (not the facade) so each backend owns its on-disk format.
    fn profile(&self) -> CryptoProfile;

    /// Produce the operational identity bytes from an at-rest identity under
    /// `passphrase`. Classifies `at_rest` and returns what the encrypt/decrypt
    /// primitives consume: an age-encrypted identity is scrypt-decrypted, an
    /// encrypted SSH key is decrypted to an unencrypted PEM, and anything else
    /// (plaintext x25519, unencrypted SSH) is returned as-is. The caller decides
    /// whether to cache the result — the backend holds no identity state.
    ///
    /// # Errors
    ///
    /// `WrongPassphrase` for an incorrect passphrase on an age-encrypted
    /// identity or SSH key; `InvalidIdentity` for a non-UTF-8 SSH identity;
    /// `SshKeyInvalid` for an unparseable SSH key; `DecryptFailed` for a
    /// corrupt age-encrypted blob.
    async fn unlock_identity(
        &self,
        at_rest: &[u8],
        passphrase: &str,
    ) -> Result<Zeroizing<Vec<u8>>, Error>;

    /// Resolve the parsed recipients the backend can encrypt to, reading the
    /// backend's recipients index through `view`. The view is bound to the
    /// storage backend (so the liveness guard and the actual read share the
    /// SAME owned root — no two-sources-of-truth) and exposes repo-relative
    /// file ops, so the backend needs nothing else to locate + parse its index.
    /// A future GPG backend resolves fingerprint recipients through its own
    /// keyring here.
    ///
    /// Returns an empty list for a genuinely-missing index (an uninitialized
    /// store) — matching gopass, so setup can proceed.
    ///
    /// # Errors
    ///
    /// `StoreError` for a tampered index (non-regular file) or a missing
    /// configured checkout; `IoError` on a metadata failure; `StoreError` for a
    /// non-UTF-8 index.
    async fn list_recipients(&self, view: &dyn RepoFileView) -> Result<Vec<Recipient>, Error>;

    /// Encrypt `plaintext` to every recipient in the store's index plus the
    /// identity's own recipient (gopass `ensureOurKeyID`), reading the index
    /// through `view`. `identity` is the operational (already-unlocked) identity
    /// bytes — the caller supplies the cached/plaintext form, so no passphrase.
    ///
    /// # Errors
    ///
    /// See [`encrypt_to_recipients`] and [`Self::list_recipients`].
    async fn encrypt(
        &self,
        plaintext: &[u8],
        identity: &[u8],
        view: &dyn RepoFileView,
    ) -> Result<Vec<u8>, Error>;

    /// Decrypt `ciphertext` with `identity` (the operational, unlocked identity
    /// bytes — native x25519, an unencrypted SSH PEM, or a plaintext key). No
    /// passphrase: the caller unlocks encrypted identities ahead of time.
    ///
    /// # Errors
    ///
    /// See [`decrypt_bytes`] — `InvalidIdentity`, `DecryptFailed`.
    async fn decrypt(&self, ciphertext: &[u8], identity: &[u8]) -> Result<Vec<u8>, Error>;

    /// Validate `passphrase` against an identity without producing output.
    /// Used by the biometric-enable flow to reject a wrong passphrase before
    /// sealing it. Identities with no passphrase layer succeed with any value.
    /// The KDF (SSH bcrypt, GPG S2K) is blocking work, so this runs on a
    /// blocking thread.
    ///
    /// # Errors
    ///
    /// `WrongPassphrase` if the identity is passphrase-protected and
    /// `passphrase` is wrong, `InvalidIdentity` if it can't be parsed.
    async fn validate_identity_passphrase(
        &self,
        identity_bytes: &[u8],
        passphrase: &str,
    ) -> Result<(), Error>;

    /// Derive the canonical recipient string from an identity — the age
    /// bech32/SSH public-key string for the age backend, the gopass recipient id
    /// (`0x` + long key id) for a GPG backend. Pure CPU op — synchronous.
    ///
    /// # Errors
    ///
    /// `InvalidIdentity` for an unparseable / unsupported identity,
    /// `IdentityEncrypted` for an encrypted SSH key with no passphrase,
    /// `PostQuantumNotSupported` / `PluginIdentityNotSupported` for the
    /// recognized-but-unsupported variants.
    fn identity_recipient(&self, identity: &str, passphrase: Option<&str>)
    -> Result<String, Error>;

    /// True iff `identity_bytes` needs a passphrase to unlock — an encrypted SSH
    /// key today; an S2K-protected GPG key once `GpgBackend` lands. Pure CPU op
    /// — synchronous. See [`age::is_ssh_identity_encrypted`] for the age impl.
    fn identity_requires_passphrase(&self, identity_bytes: &[u8]) -> bool;

    /// Is `identity` a recipient of the store whose recipients `view` reads?
    /// **Tri-state** — the membership question is not always answerable:
    ///
    /// - `Ok(true)` — the identity is definitively one of the store's recipients.
    /// - `Ok(false)` — the identity is definitively NOT a recipient.
    /// - `Err(_)` — membership could not be determined (the recipient pool is
    ///   incomplete / unreadable). Surfaced as a distinct "repo looks incomplete"
    ///   error rather than a silent allow, per the GPG setup design.
    ///
    /// The age backend compares the derived recipient string against the parsed
    /// `.age-recipients` (binary — every recipient is self-describing). The GPG
    /// backend resolves each `.gpg-id` token through its `.public-keys/<token>`
    /// pubkey by primary fingerprint, because a token may be a long key id OR a
    /// full fingerprint (a naive string compare would false-reject full-fp
    /// stores). `passphrase` is the age backend's recipient-derivation passphrase
    /// (needed for an encrypted SSH identity); GPG ignores it — the fingerprint is
    /// public-packet data.
    ///
    /// # Errors
    ///
    /// `InvalidIdentity` if the identity can't be parsed; `StoreError`/I/O if the
    /// recipient pool can't be read (the GPG "repo looks incomplete" case).
    async fn identity_is_recipient(
        &self,
        identity: &str,
        passphrase: Option<&str>,
        view: &dyn RepoFileView,
    ) -> Result<bool, Error>;
}

/// The age crypto backend — the sole [`CryptoBackend`] implementation.
///
/// Stateless: every operation is a pure function of its arguments, so the unit
/// struct carries no configuration. The loaded identity and recipient set are
/// held by [`crate::store::Store`], not the backend; bytes flow through each
/// call. All blocking work (encrypt/decrypt, scrypt, the SSH KDF) is wrapped in
/// `spawn_blocking` inside the impl, so callers see a plain `Result`.
#[derive(Debug, Default, Clone, Copy)]
pub struct AgeBackend;

#[async_trait]
impl CryptoBackend for AgeBackend {
    // Each method delegates to the age free fn of the same name (re-exported
    // into this module by `pub use age::*`). A bare call resolves to the free
    // fn, NOT this trait method — methods need a `self.` receiver — so these
    // are plain delegation, not recursion. Sync CPU work is wrapped in
    // `spawn_blocking`.

    fn profile(&self) -> CryptoProfile {
        CryptoProfile {
            backend_kind: BackendKind::Age,
            secret_extension: SecretExt::AGE,
            recipients_filename: RECIPIENTS_FILE,
            public_keys_dir: None,
        }
    }

    async fn unlock_identity(
        &self,
        at_rest: &[u8],
        passphrase: &str,
    ) -> Result<Zeroizing<Vec<u8>>, Error> {
        let itype = classify_identity(at_rest);
        if itype == IdentityType::AgeEncrypted {
            let passphrase = Zeroizing::new(passphrase.to_string());
            let at_rest = at_rest.to_vec();
            spawn_blocking(time_unlock(move || decrypt_identity(&passphrase, &at_rest)))
                .await?
                .map(Zeroizing::new)
        } else if matches!(itype, IdentityType::SshEd25519 | IdentityType::SshRsa) {
            // Decrypt the SSH key to an unencrypted PEM; the bcrypt KDF is
            // blocking work. This cached form is what the decrypt path consumes
            // via age's no-KDF `Unencrypted` variant.
            let pw = Zeroizing::new(passphrase.to_string());
            let at_rest = at_rest.to_vec();
            let pem = spawn_blocking(time_unlock(move || {
                let raw = str::from_utf8(&at_rest).map_err(|_| {
                    Error::new(
                        ErrorCode::InvalidIdentity,
                        "SSH identity is not valid UTF-8",
                    )
                })?;
                crate::ssh::to_unencrypted_pem(raw, &pw)
            }))
            .await??;
            Ok(Zeroizing::new(pem.as_str().as_bytes().to_vec()))
        } else {
            // Plaintext / unencrypted — already operational.
            Ok(Zeroizing::new(at_rest.to_vec()))
        }
    }

    async fn list_recipients(&self, view: &dyn RepoFileView) -> Result<Vec<Recipient>, Error> {
        let recipients_filename = self.profile().recipients_filename;
        // Absent index → empty (uninitialized store); every other guard failure
        // (tampered index, missing checkout, I/O error) surfaces as a hard error.
        // The guard runs behind the backend, so the root it lstat's matches the
        // root the actual read uses (no per-op `local_path` vs owned-root gap).
        if let FilePresence::Present = view.file_liveness(recipients_filename).await? {
            let bytes = view.read(recipients_filename).await?;
            // Propagate a non-UTF-8 index as a hard error: parsing `""` → empty
            // set would `ensureOurKeyID` to only our key and silently drop every
            // other recipient on the next encrypt.
            let content = str::from_utf8(&bytes).map_err(|e| {
                Error::new(
                    ErrorCode::StoreError,
                    format!("recipients index is not valid UTF-8: {e}"),
                )
            })?;
            Ok(parse_recipients(content))
        } else {
            Ok(Vec::new())
        }
    }

    async fn encrypt(
        &self,
        plaintext: &[u8],
        identity: &[u8],
        view: &dyn RepoFileView,
    ) -> Result<Vec<u8>, Error> {
        // Recipients: everyone in the index, plus our own key (ensureOurKeyID).
        let mut recipients: Vec<String> = self
            .list_recipients(view)
            .await?
            .into_iter()
            .map(|r| r.public_key)
            .collect();
        let identity_str = str::from_utf8(identity)
            .map_err(|_| Error::new(ErrorCode::InvalidIdentity, "Identity is not valid UTF-8"))?;
        let our_recipient = self.identity_recipient(identity_str, None)?;
        if !recipients.iter().any(|r| r == &our_recipient) {
            recipients.push(our_recipient);
        }
        // Wrap the secret copy in `Zeroizing` (scrubbed on drop) and run the
        // blocking age encrypt off the async thread.
        let plaintext = Zeroizing::new(plaintext.to_vec());
        spawn_blocking(move || encrypt_to_recipients(&plaintext, &recipients)).await?
    }

    async fn decrypt(&self, ciphertext: &[u8], identity: &[u8]) -> Result<Vec<u8>, Error> {
        // The caller (Store::get_identity_bytes) supplies the unlocked identity,
        // so no passphrase. Wrap secret copies in `Zeroizing` and run the
        // blocking age decrypt off the async thread.
        let ciphertext = ciphertext.to_vec();
        let identity = Zeroizing::new(identity.to_vec());
        spawn_blocking(move || decrypt_bytes(&ciphertext, &identity, None)).await?
    }

    async fn validate_identity_passphrase(
        &self,
        identity_bytes: &[u8],
        passphrase: &str,
    ) -> Result<(), Error> {
        let identity_bytes = Zeroizing::new(identity_bytes.to_vec());
        let passphrase = Zeroizing::new(passphrase.to_string());
        spawn_blocking(move || validate_ssh_key_passphrase(&identity_bytes, &passphrase)).await?
    }

    fn identity_recipient(
        &self,
        identity: &str,
        passphrase: Option<&str>,
    ) -> Result<String, Error> {
        crate::recipient::identity_to_recipient(identity, passphrase)
    }

    fn identity_requires_passphrase(&self, identity_bytes: &[u8]) -> bool {
        is_ssh_identity_encrypted(identity_bytes)
    }

    async fn identity_is_recipient(
        &self,
        identity: &str,
        passphrase: Option<&str>,
        view: &dyn RepoFileView,
    ) -> Result<bool, Error> {
        // Every age recipient is self-describing, so a string compare against the
        // parsed index is authoritative (binary — no "incomplete pool" case).
        let derived = self.identity_recipient(identity, passphrase)?;
        let recipients = self.list_recipients(view).await?;
        Ok(recipients.iter().any(|r| r.public_key == derived))
    }
}

#[cfg(test)]
mod tests {
    use super::BackendKind;

    /// `as_str()` must stay in sync with `#[serde(rename_all = "lowercase")]` —
    /// the export manifest and error messages rely on the wire string, and a
    /// future variant or attr change must not silently drift.
    #[test]
    fn as_str_matches_serde_lowercase() {
        for kind in [BackendKind::Age, BackendKind::Gpg] {
            let ser = serde_json::to_value(kind).unwrap();
            assert_eq!(ser.as_str().unwrap(), kind.as_str());
        }
    }

    #[test]
    fn default_is_age() {
        assert_eq!(BackendKind::default(), BackendKind::Age);
    }

    #[test]
    fn rejects_uppercase_variant_string() {
        // rename_all = "lowercase": the wire form is "age"/"gpg", so "Age"/"Gpg"
        // (the Rust variant names) must NOT deserialize.
        serde_json::from_str::<BackendKind>("\"Age\"")
            .expect_err("uppercase variant string must not deserialize");
    }
}

<!--
Feature-level threat model for age encryption. Complements docs/SECURITY.md. Living.
-->

# 003 — age encryption: threat model

## Assets & trust boundary

The age identity (classic, hybrid or SSH private key) — whoever holds it decrypts the store. The
decrypted secret is handled per `001/security.md`. Trust boundaries: the age-plugin subprocess (for
plugin recipients) and process memory.

## Identity in memory

Decrypted content uses `Zeroizing<String>`, wiped after use (system-wide — see `docs/SECURITY.md`).
The identity cache lifetime follows AutoLock (`007/security.md`): in Immediate mode the identity is
decrypted per operation and wiped right after; Idle/Never keep it cached for the session. A failed
op also clears the cache.

## age-plugin subprocess trust boundary

Plugin recipients (e.g. `age1yubikey1...` from age-plugin-yubikey) are encrypted to by spawning the
user-installed `age-plugin-<name>` subprocess; only age file keys/stanzas cross its stdio protocol —
no secret reaches the WebView. This is the same trust boundary the `age` CLI and gopass already
assume: the user trusts the binary they installed. A missing binary surfaces as `PluginUnavailable`,
not a silent write failure. Desktop only — Android can't run such a binary.

## Import and writes

An encrypted age identity file must contain a single native identity. SSH and OpenPGP use their own
protection; stripping an age wrapper from one of those keys would lose that protection at save.
Removing or replacing an identity invalidates any pending verification. A write must account for
every non-comment recipient line, even if the list view can only display recognized keys.

## Hybrid age keys

Use native [age](https://c2sp.org/age) hybrid recipients (`age1pq1…`) and identities
(`AGE-SECRET-KEY-PQ-1…`). The library handles ML-KEM-768 + X25519 and validates the stanza. Never
invoke a plugin for a malformed native PQ key. Encryption requires compatible recipient labels:
adding a classic recipient would let that key alone recover the same file key, so the whole write
must fail. Reading a file with a hybrid identity does not certify every recipient was hybrid.

Selecting PQ for a new store does not protect old ciphertext in history, change SSH transport or
signatures, or enable hardware-plugin identities. A plugin identity remains a recognized but
unsupported key type.

## Error sanitization

Errors carry codes/generic descriptions only, never secrets (system-wide rule).

## Cross-references

- Hardware-key identity abstraction (shared reshape with 004): `prd.md` §5.

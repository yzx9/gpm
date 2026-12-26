---
pm: Zexin Yuan
created: 2026-07-15
revision: 2
scope: age
---

# 003 — age Encryption

> Status: Partial · Last verified: 2026-12-26 · Related: A001. Hardware-key decryption is pending.

## 1. Introduction

The default encryption: age. An age identity or an SSH private key serves as the decryption
identity, the passphrase can be held behind biometrics, and a hardware key like a YubiKey is another
decryption identity (in flight). No system GPG needed; works on Android.

## 2. Motivation / Objective

No system-GPG dependency, Android-usable; age is gopass's modern default; and a hardware key keeps
the master key from being extracted.

## 3. Use Cases

- **Jordan** is on age by default — the identity is their age identity, or an SSH private key they
  already keep in their dotfiles; after entering the passphrase once, they switch to fingerprint
  unlock. They very much want to decrypt with a YubiKey, so the key never leaves the hardware (in
  flight). They can use a post-quantum (PQ) age identity across gopass and gpm. For unsupported
  plugin identities they want a clear explanation, not a parse error.
- **Casey** never sees age — at vault setup they set a passphrase, and from then on it's fingerprint
  unlock. They won't engage with identities, let alone hardware keys.

## 4. Key Aspects

### Product Design

- The identity is the key that decrypts your vault; the passphrase protects the identity, and App
  Lock protects the whole app. "Recognized" and "decryptable" are two different things — an
  unsupported key is not a parse failure.

### Functionality

- Generate or import native age keys (classic X25519 or hybrid ML-KEM-768 + X25519), protect them
  with a passphrase, and read and write entries. SSH keys remain supported.
- Encrypt to plugin recipients on desktop; recognize but do not decrypt with plugin identities.

### Compatibility

- Classic age stays the default for older clients. Hybrid keys require PQ support on every client.
  Do not mix classic and PQ recipients on writes or automatically migrate existing stores.

### Interactive

- Unlock flow; fingerprint first, passphrase folded away; pasted identities are masked.

### Adaptive

- Plugin keys need a subprocess that runs on desktop but can't run on Android — so there it surfaces
  a clear error. Native hybrid keys need no plugin.

### Security

See <./security.md>.

### Reliability

- A missing binary or unsupported key type produces a clear error rather than failing silently; a
  passphrase-protected SSH private key can be retried on failure.

## 5. Open Questions & Key Decisions

- How to settle the abstraction for hardware-key identities.

## 6. Roadmap

- **Shipped:** classic and hybrid age, SSH decryption, passphrase + biometrics, plugin recipients.
- **Next:** plugin-identity decryption, native Android YubiKey.

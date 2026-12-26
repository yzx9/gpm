// SPDX-FileCopyrightText: 2026 Zexin Yuan <gpm@yzx9.xyz>
//
// SPDX-License-Identifier: MIT OR Apache-2.0

// API-surface lints (missing_docs, pedantic, …) target library code; tests opt out.
#![allow(
    missing_docs,
    unused_qualifications,
    trivial_casts,
    trivial_numeric_casts,
    clippy::pedantic,
    clippy::indexing_slicing
)]

//! Recipient handling in the age encryption pipeline, from `AgeBackend` to `Store::set`.

mod common;

use rustpass::crypto::{AgeBackend, CryptoBackend, generate_pq_age_identity};
use rustpass::storage::{GitStorage, RepoFiles};
use rustpass::{GitAuth, Store};

use common::{TEST_RECIPIENTS_FILE, generate_test_keypair};

#[tokio::test]
async fn set_never_drops_ssh_or_unrecognized_recipients() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path().to_path_buf(), None);
    let key = generate_pq_age_identity();
    store
        .create_store(None, &GitAuth::None, &key.recipient)
        .await
        .unwrap();
    store
        .save_identity(key.identity.as_str(), None)
        .await
        .unwrap();
    let repo = dir.path().join("repo");
    let index = repo.join(TEST_RECIPIENTS_FILE);
    let entry = repo.join("entry.age");
    let base = format!("# Team\n\n{} # me\n", key.recipient);
    std::fs::write(&index, &base).unwrap();
    store.set("entry", b"original").await.unwrap();
    let original = std::fs::read(&entry).unwrap();

    let data = "AAAAC3NzaC1lZDI1NTE5AAAAIHsKLqeplhpW+uObz5dvMgjz1OxfM/XXUB+VHtZ6isGN";
    for separator in ["   ", "\t"] {
        let line = format!("ssh-ed25519{separator}{data}\tAlice Smith");
        std::fs::write(&index, format!("{base}{line}\n")).unwrap();
        let recipients = store.list_recipients().await.unwrap();
        assert_eq!(recipients.len(), 2);
        assert_eq!(recipients[1].public_key, format!("ssh-ed25519 {data}"));
        assert_eq!(recipients[1].comment.as_deref(), Some("Alice Smith"));
        let err = store.set("entry", b"replacement").await.unwrap_err();
        assert_eq!(err.code, "INVALID_IDENTITY");
        assert!(err.message.contains("cannot be mixed"));
        assert_eq!(std::fs::read(&entry).unwrap(), original);
    }

    for line in ["unknown-recipient", "ssh-ed25519 invalid"] {
        std::fs::write(&index, format!("{base}{line}\n")).unwrap();
        assert_eq!(store.list_recipients().await.unwrap().len(), 1);
        let err = store.set("entry", b"replacement").await.unwrap_err();
        assert_eq!(err.code, "INVALID_IDENTITY");
        assert!(!err.message.contains(line));
        assert_eq!(std::fs::read(&entry).unwrap(), original);
    }
}

/// `encrypt` adds the identity's own recipient when the recipients index omits
/// it (ensureOurKeyID), so the writer can always decrypt what it wrote — even
/// against an index that lists only other keys. This is the safety net that
/// keeps a new contributor's local write readable by them when the shared index
/// hasn't been updated with their key yet.
#[tokio::test]
async fn encrypt_ensures_our_recipient_when_absent_from_index() {
    let (our_identity, our_recipient) = generate_test_keypair();
    let (_other_identity, other_recipient) = generate_test_keypair();

    // The index lists ONLY the other recipient — ours is deliberately absent.
    let index = format!("{other_recipient}\n");
    assert!(
        !index.contains(&our_recipient),
        "fixture: our recipient must NOT be in the index"
    );

    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(TEST_RECIPIENTS_FILE), index).unwrap();

    let backend = AgeBackend;
    let storage = GitStorage::new(dir.path());
    let view = RepoFiles::new(&storage);

    let plaintext = b"the-package-password";
    let ciphertext = backend
        .encrypt(plaintext, our_identity.as_bytes(), &view)
        .await
        .expect("encrypt must succeed against a valid recipients index");

    // We were absent from the index, yet we can decrypt — ensureOurKeyID added us.
    let decrypted = backend
        .decrypt(&ciphertext, our_identity.as_bytes())
        .await
        .expect("the writer must always be able to decrypt what it wrote");
    assert_eq!(decrypted.as_slice(), plaintext);
}

/// `list_recipients` reads + parses the backend's recipients index through the
/// view, and returns empty for a genuinely-missing index (uninitialized store).
#[tokio::test]
async fn list_recipients_round_trips_and_treats_missing_as_empty() {
    let backend = AgeBackend;

    // Missing index → empty (uninitialized store).
    let dir = tempfile::tempdir().unwrap();
    let storage = GitStorage::new(dir.path());
    let view = RepoFiles::new(&storage);
    let got = backend
        .list_recipients(&view)
        .await
        .expect("missing index is an uninitialized store, not an error");
    assert!(got.is_empty(), "missing index must read as empty");

    // Present index → parsed. The round-trip back through encrypt/decrypt above
    // already exercises the parsed-recipients path; here we just confirm count.
    let (_id, recipient) = generate_test_keypair();
    std::fs::write(
        dir.path().join(TEST_RECIPIENTS_FILE),
        format!("{recipient}\n"),
    )
    .unwrap();
    let got = backend
        .list_recipients(&view)
        .await
        .expect("valid index parses");
    assert_eq!(got.len(), 1, "one recipient line → one parsed recipient");
}

/// A non-UTF-8 recipients index is a hard error, not an empty set. Parsing the
/// invalid bytes as empty would `ensureOurKeyID` to only our key and silently
/// drop every other recipient on the next encrypt — exactly the shrink the
/// guard exists to prevent.
#[tokio::test]
async fn list_recipients_rejects_non_utf8_index() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join(TEST_RECIPIENTS_FILE),
        b"age1abc\n\xff\xfe\n",
    )
    .unwrap();
    let backend = AgeBackend;
    let storage = GitStorage::new(dir.path());
    let view = RepoFiles::new(&storage);
    let err = backend
        .list_recipients(&view)
        .await
        .expect_err("non-UTF-8 index must be a hard error");
    assert_eq!(
        err.code, "STORE_ERROR",
        "non-UTF-8 index must not read as empty"
    );
}

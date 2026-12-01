// SPDX-FileCopyrightText: 2026 Zexin Yuan <gpm@yzx9.xyz>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Check the unlock diagnostics using a sealed, passphrase-encrypted test identity.

use std::sync::Mutex;

use log::{LevelFilter, Log, Metadata, Record};
use rustpass::{Config, RepoConfig, Store};

struct Capture(Mutex<Vec<String>>);

impl Log for Capture {
    fn enabled(&self, meta: &Metadata<'_>) -> bool {
        matches!(
            meta.target(),
            "rustpass::store::identity" | "rustpass::crypto"
        )
    }

    fn log(&self, record: &Record<'_>) {
        if self.enabled(record.metadata()) {
            self.0.lock().unwrap().push(record.args().to_string());
        }
    }

    fn flush(&self) {}
}

#[tokio::test]
async fn unlock_reports_only_kind_and_durations_at_debug() {
    static LOG: Capture = Capture(Mutex::new(Vec::new()));
    log::set_logger(&LOG).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let config = Config::new(dir.path().to_owned(), Some([42; 32]));
    let store = Store::new(dir.path().to_owned(), Some([42; 32]));
    store
        .save_repo_config_locked(&RepoConfig::default())
        .await
        .unwrap();
    store.resolve_crypto().await.unwrap();
    let identity = rustpass::crypto::generate_age_identity();
    config
        .save_identity(identity.identity.as_bytes(), Some("test-only"))
        .await
        .unwrap();

    log::set_max_level(LevelFilter::Info);
    store.unlock("test-only").await.unwrap();
    assert!(LOG.0.lock().unwrap().is_empty());
    store.lock();
    log::set_max_level(LevelFilter::Debug);
    store.unlock("test-only").await.unwrap();

    let lines = LOG.0.lock().unwrap();
    let [worker, store] = lines.as_slice() else {
        panic!("expected worker and store diagnostics");
    };
    assert_durations(
        worker,
        "identity: unlock worker ",
        &["queue_ms=", "decrypt_ms="],
    );
    assert_durations(
        store,
        "identity: unlock timing identity_kind=AgeEncrypted ",
        &["read_ms=", "unseal_ms=", "total_ms="],
    );
}

fn assert_durations(line: &str, prefix: &str, names: &[&str]) {
    let mut fields = line.strip_prefix(prefix).unwrap().split_whitespace();
    for &name in names {
        let millis = fields.next().unwrap().strip_prefix(name).unwrap();
        assert!(millis.parse::<u128>().is_ok());
    }
    assert!(fields.next().is_none());
}

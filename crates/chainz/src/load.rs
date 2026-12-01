//! Loading the store for a command: `chainz-core` queues notices
//! (migration, tightened permissions) and the bin prints them on stderr.
//! Also the recorded endpoint health (`chainz-rpc`'s [`HealthStore`]: a
//! file read, no runtime and no sockets), which `ls` shows.

use crate::ui;
use anyhow::Result;
use chainz_core::{Chainz, LoadMode, StorePaths, paths};
use chainz_rpc::HealthStore;

/// Load the config (strict), migrating v1 on first run.
pub fn open() -> Result<Chainz> {
    with_notices(Chainz::open()?)
}

/// Load leniently (`doctor`, `edit`): an invalid config still loads.
pub fn open_lenient() -> Result<Chainz> {
    with_notices(Chainz::open_at(StorePaths::resolve()?, LoadMode::Lenient)?)
}

/// Load the config (strict) for a command that shows later notices itself
/// (`top`'s dashboard holds the terminal): the notices of loading print on
/// stderr now, later ones queue on the store.
pub fn open_queued() -> Result<Chainz> {
    Ok(queued(Chainz::open()?))
}

/// Print the notices `chainz` holds; leave later ones queued.
fn queued(chainz: Chainz) -> Chainz {
    for notice in chainz.take_notices() {
        ui::notice(&notice);
    }
    chainz
}

/// Print `chainz`'s notices on stderr as they happen.
fn with_notices(mut chainz: Chainz) -> Result<Chainz> {
    chainz.set_notice_sink(ui::notice);
    Ok(chainz)
}

/// The state directory (endpoint health history, capability tags), or
/// `None` with a warning on stderr when there is none.
pub fn state_dir() -> Option<std::path::PathBuf> {
    paths::state_dir()
        .map_err(|e| {
            eprintln!(
                "{}",
                ui::ERR.warn(&format!("no endpoint health history: {e:#}"))
            );
        })
        .ok()
}

/// The persisted endpoint health store. When it can't be read, that is
/// said on stderr and an empty store is used (one that still saves, when
/// there is a state directory).
pub fn health_store() -> HealthStore {
    let Some(dir) = state_dir() else {
        return HealthStore::empty();
    };
    HealthStore::load(&dir).unwrap_or_else(|e| {
        eprintln!(
            "{}",
            ui::ERR.warn(&format!("could not read the endpoint health history: {e}"))
        );
        HealthStore::new(&dir)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `top`'s dashboard shows a write's notices in its footer: they must
    /// queue, not print over the screen.
    #[test]
    fn a_queued_store_keeps_later_notices() {
        let dir = tempfile::tempdir().unwrap();
        let paths = StorePaths::in_dir(dir.path().to_path_buf());
        let mut chainz = queued(Chainz::open_at(paths.clone(), LoadMode::Strict).unwrap());
        // A v1 config that appears after loading is migrated by the next
        // write, which says so.
        let v1 = r#"{"chains": [{"name": "Local Dev", "chain_id": 31337,
            "rpc_urls": ["http://127.0.0.1:8545"], "selected_rpc": "http://127.0.0.1:8545"}]}"#;
        std::fs::write(dir.path().join("config.json"), v1).unwrap();
        chainz.transact(|tx| tx.set_var("X", "1")).unwrap();
        let notices = chainz.take_notices();
        assert!(
            notices.iter().any(|n| !n.is_warning()),
            "the migration notice queued: {notices:?}"
        );
    }
}

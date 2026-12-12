//! The key from a file (`STILEBASE_KEY_FILE`): read again every 30 s while no key works and every 60 s otherwise, and
//! at once when Stilebase refuses the key, so a key filled in after start, or changed after **Rotate**, is used within
//! a minute without a restart. The file's content never reaches a log.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::gate::{Gate, KeyState};
use crate::signing::{parse_site_key, SiteKey};

/// The waits between reads: while no key works, and while one does.
pub const WITHOUT_KEY: Duration = Duration::from_secs(30);
pub const WITH_KEY: Duration = Duration::from_secs(60);
/// After a refusal, the file isn't read again sooner than this (every request could be refused).
const AFTER_REFUSAL: Duration = Duration::from_secs(5);

/// The key in the file, or why there's none (never the content).
pub fn read_key(path: &Path) -> Result<SiteKey, &'static str> {
    let text = std::fs::read_to_string(path).map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => {
            "STILEBASE_KEY_FILE doesn't exist yet: every request passes"
        }
        _ => "STILEBASE_KEY_FILE can't be read: every request passes",
    })?;
    if text.trim().is_empty() {
        return Err("STILEBASE_KEY_FILE is empty: every request passes");
    }
    parse_site_key(&text)
        .ok_or("STILEBASE_KEY_FILE doesn't hold a site key (sbk_…): every request passes")
}

/// A key in use is dropped only after this many failed reads in a row (a file rewritten in place can be read empty
/// for a moment), each this long after the last.
const FAILED_READS: u32 = 3;
const RETRY_FAILED: Duration = Duration::from_secs(5);

/// Follows the key file while the gate runs.
pub async fn follow(gate: Arc<Gate>, path: PathBuf, without: Duration, with: Duration) {
    let mut in_use = false;
    let mut failed = 0;
    loop {
        let read = read_key(&path);
        let wait = match read {
            Ok(key) => {
                failed = 0;
                if gate.set_key(Some(key)) {
                    tracing::info!("the site key from STILEBASE_KEY_FILE is in use");
                }
                in_use = true;
                if gate.status().key == KeyState::Refused {
                    without
                } else {
                    with
                }
            }
            Err(problem) if in_use && failed + 1 < FAILED_READS => {
                failed += 1;
                gate.report(&format!(
                    "{problem} (read again soon; the key in use stays meanwhile)"
                ));
                RETRY_FAILED
            }
            Err(problem) => {
                gate.report(problem);
                gate.set_key(None);
                in_use = false;
                failed = 0;
                without
            }
        };
        tokio::select! {
            () = tokio::time::sleep(wait) => {}
            () = gate.refused.notified() => tokio::time::sleep(AFTER_REFUSAL.min(wait)).await,
        }
    }
}

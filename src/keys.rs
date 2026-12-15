//! The key from a file (`STILEBASE_KEY_FILE`) or from AWS Secrets Manager (`STILEBASE_KEY_SECRET_ARN`): read again
//! every 30 s while no key works and every 60 s otherwise, and at once when Stilebase refuses the key, so a key filled
//! in after start, or changed after **Rotate**, is used within a minute without a restart. Its content never reaches
//! a log.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crate::config::KeySource;
use crate::gate::{Gate, KeyState};
use crate::install::{parse_key, Key};
use crate::secrets::SecretReader;

/// The first read, before requests are taken, at most this long: past it they're taken and the read goes on.
pub const FIRST_READ: Duration = Duration::from_secs(3);
/// The waits between reads: while no key works, and while one does.
pub const WITHOUT_KEY: Duration = Duration::from_secs(30);
pub const WITH_KEY: Duration = Duration::from_secs(60);
/// After a refusal, the key isn't read again sooner than this (every request could be refused).
const AFTER_REFUSAL: Duration = Duration::from_secs(5);
/// A key in use is dropped only after this many failed reads in a row (a file rewritten in place can be read empty
/// for a moment, Secrets Manager can be briefly unreachable), each this long after the last.
const FAILED_READS: u32 = 3;
const RETRY_FAILED: Duration = Duration::from_secs(5);

/// Where the key is read from.
pub enum Reader {
    File(PathBuf),
    Secret(SecretReader),
}

impl Reader {
    pub async fn new(source: &KeySource) -> Reader {
        match source {
            KeySource::File(path) => Reader::File(path.clone()),
            KeySource::Secret { arn, region } => {
                Reader::Secret(SecretReader::new(arn, region).await)
            }
        }
    }

    fn name(&self) -> &'static str {
        match self {
            Reader::File(_) => "STILEBASE_KEY_FILE",
            Reader::Secret(_) => "STILEBASE_KEY_SECRET_ARN",
        }
    }

    /// The key, or why there's none (never the content), and whether that's about the key itself: a secret that
    /// can't be reached (unreachable, throttled, credentials) says nothing about it.
    pub async fn read(&self) -> Result<Key, (String, bool)> {
        self.read_text()
            .await
            .map_err(|(problem, definite)| (format!("{problem}: every request passes"), definite))
    }

    async fn read_text(&self) -> Result<Key, (String, bool)> {
        let text = match self {
            Reader::File(path) => {
                std::fs::read_to_string(path).map_err(|error| match error.kind() {
                    std::io::ErrorKind::NotFound => {
                        ("STILEBASE_KEY_FILE doesn't exist yet".to_string(), true)
                    }
                    // out of open files (a flood past the gate's ceiling): says nothing of the key, which stays
                    _ if crate::limits::out_of_files(&error) => (
                        "STILEBASE_KEY_FILE can't be read now: the gate is out of open files"
                            .to_string(),
                        false,
                    ),
                    _ => ("STILEBASE_KEY_FILE can't be read".to_string(), true),
                })?
            }
            Reader::Secret(secret) => secret
                .read()
                .await
                .map_err(|unread| (unread.problem.to_string(), unread.definite))?,
        };
        if text.trim().is_empty() {
            return Err((format!("{} is empty", self.name()), true));
        }
        parse_key(&text).ok_or_else(|| {
            (
                format!(
                    "{} doesn't hold a site key (sbk_…) or an install key (sbi_…)",
                    self.name()
                ),
                true,
            )
        })
    }
}

/// Reads the key once, before the gate takes requests: none passes for want of a key the file or secret holds.
/// Whether it set one.
pub async fn first_read(gate: &Arc<Gate>, reader: &Reader) -> bool {
    match reader.read().await {
        Ok(key) => {
            gate.set_key(Some(key));
            true
        }
        Err(_) => false,
    }
}

/// Follows the key while the gate runs.
pub async fn follow(gate: Arc<Gate>, reader: Arc<Reader>, without: Duration, with: Duration) {
    follow_from(gate, reader, without, with, false).await;
}

/// Follows the key after a first read: `in_use`, that read set one, so the next read is a while away and a failure
/// then is followed as for any key in use (never dropping it at once).
pub async fn follow_from(
    gate: Arc<Gate>,
    reader: Arc<Reader>,
    without: Duration,
    with: Duration,
    in_use: bool,
) {
    let mut in_use = in_use;
    let mut failed = 0;
    if in_use {
        tokio::select! {
            () = tokio::time::sleep(with) => {}
            () = gate.refused.notified() => tokio::time::sleep(AFTER_REFUSAL.min(with)).await,
        }
    }
    loop {
        let wait = match reader.read().await {
            Ok(key) => {
                failed = 0;
                if gate.set_key(Some(key)) {
                    tracing::info!("the key from {} is in use", reader.name());
                }
                in_use = true;
                if gate.status().key == KeyState::Refused {
                    without
                } else {
                    with
                }
            }
            // a secret that can't be reached keeps the key in use however long it lasts: an outage of Secrets
            // Manager never lets agents through
            Err((problem, false)) if in_use => {
                gate.report(&format!(
                    "{problem} (read again soon; the key in use stays meanwhile)"
                ));
                RETRY_FAILED
            }
            Err((problem, _)) if in_use && failed + 1 < FAILED_READS => {
                failed += 1;
                gate.report(&format!(
                    "{problem} (read again soon; the key in use stays meanwhile)"
                ));
                RETRY_FAILED
            }
            Err((problem, _)) => {
                gate.report(&problem);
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

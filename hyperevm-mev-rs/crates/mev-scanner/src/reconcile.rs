//! Durable progress for the external liquidation audit. Each pool owns its range.
//! Commit the event data before the checkpoint. A crash between them can replay
//! a range, so consumers deduplicate by (transactionHash, logIndex).
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::rpc::EthLog;

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Coverage {
    pub protocol: String,
    pub start_block: u64,
    pub next_block: u64,
    pub safe_head: u64,
    pub updated_ms: i64,
    pub retrying: bool,
}

impl Coverage {
    pub fn begin(path: &Path, name: &str, head: u64, span: u64) -> Result<Self> {
        let mut state = match fs::read(path) {
            Ok(bytes) => serde_json::from_slice::<Self>(&bytes)
                .with_context(|| format!("invalid audit checkpoint {}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let start = head.saturating_sub(span.min(3000)).saturating_add(1);
                Self {
                    protocol: name.into(),
                    start_block: start,
                    next_block: start,
                    safe_head: head,
                    updated_ms: 0,
                    retrying: false,
                }
            }
            Err(e) => return Err(e.into()),
        };
        ensure!(state.next_block >= state.start_block, "invalid audit range");
        // Persist even the very first request before querying the provider.
        state.safe_head = state.safe_head.max(head);
        state.retrying = state.next_block <= state.safe_head;
        state.save(path)?;
        Ok(state)
    }

    fn save(&mut self, path: &Path) -> Result<()> {
        self.updated_ms = chrono::Utc::now().timestamp_millis();
        let parent = path.parent().context("missing checkpoint directory")?;
        fs::create_dir_all(parent)?;
        let temp = path.with_extension("tmp");
        let mut f = File::create(&temp)?;
        serde_json::to_writer(&mut f, self)?;
        f.sync_all()?;
        fs::rename(temp, path)?;
        File::open(parent)?.sync_all()?;
        Ok(())
    }

    pub fn commit<T: Serialize>(
        &mut self,
        checkpoint: &Path,
        log: &Path,
        through: u64,
        rows: &[T],
    ) -> Result<()> {
        ensure!(through >= self.next_block && through <= self.safe_head, "invalid audit range");
        if !rows.is_empty() {
            let mut data = Vec::new();
            for r in rows {
                serde_json::to_writer(&mut data, r)?;
                data.push(b'\n');
            }
            let mut f = OpenOptions::new().create(true).append(true).read(true).open(log)?;
            // If a previous write was interrupted, isolate the truncated line.
            if f.metadata()?.len() > 0 {
                use std::io::{Read, Seek, SeekFrom};
                let mut last = [0];
                f.seek(SeekFrom::End(-1))?;
                f.read_exact(&mut last)?;
                if last != [b'\n'] {
                    f.write_all(b"\n")?;
                }
            }
            f.write_all(&data)?;
            f.sync_all()?;
        }
        self.next_block = through + 1;
        self.retrying = false;
        self.save(checkpoint)
    }
}

pub(super) fn checkpoint_path(log: &Path, pool: &[u8; 20]) -> PathBuf {
    log.with_extension(format!("{}.cursor.json", hex::encode(pool)))
}

pub(super) fn validate_log(
    log: &EthLog, pool: &str, topic: &str, from: u64, to: u64, expected_topics: usize, words: usize,
) -> Result<(u64, u64)> {
    let block = u64::from_str_radix(log.block_number.trim_start_matches("0x"), 16)?;
    let index = u64::from_str_radix(log.log_index.trim_start_matches("0x"), 16)?;
    ensure!(
        (from..=to).contains(&block) && log.address.eq_ignore_ascii_case(pool)
        && log.topics.len() == expected_topics && log.topics[0].eq_ignore_ascii_case(topic)
        && log.topics.iter().all(|s| mev_core::abi::parse_bytes32(s).is_ok())
        && mev_core::abi::parse_bytes32(&log.transaction_hash).is_ok()
        && hex::decode(log.data.trim_start_matches("0x"))?.len() == words * 32,
        "invalid liquidation event at block {block}"
    );
    Ok((block, index))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restart_retries_gaps_and_write_failure_does_not_advance() -> Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "mev-audit-{}-{}", std::process::id(), chrono::Utc::now().timestamp_micros()
        ));
        let log = dir.join("events.jsonl");
        let a = checkpoint_path(&log, &[1; 20]);
        let b = checkpoint_path(&log, &[2; 20]);
        // Pool A query failed. Pool B can advance even on an empty page.
        Coverage::begin(&a, "A", 1200, 500)?;
        Coverage::begin(&b, "B", 1200, 500)?.commit::<u8>(&b, &log, 1200, &[])?;
        let mut state = Coverage::begin(&a, "A", 2200, 500)?;
        assert_eq!(state.next_block, 701);
        assert_eq!(Coverage::begin(&b, "B", 2200, 500)?.next_block, 1201);
        assert!(state.commit(&a, &dir, 1200, &[1]).is_err());
        let mut retry = Coverage::begin(&a, "A", 2300, 500)?;
        assert_eq!(retry.next_block, 701);
        retry.commit(&a, &log, 1200, &[1])?;
        assert_eq!(Coverage::begin(&a, "A", 2400, 500)?.next_block, 1201);
        fs::write(&a, b"corrupt")?;
        assert!(Coverage::begin(&a, "A", 3000, 500).is_err());
        fs::remove_dir_all(dir)?;
        Ok(())
    }
}

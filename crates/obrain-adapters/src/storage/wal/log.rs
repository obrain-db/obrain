//! WAL log file management.

use super::WalRecord;
use obrain_common::types::{EpochId, TransactionId};
use obrain_common::utils::error::{Error, Result};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Checkpoint metadata stored in a separate file.
///
/// This file is written atomically (via rename) during checkpoint and read
/// during recovery to determine which WAL files can be skipped.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckpointMetadata {
    /// The epoch at which the checkpoint was taken.
    pub epoch: EpochId,
    /// The log sequence number at the time of checkpoint.
    pub log_sequence: u64,
    /// Timestamp of the checkpoint (milliseconds since UNIX epoch).
    pub timestamp_ms: u64,
    /// Transaction ID at checkpoint.
    pub transaction_id: TransactionId,
}

/// Name of the checkpoint metadata file.
const CHECKPOINT_METADATA_FILE: &str = "checkpoint.meta";

/// Durability mode for the WAL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DurabilityMode {
    /// Sync (fsync) after every commit for maximum durability.
    /// Slowest but safest.
    Sync,
    /// Batch sync - fsync periodically (e.g., every N ms or N records).
    /// Good balance of performance and durability.
    Batch {
        /// Maximum time between syncs in milliseconds.
        max_delay_ms: u64,
        /// Maximum records between syncs.
        max_records: u64,
    },
    /// Adaptive sync - background thread adjusts timing based on flush duration.
    ///
    /// Unlike `Batch` which checks thresholds inline, `Adaptive` spawns a
    /// dedicated flusher thread that maintains consistent flush cadence
    /// regardless of disk speed. Use [`AdaptiveFlusher`](super::AdaptiveFlusher)
    /// to manage the background thread.
    ///
    /// The WAL itself only buffers writes; the flusher thread handles syncing.
    Adaptive {
        /// Target interval between flushes in milliseconds.
        /// The flusher adjusts wait times to maintain this cadence.
        target_interval_ms: u64,
    },
    /// No sync - rely on OS buffer flushing.
    /// Fastest but may lose recent data on crash.
    NoSync,
}

impl Default for DurabilityMode {
    fn default() -> Self {
        Self::Batch {
            max_delay_ms: 100,
            max_records: 1000,
        }
    }
}

/// Configuration for the WAL manager.
#[derive(Debug, Clone)]
pub struct WalConfig {
    /// Durability mode.
    pub durability: DurabilityMode,
    /// Maximum log file size before rotation (in bytes).
    pub max_log_size: u64,
    /// Whether to enable compression.
    pub compression: bool,
}

impl Default for WalConfig {
    fn default() -> Self {
        Self {
            durability: DurabilityMode::default(),
            max_log_size: 64 * 1024 * 1024, // 64 MB
            compression: false,
        }
    }
}

/// The file a log writes to. A thin wrapper, so that the tests can make a healthy disk fail
/// and heal on demand (`echec`); outside the tests it is the file and nothing else.
struct Sink {
    file: File,
    #[cfg(test)]
    echec: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Sink {
    #[cfg(test)]
    fn echec_injecte(&self) -> std::io::Result<()> {
        if self.echec.load(Ordering::SeqCst) {
            return Err(std::io::Error::other("injected disk failure"));
        }
        Ok(())
    }

    fn sync_all(&self) -> std::io::Result<()> {
        #[cfg(test)]
        self.echec_injecte()?;
        self.file.sync_all()
    }
}

impl Write for Sink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        #[cfg(test)]
        self.echec_injecte()?;
        self.file.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        #[cfg(test)]
        self.echec_injecte()?;
        self.file.flush()
    }
}

/// State for a single log file.
struct LogFile {
    /// File handle.
    writer: BufWriter<Sink>,
    /// Current size in bytes.
    size: u64,
    /// File path.
    path: PathBuf,
}

/// Manages the Write-Ahead Log with rotation, checkpointing, and durability modes.
pub struct WalManager {
    /// Directory for WAL files.
    dir: PathBuf,
    /// Configuration.
    config: WalConfig,
    /// Active log file.
    active_log: Mutex<Option<LogFile>>,
    /// Total number of records written across all log files.
    total_record_count: AtomicU64,
    /// Records since last sync (for batch mode).
    records_since_sync: AtomicU64,
    /// Time of last sync (for batch mode).
    last_sync: Mutex<Instant>,
    /// Current log sequence number.
    current_sequence: AtomicU64,
    /// Latest checkpoint epoch.
    checkpoint_epoch: Mutex<Option<EpochId>>,
    /// Set by the first failed write, flush or sync: the durable state of the log
    /// is then unknown (a frame may be half on disk, or fully on disk without having
    /// been acknowledged). The buffered bytes were discarded and the log refuses every
    /// further write until the WAL is reopened; see [`Self::poison`].
    poisoned: Mutex<Option<String>>,
    /// Tests only: while set, every write, flush and sync of the log fails.
    #[cfg(test)]
    echec_injecte: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl WalManager {
    fn sink(&self, file: File) -> Sink {
        Sink {
            file,
            #[cfg(test)]
            echec: std::sync::Arc::clone(&self.echec_injecte),
        }
    }

    /// Returns the current WAL log sequence number (highest WAL file index).
    #[must_use]
    pub fn current_sequence(&self) -> u64 {
        self.current_sequence
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Opens or creates a WAL in the given directory.
    ///
    /// # Errors
    ///
    /// Returns an error if the directory cannot be created or accessed.
    pub fn open(dir: impl AsRef<Path>) -> Result<Self> {
        Self::with_config(dir, WalConfig::default())
    }

    /// Opens or creates a WAL with custom configuration.
    ///
    /// # Errors
    ///
    /// Returns an error if the directory cannot be created or accessed.
    pub fn with_config(dir: impl AsRef<Path>, config: WalConfig) -> Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        fs::create_dir_all(&dir)?;

        // Find the highest existing sequence number
        let mut max_sequence = 0u64;
        if let Ok(entries) = fs::read_dir(&dir) {
            for entry in entries.flatten() {
                if let Some(name) = entry.file_name().to_str()
                    && let Some(seq_str) = name
                        .strip_prefix("wal_")
                        .and_then(|s| s.strip_suffix(".log"))
                    && let Ok(seq) = seq_str.parse::<u64>()
                {
                    max_sequence = max_sequence.max(seq);
                }
            }
        }

        let manager = Self {
            dir,
            config,
            active_log: Mutex::new(None),
            total_record_count: AtomicU64::new(0),
            records_since_sync: AtomicU64::new(0),
            last_sync: Mutex::new(Instant::now()),
            current_sequence: AtomicU64::new(max_sequence),
            checkpoint_epoch: Mutex::new(None),
            poisoned: Mutex::new(None),
            #[cfg(test)]
            echec_injecte: std::sync::Arc::default(),
        };

        // Open or create the active log
        manager.ensure_active_log()?;

        Ok(manager)
    }

    /// Logs a record to the WAL.
    ///
    /// # Errors
    ///
    /// Returns an error if the record cannot be written.
    pub fn log(&self, record: &WalRecord) -> Result<()> {
        let data = bincode::serde::encode_to_vec(record, bincode::config::standard())
            .map_err(|e| Error::Serialization(e.to_string()))?;
        let force_sync = matches!(record, WalRecord::TransactionCommit { .. });
        self.write_frame(&data, force_sync)
    }

    /// Writes a pre-serialized frame to the active WAL log.
    ///
    /// Frame format: `[length: u32 LE][data: bytes][crc32: u32 LE]`.
    /// Handles durability mode (sync/batch/adaptive/nosync) and log rotation.
    ///
    /// `force_sync` controls whether an fsync is performed in Sync durability
    /// mode. Callers typically set this to `true` for commit markers.
    pub(crate) fn write_frame(&self, data: &[u8], force_sync: bool) -> Result<()> {
        use obrain_core::testing::crash::maybe_crash;

        self.check_not_poisoned()?;
        self.ensure_active_log()?;

        let mut guard = self.active_log.lock();
        // Checked again under the lock: the failure that poisons the log happens under it.
        self.check_not_poisoned()?;
        let log_file = guard
            .as_mut()
            .ok_or_else(|| Error::Internal("WAL writer not available".to_string()))?;

        // One contiguous frame: [length][data][crc32].
        let len = data.len() as u32;
        let mut frame = Vec::with_capacity(8 + data.len());
        frame.extend_from_slice(&len.to_le_bytes());
        frame.extend_from_slice(data);
        frame.extend_from_slice(&crc32fast::hash(data).to_le_bytes());

        maybe_crash("wal_before_write");

        let mut counted = false;
        // Any I/O error in this section leaves the buffer holding bytes that were not
        // written. A `BufWriter` keeps them and writes them with the NEXT successful write,
        // flush, sync or at drop: a frame whose error was reported to the caller (a refused
        // commit, a refused CLEAR) would then reach the log after the fact. So the first
        // error poisons the log instead (see `poison`).
        let written: std::io::Result<()> = (|| {
            log_file.writer.write_all(&frame)?;

            maybe_crash("wal_after_write");

            // Update size tracking
            log_file.size += frame.len() as u64;

            self.total_record_count.fetch_add(1, Ordering::Relaxed);
            counted = true;
            self.records_since_sync.fetch_add(1, Ordering::Relaxed);

            // Handle durability mode
            match &self.config.durability {
                DurabilityMode::Sync => {
                    if force_sync {
                        maybe_crash("wal_before_flush");
                        log_file.writer.flush()?;
                        log_file.writer.get_ref().sync_all()?;
                        self.records_since_sync.store(0, Ordering::Relaxed);
                        *self.last_sync.lock() = Instant::now();
                    }
                }
                DurabilityMode::Batch {
                    max_delay_ms,
                    max_records,
                } => {
                    let records = self.records_since_sync.load(Ordering::Relaxed);
                    let elapsed = self.last_sync.lock().elapsed();

                    if records >= *max_records || elapsed >= Duration::from_millis(*max_delay_ms) {
                        log_file.writer.flush()?;
                        log_file.writer.get_ref().sync_all()?;
                        self.records_since_sync.store(0, Ordering::Relaxed);
                        *self.last_sync.lock() = Instant::now();
                    }
                }
                DurabilityMode::Adaptive { .. } => {
                    // Adaptive mode: just flush buffer, background thread handles sync
                    log_file.writer.flush()?;
                }
                DurabilityMode::NoSync => {
                    // Just flush buffer, no sync
                    log_file.writer.flush()?;
                }
            }
            Ok(())
        })();

        if let Err(err) = written {
            if counted {
                self.total_record_count.fetch_sub(1, Ordering::Relaxed);
            }
            self.poison(&mut guard, &err);
            return Err(err.into());
        }

        // Check if we need to rotate
        let needs_rotation = guard
            .as_ref()
            .is_some_and(|log| log.size >= self.config.max_log_size);

        drop(guard);

        // Rotate if needed
        if needs_rotation {
            self.rotate()?;
        }

        Ok(())
    }

    /// Refuses the operation when an earlier write, flush or sync failed.
    fn check_not_poisoned(&self) -> Result<()> {
        match &*self.poisoned.lock() {
            None => Ok(()),
            Some(cause) => Err(Error::Internal(format!(
                "WAL unusable until it is reopened: an earlier write, flush or sync failed \
                 ({cause}); the frames it left in the buffer were discarded and are never \
                 written, and what reached the disk is unknown"
            ))),
        }
    }

    /// The durable state of the log is unknown after `err`: part of a frame may be on disk,
    /// or all of it without the caller having been told. Drops the buffered bytes WITHOUT
    /// writing them (`BufWriter::into_parts`, unlike a drop, never flushes), closes the
    /// file, and refuses every later write, rotation and checkpoint until the WAL is
    /// reopened. Nothing already on disk is rewritten, truncated or removed.
    ///
    /// Called with the `active_log` lock held, so no writer sees a half state.
    fn poison(&self, guard: &mut Option<LogFile>, err: &std::io::Error) {
        {
            let mut cause = self.poisoned.lock();
            if cause.is_none() {
                *cause = Some(err.to_string());
            }
        }
        if let Some(log_file) = guard.take() {
            let (_file, _discarded) = log_file.writer.into_parts();
        }
    }

    /// Writes a checkpoint marker and persists checkpoint metadata.
    ///
    /// The checkpoint metadata is written atomically to a separate file,
    /// allowing recovery to skip WAL files that precede the checkpoint.
    ///
    /// # Errors
    ///
    /// Returns an error if the checkpoint cannot be written.
    pub fn checkpoint(&self, current_transaction: TransactionId, epoch: EpochId) -> Result<()> {
        self.log(&WalRecord::Checkpoint {
            transaction_id: current_transaction,
        })?;
        self.complete_checkpoint(current_transaction, epoch)
    }

    /// Completes a checkpoint after the checkpoint record has been written.
    ///
    /// Syncs the WAL, writes checkpoint metadata atomically, updates the
    /// in-memory epoch, and truncates old log files.
    pub(crate) fn complete_checkpoint(
        &self,
        transaction_id: TransactionId,
        epoch: EpochId,
    ) -> Result<()> {
        // Force sync on checkpoint
        self.sync()?;

        // Get current log sequence
        let log_sequence = self.current_sequence.load(Ordering::SeqCst);

        // Get current timestamp
        let timestamp_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);

        // Create checkpoint metadata
        let metadata = CheckpointMetadata {
            epoch,
            log_sequence,
            timestamp_ms,
            transaction_id,
        };

        // Write checkpoint metadata atomically
        self.write_checkpoint_metadata(&metadata)?;

        // Update in-memory checkpoint epoch
        *self.checkpoint_epoch.lock() = Some(epoch);

        // Optionally truncate old logs
        self.truncate_old_logs()?;

        Ok(())
    }

    /// Writes checkpoint metadata to disk atomically.
    ///
    /// Uses a write-to-temp-then-rename pattern for atomicity.
    fn write_checkpoint_metadata(&self, metadata: &CheckpointMetadata) -> Result<()> {
        let metadata_path = self.dir.join(CHECKPOINT_METADATA_FILE);
        let temp_path = self.dir.join(format!("{}.tmp", CHECKPOINT_METADATA_FILE));

        // Serialize metadata
        let data = bincode::serde::encode_to_vec(metadata, bincode::config::standard())
            .map_err(|e| Error::Serialization(e.to_string()))?;

        // Write to temp file
        let mut file = File::create(&temp_path)?;
        file.write_all(&data)?;
        file.sync_all()?;
        drop(file);

        // Atomic rename
        fs::rename(&temp_path, &metadata_path)?;

        Ok(())
    }

    /// Reads checkpoint metadata from disk.
    ///
    /// Returns `None` if no checkpoint metadata exists.
    pub fn read_checkpoint_metadata(&self) -> Result<Option<CheckpointMetadata>> {
        let metadata_path = self.dir.join(CHECKPOINT_METADATA_FILE);

        if !metadata_path.exists() {
            return Ok(None);
        }

        let file = File::open(&metadata_path)?;
        let mut reader = BufReader::new(file);
        let mut data = Vec::new();
        reader.read_to_end(&mut data)?;

        let (metadata, _): (CheckpointMetadata, _) =
            bincode::serde::decode_from_slice(&data, bincode::config::standard())
                .or_else(|_| bincode::serde::decode_from_slice(&data, bincode::config::legacy()))
                .map_err(|e| Error::Serialization(e.to_string()))?;

        Ok(Some(metadata))
    }

    /// Rotates to a new log file.
    ///
    /// # Errors
    ///
    /// Returns an error if rotation fails.
    pub fn rotate(&self) -> Result<()> {
        self.check_not_poisoned()?;
        let new_sequence = self.current_sequence.fetch_add(1, Ordering::SeqCst) + 1;
        let new_path = self.log_path(new_sequence);

        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(&new_path)?;

        let new_log = LogFile {
            writer: BufWriter::new(self.sink(file)),
            size: 0,
            path: new_path,
        };

        // Replace active log
        let mut guard = self.active_log.lock();
        // Checked again under the lock: a writer may have poisoned the log since the first check.
        self.check_not_poisoned()?;
        // A failed flush of the old log must not be dropped silently: its frames would be
        // missing from the log while the next ones are written after them.
        if let Some(old_log) = guard.as_mut()
            && let Err(err) = old_log.writer.flush()
        {
            self.poison(&mut guard, &err);
            return Err(err.into());
        }
        *guard = Some(new_log);

        Ok(())
    }

    /// Flushes the WAL buffer to disk.
    ///
    /// # Errors
    ///
    /// Returns an error if the flush fails.
    pub fn flush(&self) -> Result<()> {
        let mut guard = self.active_log.lock();
        // A poisoned log has no buffer left to flush, and "nothing to flush" must not read as
        // "everything is written": a frame this caller logged may have been discarded.
        self.check_not_poisoned()?;
        if let Some(log_file) = guard.as_mut()
            && let Err(err) = log_file.writer.flush()
        {
            self.poison(&mut guard, &err);
            return Err(err.into());
        }
        Ok(())
    }

    /// Syncs the WAL to disk (fsync).
    ///
    /// # Errors
    ///
    /// Returns an error if the sync fails.
    pub fn sync(&self) -> Result<()> {
        let mut guard = self.active_log.lock();
        // Same as `flush`: after a failure, nothing is acknowledged by a sync.
        self.check_not_poisoned()?;
        if let Some(log_file) = guard.as_mut()
            && let Err(err) = log_file
                .writer
                .flush()
                .and_then(|()| log_file.writer.get_ref().sync_all())
        {
            self.poison(&mut guard, &err);
            return Err(err.into());
        }
        self.records_since_sync.store(0, Ordering::Relaxed);
        *self.last_sync.lock() = Instant::now();
        Ok(())
    }

    /// Returns the total number of records written.
    #[must_use]
    pub fn record_count(&self) -> u64 {
        self.total_record_count.load(Ordering::Relaxed)
    }

    /// Returns the WAL directory path.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Returns the current durability mode.
    #[must_use]
    pub fn durability_mode(&self) -> DurabilityMode {
        self.config.durability
    }

    /// Returns all WAL log file paths in sequence order.
    pub fn log_files(&self) -> Result<Vec<PathBuf>> {
        let mut files = Vec::new();

        if let Ok(entries) = fs::read_dir(&self.dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().is_some_and(|ext| ext == "log") {
                    files.push(path);
                }
            }
        }

        // Sort by sequence number
        files.sort_by(|a, b| {
            let seq_a = Self::sequence_from_path(a).unwrap_or(0);
            let seq_b = Self::sequence_from_path(b).unwrap_or(0);
            seq_a.cmp(&seq_b)
        });

        Ok(files)
    }

    /// Returns the latest checkpoint epoch, if any.
    #[must_use]
    pub fn checkpoint_epoch(&self) -> Option<EpochId> {
        *self.checkpoint_epoch.lock()
    }

    /// Returns the total size of all WAL files in bytes.
    #[must_use]
    pub fn size_bytes(&self) -> usize {
        let mut total = 0usize;
        if let Ok(files) = self.log_files() {
            for file in files {
                if let Ok(metadata) = fs::metadata(&file) {
                    total += metadata.len() as usize;
                }
            }
        }
        // Also include checkpoint metadata file
        let metadata_path = self.dir.join(CHECKPOINT_METADATA_FILE);
        if let Ok(metadata) = fs::metadata(&metadata_path) {
            total += metadata.len() as usize;
        }
        total
    }

    /// Returns the timestamp of the last checkpoint (Unix epoch seconds), if any.
    #[must_use]
    pub fn last_checkpoint_timestamp(&self) -> Option<u64> {
        if let Ok(Some(metadata)) = self.read_checkpoint_metadata() {
            // Convert milliseconds to seconds
            Some(metadata.timestamp_ms / 1000)
        } else {
            None
        }
    }

    /// Closes the active log file, releasing its file handle.
    ///
    /// This allows the WAL directory to be safely removed on Windows,
    /// where open file handles prevent directory deletion. A new log file
    /// will be created automatically on the next write.
    pub fn close_active_log(&self) {
        let mut guard = self.active_log.lock();
        // Flush explicitly: a drop would swallow the error and a half-written buffer is then
        // an unknown state, which poisons the log like any other failed flush.
        if let Some(log_file) = guard.as_mut()
            && let Err(err) = log_file.writer.flush()
        {
            self.poison(&mut guard, &err);
            return;
        }
        // Dropping the LogFile closes the BufWriter and underlying File
        *guard = None;
    }

    // === Private methods ===

    fn ensure_active_log(&self) -> Result<()> {
        let mut guard = self.active_log.lock();
        // Under the lock, so a log poisoned meanwhile is never reopened.
        self.check_not_poisoned()?;
        if guard.is_none() {
            let sequence = self.current_sequence.load(Ordering::Relaxed);
            let path = self.log_path(sequence);

            let file = OpenOptions::new()
                .create(true)
                .read(true)
                .append(true)
                .open(&path)?;

            let size = file.metadata()?.len();

            *guard = Some(LogFile {
                writer: BufWriter::new(self.sink(file)),
                size,
                path,
            });
        }
        Ok(())
    }

    fn log_path(&self, sequence: u64) -> PathBuf {
        self.dir.join(format!("wal_{:08}.log", sequence))
    }

    fn sequence_from_path(path: &Path) -> Option<u64> {
        path.file_stem()
            .and_then(|s| s.to_str())
            .and_then(|s| s.strip_prefix("wal_"))
            .and_then(|s| s.parse().ok())
    }

    /// Prunes WAL log files whose sequence is below the checkpoint.
    ///
    /// Removes all log files that have been fully checkpointed, keeping
    /// at least the most recent log file as a safety net.
    ///
    /// # Errors
    ///
    /// Returns an error if the WAL directory cannot be read.
    pub fn prune_old_logs(&self) -> Result<()> {
        let files = self.log_files()?;
        let current_seq = self.current_sequence.load(Ordering::Relaxed);

        // Read checkpoint metadata to know what's safe to prune
        let checkpoint_seq = self
            .read_checkpoint_metadata()
            .ok()
            .flatten()
            .map_or(0, |m| m.log_sequence);

        let mut pruned = 0u32;
        for file in &files {
            if let Some(seq) = Self::sequence_from_path(file) {
                // Never delete the current log file; only delete fully checkpointed logs
                if seq < current_seq && seq < checkpoint_seq && fs::remove_file(file).is_ok() {
                    pruned += 1;
                }
            }
        }

        if pruned > 0 {
            tracing::info!("Pruned {pruned} old WAL log files (checkpoint_seq={checkpoint_seq})");
        }

        Ok(())
    }

    fn truncate_old_logs(&self) -> Result<()> {
        let Some(checkpoint) = *self.checkpoint_epoch.lock() else {
            return Ok(());
        };

        // Keep logs that might still be needed
        // For now, keep the two most recent logs after checkpoint
        let files = self.log_files()?;
        let current_seq = self.current_sequence.load(Ordering::Relaxed);

        for file in files {
            if let Some(seq) = Self::sequence_from_path(&file) {
                // Keep the last 2 log files before current
                if seq + 2 < current_seq {
                    // Only delete if we have a checkpoint after this log
                    if checkpoint.as_u64() > seq {
                        let _ = fs::remove_file(&file);
                    }
                }
            }
        }

        Ok(())
    }
}

// Backward compatibility - single-file API
impl WalManager {
    /// Opens a single WAL file (legacy API).
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be opened.
    pub fn open_file(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let dir = path.parent().unwrap_or(Path::new("."));
        let manager = Self::open(dir)?;
        Ok(manager)
    }

    /// Returns the path to the active WAL file.
    #[must_use]
    pub fn path(&self) -> PathBuf {
        let guard = self.active_log.lock();
        guard
            .as_ref()
            .map_or_else(|| self.log_path(0), |l| l.path.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use obrain_common::types::NodeId;
    use tempfile::tempdir;

    // === A failed write, flush or sync never reaches the log later ===

    use super::super::WalRecovery;
    use obrain_common::types::TransactionId;
    use std::sync::atomic::Ordering::SeqCst;

    /// One acknowledged unit: a node, then the commit that makes it durable.
    fn ecrire(wal: &WalManager, n: u64) -> Result<()> {
        wal.log(&WalRecord::CreateNode {
            id: NodeId::new(n),
            labels: vec![],
        })?;
        wal.log(&WalRecord::TransactionCommit {
            transaction_id: TransactionId::new(n),
        })
    }

    /// The node ids a recovery of `dir` replays, in order.
    fn rejoues(dir: &Path) -> Vec<u64> {
        WalRecovery::new(dir)
            .recover()
            .unwrap()
            .into_iter()
            .filter_map(|r| match r {
                WalRecord::CreateNode { id, .. } => Some(id.as_u64()),
                _ => None,
            })
            .collect()
    }

    fn octets(wal: &WalManager) -> Vec<Vec<u8>> {
        wal.log_files()
            .unwrap()
            .iter()
            .map(|f| fs::read(f).unwrap())
            .collect()
    }

    fn config(durability: DurabilityMode) -> WalConfig {
        WalConfig {
            durability,
            ..WalConfig::default()
        }
    }

    /// The incident: a commit whose flush fails is reported to the caller as failed. The
    /// bytes it left in the buffer used to leave with the next write that succeeded, or at
    /// drop. Even once the disk works again, nothing refused may reach the log.
    #[test]
    fn un_commit_refuse_n_est_jamais_reemis() {
        for durability in [
            DurabilityMode::Sync,
            DurabilityMode::Batch {
                max_delay_ms: 60_000,
                max_records: 1,
            },
            DurabilityMode::Adaptive {
                target_interval_ms: 100,
            },
            DurabilityMode::NoSync,
        ] {
            let dir = tempdir().unwrap();
            let wal = WalManager::with_config(dir.path(), config(durability)).unwrap();
            ecrire(&wal, 1).unwrap();
            wal.sync().unwrap();
            let acquitte = octets(&wal);
            assert_eq!(rejoues(dir.path()), vec![1], "{durability:?}");

            // Refused: the error reaches the caller.
            wal.echec_injecte.store(true, SeqCst);
            assert!(ecrire(&wal, 2).is_err(), "{durability:?}: commit refusé");

            // The disk works again. Every later operation still fails or does nothing, and
            // the log on disk is byte for byte what it was.
            wal.echec_injecte.store(false, SeqCst);
            assert!(
                ecrire(&wal, 3).is_err(),
                "{durability:?}: écriture après panne"
            );
            assert!(wal.rotate().is_err(), "{durability:?}: rotation");
            assert!(
                wal.checkpoint(TransactionId::new(9), EpochId::new(1))
                    .is_err(),
                "{durability:?}: point de contrôle"
            );
            assert!(wal.flush().is_err(), "{durability:?}: flush après panne");
            assert!(wal.sync().is_err(), "{durability:?}: sync après panne");
            wal.close_active_log();
            assert_eq!(octets(&wal), acquitte, "{durability:?}: rien n'a été écrit");
            drop(wal);
            assert_eq!(
                octets(&WalManager::open(dir.path()).unwrap())
                    .into_iter()
                    .map(|f| f.len())
                    .sum::<usize>(),
                acquitte.iter().map(Vec::len).sum::<usize>(),
                "{durability:?}: ni au drop ni à la réouverture"
            );
            assert_eq!(rejoues(dir.path()), vec![1], "{durability:?}");
        }
    }

    /// Reopening is the way out: the acknowledged frames are all there, the refused ones
    /// never are, and new writes work.
    #[test]
    fn la_reouverture_reprend_sans_les_trames_refusees() {
        let dir = tempdir().unwrap();
        let wal = WalManager::with_config(dir.path(), config(DurabilityMode::Sync)).unwrap();
        ecrire(&wal, 1).unwrap();
        wal.echec_injecte.store(true, SeqCst);
        assert!(ecrire(&wal, 2).is_err());
        wal.echec_injecte.store(false, SeqCst);
        assert!(ecrire(&wal, 3).is_err());
        drop(wal);

        let wal = WalManager::with_config(dir.path(), config(DurabilityMode::Sync)).unwrap();
        ecrire(&wal, 4).unwrap();
        drop(wal);
        assert_eq!(rejoues(dir.path()), vec![1, 4]);
    }

    /// A flush that fails with frames only buffered (no commit) is just as final.
    #[test]
    fn un_flush_ou_un_sync_en_echec_vide_le_tampon_sans_l_ecrire() {
        for sync in [false, true] {
            let dir = tempdir().unwrap();
            let wal = WalManager::with_config(
                dir.path(),
                config(DurabilityMode::Batch {
                    max_delay_ms: 60_000,
                    max_records: 1_000,
                }),
            )
            .unwrap();
            ecrire(&wal, 1).unwrap();
            wal.sync().unwrap();
            let acquitte = octets(&wal);

            // Buffered only (batch mode): acknowledged but not flushed.
            ecrire(&wal, 2).unwrap();
            wal.echec_injecte.store(true, SeqCst);
            assert!(if sync { wal.sync() } else { wal.flush() }.is_err());
            wal.echec_injecte.store(false, SeqCst);

            assert!(ecrire(&wal, 3).is_err(), "sync={sync}");
            assert!(wal.flush().is_err() && wal.sync().is_err(), "sync={sync}");
            drop(wal);
            assert_eq!(rejoues(dir.path()), vec![1], "sync={sync}");
            assert_eq!(
                fs::read(WalManager::open(dir.path()).unwrap().log_files().unwrap()[0].clone())
                    .unwrap(),
                acquitte[0],
                "sync={sync}"
            );
        }
    }

    /// Two clients of one log, step by step. T1 logs A (buffered), T2 logs B and its sync
    /// fails: the buffer holding A and B is discarded. T1's own sync, which comes later and
    /// finds nothing left to write, must NOT report success: the engine would acknowledge A.
    #[test]
    fn un_sync_apres_la_panne_d_un_autre_client_n_acquitte_rien() {
        for flush_seul in [false, true] {
            let dir = tempdir().unwrap();
            let wal = WalManager::with_config(
                dir.path(),
                config(DurabilityMode::Batch {
                    max_delay_ms: 60_000,
                    max_records: 1_000,
                }),
            )
            .unwrap();
            // T1: A, only buffered.
            wal.log(&WalRecord::CreateNode {
                id: NodeId::new(1),
                labels: vec![],
            })
            .unwrap();
            // T2: B, then a sync that fails.
            wal.log(&WalRecord::CreateNode {
                id: NodeId::new(2),
                labels: vec![],
            })
            .unwrap();
            wal.echec_injecte.store(true, SeqCst);
            assert!(wal.sync().is_err());
            wal.echec_injecte.store(false, SeqCst);
            // T1: its own flush or sync, after the failure, with the disk healthy again.
            let t1 = if flush_seul { wal.flush() } else { wal.sync() };
            assert!(
                t1.is_err(),
                "flush_seul={flush_seul}: T1 ne doit rien acquitter"
            );
            drop(wal);
            assert_eq!(
                rejoues(dir.path()),
                Vec::<u64>::new(),
                "flush_seul={flush_seul}"
            );
        }
    }

    /// Rotation flushes the old log: a failure there is not swallowed by a drop, and the
    /// log does not go on after a gap.
    #[test]
    fn une_rotation_dont_le_flush_echoue_bloque_le_journal() {
        let dir = tempdir().unwrap();
        let wal = WalManager::with_config(
            dir.path(),
            config(DurabilityMode::Batch {
                max_delay_ms: 60_000,
                max_records: 1_000,
            }),
        )
        .unwrap();
        ecrire(&wal, 1).unwrap();
        wal.echec_injecte.store(true, SeqCst);
        assert!(wal.rotate().is_err());
        wal.echec_injecte.store(false, SeqCst);
        assert!(ecrire(&wal, 2).is_err());
        drop(wal);
        assert_eq!(rejoues(dir.path()), Vec::<u64>::new());
    }

    /// Writers share the manager. Whatever the interleaving: every unit acknowledged to its
    /// caller is in the log; a unit refused before its commit (the log was already poisoned)
    /// is nowhere; and only a unit whose COMMIT was refused may appear, through a node frame
    /// that a peer's successful flush had already carried to the disk (indeterminate, never
    /// re-sent: the disk coming back changes nothing).
    #[test]
    fn des_ecrivains_concurrents_autour_d_une_panne() {
        for _ in 0..20 {
            let dir = tempdir().unwrap();
            let wal = std::sync::Arc::new(
                WalManager::with_config(dir.path(), config(DurabilityMode::Sync)).unwrap(),
            );
            // (acknowledged, commit refused, refused before the commit)
            let (acquittes, commit_refuse, avant_commit): (Vec<u64>, Vec<u64>, Vec<u64>) =
                std::thread::scope(|s| {
                    let ecrivains: Vec<_> = (0..4u64)
                        .map(|t| {
                            let wal = std::sync::Arc::clone(&wal);
                            s.spawn(move || {
                                let (mut ok, mut commit, mut avant) =
                                    (Vec::new(), Vec::new(), Vec::new());
                                for i in 0..40 {
                                    let n = 1 + t * 1_000 + i;
                                    if t == 0 && i == 10 {
                                        wal.echec_injecte.store(true, SeqCst);
                                    }
                                    if t == 0 && i == 11 {
                                        wal.echec_injecte.store(false, SeqCst);
                                    }
                                    let noeud = wal.log(&WalRecord::CreateNode {
                                        id: NodeId::new(n),
                                        labels: vec![],
                                    });
                                    if noeud.is_err() {
                                        avant.push(n);
                                        continue;
                                    }
                                    match wal.log(&WalRecord::TransactionCommit {
                                        transaction_id: TransactionId::new(n),
                                    }) {
                                        Ok(()) => ok.push(n),
                                        Err(_) => commit.push(n),
                                    }
                                }
                                (ok, commit, avant)
                            })
                        })
                        .collect();
                    let mut tout = (Vec::new(), Vec::new(), Vec::new());
                    for h in ecrivains {
                        let (a, b, c) = h.join().unwrap();
                        tout.0.extend(a);
                        tout.1.extend(b);
                        tout.2.extend(c);
                    }
                    tout
                });
            drop(wal);
            let obtenus = rejoues(dir.path());
            for n in &acquittes {
                assert!(obtenus.contains(n), "acquitté {n} perdu");
            }
            for n in &avant_commit {
                assert!(!obtenus.contains(n), "refusé avant son commit : {n} écrit");
            }
            for n in &obtenus {
                assert!(
                    acquittes.contains(n) || commit_refuse.contains(n),
                    "{n} n'a jamais été tenté avec succès"
                );
            }
        }
    }

    #[test]
    fn test_wal_write() {
        let dir = tempdir().unwrap();

        let wal = WalManager::open(dir.path()).unwrap();

        let record = WalRecord::CreateNode {
            id: NodeId::new(1),
            labels: vec!["Person".to_string()],
        };

        wal.log(&record).unwrap();
        wal.flush().unwrap();

        assert_eq!(wal.record_count(), 1);
    }

    #[test]
    fn test_wal_rotation() {
        let dir = tempdir().unwrap();

        // Small max size to force rotation
        let config = WalConfig {
            max_log_size: 100,
            ..Default::default()
        };

        let wal = WalManager::with_config(dir.path(), config).unwrap();

        // Write enough records to trigger rotation
        for i in 0..10 {
            let record = WalRecord::CreateNode {
                id: NodeId::new(i),
                labels: vec!["Person".to_string()],
            };
            wal.log(&record).unwrap();
        }

        wal.flush().unwrap();

        // Should have multiple log files
        let files = wal.log_files().unwrap();
        assert!(
            files.len() > 1,
            "Expected multiple log files after rotation"
        );
    }

    #[test]
    fn test_durability_modes() {
        let dir = tempdir().unwrap();

        // Test Sync mode
        let config = WalConfig {
            durability: DurabilityMode::Sync,
            ..Default::default()
        };
        let wal = WalManager::with_config(dir.path().join("sync"), config).unwrap();
        wal.log(&WalRecord::TransactionCommit {
            transaction_id: TransactionId::new(1),
        })
        .unwrap();

        // Test NoSync mode
        let config = WalConfig {
            durability: DurabilityMode::NoSync,
            ..Default::default()
        };
        let wal = WalManager::with_config(dir.path().join("nosync"), config).unwrap();
        wal.log(&WalRecord::CreateNode {
            id: NodeId::new(1),
            labels: vec![],
        })
        .unwrap();

        // Test Batch mode
        let config = WalConfig {
            durability: DurabilityMode::Batch {
                max_delay_ms: 10,
                max_records: 5,
            },
            ..Default::default()
        };
        let wal = WalManager::with_config(dir.path().join("batch"), config).unwrap();
        for i in 0..10 {
            wal.log(&WalRecord::CreateNode {
                id: NodeId::new(i),
                labels: vec![],
            })
            .unwrap();
        }

        // Test Adaptive mode (just buffer flush, no inline sync)
        let config = WalConfig {
            durability: DurabilityMode::Adaptive {
                target_interval_ms: 100,
            },
            ..Default::default()
        };
        let wal = WalManager::with_config(dir.path().join("adaptive"), config).unwrap();
        for i in 0..10 {
            wal.log(&WalRecord::CreateNode {
                id: NodeId::new(i),
                labels: vec![],
            })
            .unwrap();
        }
        // Manually sync since no flusher thread in this test
        wal.sync().unwrap();
    }

    #[test]
    fn test_checkpoint() {
        let dir = tempdir().unwrap();

        let wal = WalManager::open(dir.path()).unwrap();

        // Write some records
        wal.log(&WalRecord::CreateNode {
            id: NodeId::new(1),
            labels: vec!["Test".to_string()],
        })
        .unwrap();

        wal.log(&WalRecord::TransactionCommit {
            transaction_id: TransactionId::new(1),
        })
        .unwrap();

        // Create checkpoint
        wal.checkpoint(TransactionId::new(1), EpochId::new(10))
            .unwrap();

        assert_eq!(wal.checkpoint_epoch(), Some(EpochId::new(10)));
    }
}

//! The wal2 journal mode.
//!
//! In wal2 mode the write-ahead log is two files, `<db>-wal` and `<db>-wal2`.
//! Writers append frames to the current file. When the current file holds at
//! least [WAL2_SWITCH_FRAMES] frames, and no reader reads the other file, the
//! next writer starts to append to the other file. A checkpoint copies the
//! file that is not current into the database file while writers continue to
//! append to the current file. Thus the log does not grow without limit when
//! writers never stop, which is the problem that wal2 solves.
//!
//! The files have the format of the `wal2` branch of SQLite (`src/wal.c`
//! there), so SQLite and Turso can open the same files:
//!
//! - The format field of a header is [WAL2_FILE_FORMAT].
//! - When a file starts a new generation while the other file has frames, the
//!   checkpoint sequence of its header is the checkpoint sequence of the other
//!   file plus one, modulo 16, and its salts are the cumulative checksum of the
//!   last frame of the other file. Recovery uses these two values to find the
//!   order of the two files.
//!
//! Each frame has a virtual frame id. The id of local frame `n` of a file is
//! `base + n`, where `base` is the virtual id that comes before the first
//! frame of the file. A file that becomes current gets the base that follows
//! the last frame of the other file. So virtual ids increase in commit order
//! and are never used again, as the pager requires for its page WAL tags and
//! savepoints.
//!
//! The read locks are the four slots of SQLite wal2:
//!
//! | slot | current file | reads the other file |
//! |------|--------------|----------------------|
//! | 1    | `-wal`       | no                   |
//! | 2    | `-wal`       | yes                  |
//! | 3    | `-wal2`      | yes                  |
//! | 4    | `-wal2`      | no                   |
//!
//! A checkpoint of file `t` takes slots `1 + 2t` and `2 + 2t` exclusively,
//! because those readers read only a part of file `t`. A writer can switch
//! away from file `c` only if no reader holds one of the three slots that read
//! file `1 - c`.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use rustc_hash::FxHashMap;
use smallvec::SmallVec;

use crate::io::{start_in_group, CompletionGroup, File, FileSyncType, IO};
use crate::storage::buffer_pool::BufferPool;
use crate::storage::pager::{PageRef, Pager};
use crate::storage::sqlite3_ondisk::{
    begin_read_wal_frame, begin_write_wal_header, checksum_wal, finish_read_page,
    write_pages_vectored, PageSize, WalHeader, WAL_FRAME_HEADER_SIZE, WAL_HEADER_SIZE,
    WAL_MAGIC_BE, WAL_MAGIC_LE,
};
use crate::storage::wal::{
    CheckpointMode, CheckpointResult, PreparedFrames, RollbackTo, Wal, WalAutoActions, WalFile,
    WalFileShared,
};
use crate::sync::atomic::{AtomicBool, Ordering};
use crate::sync::{Mutex, RwLock};
use crate::types::{IOCompletions, IOResult, IOResultOr};
use crate::{
    io_yield_one, turso_assert, Buffer, Completion, CompletionError, IOContext, LimboError,
    OpenFlags, Result, SyncMode,
};

/// The format field of a wal2 header (`WAL_VERSION2` in SQLite).
const WAL2_FILE_FORMAT: u32 = 3021000;

/// The number of frames in the current file at which a writer switches to the
/// other file (`WAL_DEFAULT_WALSIZE` in SQLite).
const WAL2_SWITCH_FRAMES: u64 = 1000;

/// Slot 0 is not used. Slots 1 to 4 are the slots of the module comment.
const SLOTS: usize = 5;

/// The number of pages that a checkpoint reads and writes in one step.
const CHECKPOINT_BATCH_PAGES: usize = 128;

/// The state of one of the two log files.
#[derive(Default)]
struct Log {
    /// None while the database is not in wal2 mode, and for a missing file of
    /// a read-only database.
    file: Option<Arc<dyn File>>,
    /// The header of the current generation of the file. The frames of the
    /// generation use its salts and chain their checksums from its checksum.
    header: WalHeader,
    /// The file holds `header` and the header is synced, so frames can follow.
    header_synced: bool,
    /// The checkpoint sequence of the valid header that the file holds on
    /// disk, or None if the file holds no valid header.
    disk_ckpt: Option<u32>,
    /// The number of committed frames of the current generation.
    max_frame: u64,
    /// The cumulative checksum of the last committed frame, or the checksum
    /// of the header if there are no committed frames.
    last_checksum: (u32, u32),
    /// The virtual frame id that comes before local frame 1.
    base: u64,
    /// The local frames of each page, in ascending order. The list includes
    /// frames of the open write transaction, which are after `max_frame`.
    frames: FxHashMap<u64, SmallVec<[u64; 2]>>,
    /// The highest local frame in `frames`.
    indexed_max: u64,
}

impl Log {
    fn reset(&mut self, base: u64) {
        self.header_synced = false;
        self.max_frame = 0;
        self.last_checksum = (0, 0);
        self.base = base;
        self.frames.clear();
        self.indexed_max = 0;
    }

    fn drop_frames_after(&mut self, max_frame: u64) {
        if self.indexed_max <= max_frame {
            return;
        }
        self.frames.retain(|_, frames| {
            frames.retain(|frame| *frame <= max_frame);
            !frames.is_empty()
        });
        self.indexed_max = max_frame;
    }
}

/// The wal2 state that all connections of a database share.
struct Wal2State {
    logs: [Log; 2],
    /// The file that writers append to.
    current: usize,
    /// The file that is not current is copied into the database file
    /// (`nBackfill` in SQLite wal2).
    other_checkpointed: bool,
    /// Increments on each commit. A connection whose snapshot has another
    /// value must clear its page cache.
    change_counter: u64,
    /// Increments when the current file changes and when a drain empties both
    /// files. Savepoints compare it, and a writer whose snapshot has another
    /// value gets `BusySnapshot`.
    generation: u32,
    /// The epoch of the page WAL tags. Increments when a drain empties both
    /// files.
    epoch: u32,
    /// The number of readers in each slot.
    readers: [u32; SLOTS],
    /// The slots that a checkpoint or VACUUM holds exclusively.
    exclusive: [bool; SLOTS],
    writer: bool,
    checkpointer: bool,
}

impl Wal2State {
    fn new() -> Self {
        Self {
            logs: [Log::default(), Log::default()],
            current: 0,
            other_checkpointed: false,
            change_counter: 0,
            generation: 0,
            epoch: 0,
            readers: [0; SLOTS],
            exclusive: [false; SLOTS],
            writer: false,
            checkpointer: false,
        }
    }

    fn other(&self) -> usize {
        1 - self.current
    }

    fn other_done(&self) -> bool {
        self.other_checkpointed || self.logs[self.other()].max_frame == 0
    }

    fn slot_free(&self, slot: usize) -> bool {
        self.readers[slot] == 0 && !self.exclusive[slot]
    }

    fn total_frames(&self) -> u64 {
        self.logs[0].max_frame + self.logs[1].max_frame
    }
}

/// The wal2 state of a database, shared by its connections.
pub(crate) struct Wal2Shared {
    /// The database is in wal2 mode.
    active: AtomicBool,
    state: RwLock<Wal2State>,
}

impl fmt::Debug for Wal2Shared {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Wal2Shared")
            .field("active", &self.active.load(Ordering::Relaxed))
            .finish()
    }
}

/// The result of the recovery of one log file.
struct RecoveredLog {
    file: Option<Arc<dyn File>>,
    size: u64,
    header: WalHeader,
    header_valid: bool,
    max_frame: u64,
    last_checksum: (u32, u32),
    frames: FxHashMap<u64, SmallVec<[u64; 2]>>,
}

impl RecoveredLog {
    /// The checkpoint sequence that SQLite recovery uses for the file:
    /// `0xFFFFFFFF` when the file has no valid header.
    fn checkpoint_seq(&self) -> u32 {
        if self.header_valid {
            self.header.checkpoint_seq
        } else {
            u32::MAX
        }
    }

    fn salts(&self) -> (u32, u32) {
        (self.header.salt_1, self.header.salt_2)
    }

    fn discard_frames(&mut self) {
        self.max_frame = 0;
        self.frames.clear();
    }

    fn into_log(self, base: u64) -> Log {
        let indexed_max = self
            .frames
            .values()
            .filter_map(|frames| frames.last().copied())
            .max()
            .unwrap_or(0);
        turso_assert!(
            indexed_max <= self.max_frame,
            "recovery indexes only committed frames"
        );
        Log {
            file: self.file,
            header: self.header,
            header_synced: self.header_valid && self.max_frame > 0,
            disk_ckpt: self.header_valid.then_some(self.header.checkpoint_seq),
            max_frame: self.max_frame,
            last_checksum: self.last_checksum,
            base,
            frames: self.frames,
            indexed_max,
        }
    }
}

impl Wal2Shared {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            active: AtomicBool::new(false),
            state: RwLock::new(Wal2State::new()),
        })
    }

    pub(crate) fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    /// Recovers both log files and puts the database in wal2 mode. The caller
    /// makes sure that no connection uses the wal2 state.
    pub(crate) fn activate(
        &self,
        io: &Arc<dyn IO>,
        wal_path: &str,
        flags: OpenFlags,
    ) -> Result<()> {
        let mut wal = recover_log(io, wal_path, flags)?;
        let mut wal2 = recover_log(io, &wal2_path(wal_path), flags)?;

        // SQLite truncates `-wal2` when `-wal` holds no more than a header,
        // because `-wal2` can hold valid frames only after `-wal` did.
        if wal.size <= WAL_HEADER_SIZE as u64 && wal2.size > 0 {
            if !flags.contains(OpenFlags::ReadOnly) {
                if let Some(file) = &wal2.file {
                    let c = file.truncate(0, Completion::new_trunc(|_| {}))?;
                    io.wait_for_completion(c)?;
                }
            }
            wal2 = RecoveredLog {
                file: wal2.file.take(),
                size: 0,
                header: WalHeader::default(),
                header_valid: false,
                max_frame: 0,
                last_checksum: (0, 0),
                frames: FxHashMap::default(),
            };
        }

        // The rules of walIndexRecover() in SQLite wal2. `n1` and `n2` are the
        // checkpoint sequences of `-wal` and `-wal2`.
        let n1 = wal.checkpoint_seq();
        let n2 = wal2.checkpoint_seq();
        let current = if n2 <= 0x0F && n2 == n1.wrapping_add(1) {
            // `-wal2` can follow `-wal`.
            if wal2.max_frame > 0 && wal2.salts() == wal.last_checksum {
                1
            } else {
                wal2.discard_frames();
                0
            }
        } else if (n2 == 0x0F && n1 == 0) || (n2 < 0x0F && n2 == n1.wrapping_sub(1)) {
            // `-wal` can follow `-wal2`.
            if wal.max_frame > 0 && wal.salts() == wal2.last_checksum {
                0
            } else {
                wal.discard_frames();
                1
            }
        } else if n1 <= n2 {
            wal2.discard_frames();
            0
        } else {
            wal.discard_frames();
            1
        };
        // When both files hold frames, the file that is not current is the
        // older one.
        let (base0, base1) = if current == 1 {
            (0, wal.max_frame)
        } else {
            (wal2.max_frame, 0)
        };
        let mut logs = [wal.into_log(base0), wal2.into_log(base1)];
        // With no frames in either file, `-wal` is current. A new generation of
        // `-wal2` must not start while `-wal` is empty: the rule above would
        // truncate it.
        let current = if logs[0].max_frame == 0 && logs[1].max_frame == 0 {
            0
        } else {
            current
        };
        logs[1 - current].header_synced = false;
        if logs[current].max_frame == 0 {
            logs[current].header_synced = false;
        }

        let mut st = self.state.write();
        turso_assert!(
            !st.writer && !st.checkpointer && st.readers.iter().all(|r| *r == 0),
            "wal2 state must be idle when wal2 mode starts"
        );
        st.logs = logs;
        st.current = current;
        st.other_checkpointed = false;
        // Keep the counters increasing, so that a connection that used an
        // earlier wal2 state does not keep its page cache.
        st.change_counter = st.change_counter.wrapping_add(1);
        st.generation = st.generation.wrapping_add(1);
        st.epoch = st.epoch.wrapping_add(1);
        st.exclusive = [false; SLOTS];
        drop(st);
        self.active.store(true, Ordering::Release);
        Ok(())
    }

    /// Takes the database out of wal2 mode. The caller makes sure that both
    /// files are empty and that no connection uses the wal2 state.
    pub(crate) fn deactivate(&self) {
        self.active.store(false, Ordering::Release);
        let mut st = self.state.write();
        turso_assert!(
            st.total_frames() == 0,
            "wal2 mode can end only when both log files are empty"
        );
        for log in &mut st.logs {
            log.file = None;
        }
    }
}

/// Recovers one log file with the WAL recovery scan.
fn recover_log(io: &Arc<dyn IO>, path: &str, flags: OpenFlags) -> Result<RecoveredLog> {
    let shared = WalFileShared::open_shared_if_exists(io, path, flags)?;
    let shared = shared.read();
    let file = shared.runtime.file.clone();
    let size = match &file {
        Some(file) => file.size()?,
        None => 0,
    };
    let header_valid = shared.metadata.initialized.load(Ordering::Acquire);
    let header = *shared.metadata.wal_header.lock();
    let max_frame = shared.metadata.max_frame.load(Ordering::Acquire);
    let last_checksum = shared.metadata.last_checksum;
    let frames = std::mem::take(&mut *shared.runtime.frame_cache.lock());
    Ok(RecoveredLog {
        file,
        size,
        header,
        header_valid,
        max_frame: if header_valid { max_frame } else { 0 },
        last_checksum,
        frames,
    })
}

/// The view of the log that a connection reads.
#[derive(Clone, Copy, Debug, Default)]
struct Snapshot {
    current: usize,
    /// The number of frames of each file that the connection sees. For a
    /// writer, `max_frame[current]` includes the frames of its transaction.
    max_frame: [u64; 2],
    base: [u64; 2],
    /// The connection reads the file that is not current.
    use_other: bool,
    change_counter: u64,
    generation: u32,
    /// The cumulative checksum of the last frame that the connection sees in
    /// the current file.
    last_checksum: (u32, u32),
}

impl Snapshot {
    fn of(st: &Wal2State) -> Self {
        Self {
            current: st.current,
            max_frame: [st.logs[0].max_frame, st.logs[1].max_frame],
            base: [st.logs[0].base, st.logs[1].base],
            use_other: !st.other_done(),
            change_counter: st.change_counter,
            generation: st.generation,
            last_checksum: st.logs[st.current].last_checksum,
        }
    }

    fn max_virtual(&self) -> u64 {
        self.base[self.current] + self.max_frame[self.current]
    }
}

/// The state of one connection.
#[derive(Default)]
struct Local {
    snap: Snapshot,
    /// The read slot that the connection holds, or 0.
    read_slot: usize,
    /// The change counter of the last read transaction, or None before the
    /// first one.
    seen_change_counter: Option<u64>,
    writer: bool,
    /// VACUUM holds slots 1 to 4 exclusively.
    vacuum_slots: bool,
    /// VACUUM holds the checkpointer lock.
    vacuum_checkpoint_lock: bool,
}

/// The locks that a checkpoint holds. Dropping the value releases them.
struct CheckpointLocks {
    shared: Arc<Wal2Shared>,
    slots: Vec<usize>,
    writer: bool,
    checkpointer: bool,
}

impl Drop for CheckpointLocks {
    fn drop(&mut self) {
        let mut st = self.shared.state.write();
        for slot in &self.slots {
            st.exclusive[*slot] = false;
        }
        if self.writer {
            st.writer = false;
        }
        if self.checkpointer {
            st.checkpointer = false;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CheckpointKind {
    /// Copy the file that is not current into the database file. Passive and
    /// full checkpoints do this, as all checkpoints of SQLite wal2 do.
    Other,
    /// Copy both files into the database file and truncate them. Restart and
    /// truncate checkpoints do this. They need all readers and the writer to
    /// stop.
    Drain,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CheckpointPhase {
    SyncLogs,
    Read,
    Write,
    SyncDb,
    /// Truncate the log file at this index of [Checkpoint::truncate_order].
    TruncateLog(usize),
    /// Sync the log file at this index of [Checkpoint::truncate_order].
    SyncTruncatedLog(usize),
    Finish,
}

/// A page to copy: the page number, the log file and the local frame.
#[derive(Clone, Copy)]
struct CopyItem {
    page: u64,
    log: usize,
    frame: u64,
}

struct Checkpoint {
    kind: CheckpointKind,
    phase: CheckpointPhase,
    sync_mode: SyncMode,
    _locks: CheckpointLocks,
    files: [Option<Arc<dyn File>>; 2],
    page_sizes: [u32; 2],
    items: Vec<CopyItem>,
    next_item: usize,
    pending: Option<Completion>,
    pages: Arc<Mutex<BTreeMap<usize, Arc<Buffer>>>>,
    write_done: Arc<AtomicBool>,
    write_error: Arc<crate::sync::OnceLock<CompletionError>>,
    /// The checkpointed file, for [CheckpointKind::Other].
    target: usize,
    /// The order in which a drain truncates the log files: the older file
    /// first. If the newer file lost its frames and the older file kept its
    /// frames, recovery would replay the older frames over newer pages in the
    /// database file. If only the older file is empty, recovery reads only the
    /// newer file, or nothing when `-wal` is empty, and both are correct.
    truncate_order: [usize; 2],
    wal_max_frame: u64,
    backfilled: u64,
}

/// The wal2 log of one connection.
pub(crate) struct Wal2File {
    io: Arc<dyn IO>,
    buffer_pool: Arc<BufferPool>,
    shared: Arc<Wal2Shared>,
    io_ctx: RwLock<IOContext>,
    /// Lock `local` before the shared state, never after it.
    local: Mutex<Local>,
    checkpoint: Mutex<Option<Checkpoint>>,
    /// Frames were appended that no successful sync covers yet.
    dirty: Arc<AtomicBool>,
}

impl fmt::Debug for Wal2File {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let local = self.local.lock();
        f.debug_struct("Wal2File")
            .field("snapshot", &local.snap)
            .field("read_slot", &local.read_slot)
            .field("writer", &local.writer)
            .finish()
    }
}

impl Wal2File {
    pub(crate) fn new(
        io: Arc<dyn IO>,
        shared: Arc<Wal2Shared>,
        buffer_pool: Arc<BufferPool>,
    ) -> Self {
        Self {
            io,
            buffer_pool,
            shared,
            io_ctx: RwLock::new(IOContext::default()),
            local: Mutex::new(Local::default()),
            checkpoint: Mutex::new(None),
            dirty: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl Wal for Wal2File {
    fn begin_read_tx(&self) -> Result<bool> {
        let mut local = self.local.lock();
        turso_assert!(local.read_slot == 0, "read transaction already open");
        let mut st = self.shared.state.write();
        let slot = read_slot(st.current, st.other_done());
        if st.exclusive[slot] {
            return Err(LimboError::Busy);
        }
        st.readers[slot] += 1;
        local.read_slot = slot;
        local.snap = Snapshot::of(&st);
        let changed = local.seen_change_counter != Some(st.change_counter);
        local.seen_change_counter = Some(st.change_counter);
        Ok(changed)
    }

    fn mvcc_refresh_if_db_changed(&self) -> bool {
        let mut local = self.local.lock();
        let st = self.shared.state.read();
        let changed = local.seen_change_counter != Some(st.change_counter);
        local.seen_change_counter = Some(st.change_counter);
        changed
    }

    fn begin_write_tx(&self, allowed_auto_actions: WalAutoActions) -> Result<()> {
        let mut local = self.local.lock();
        turso_assert!(
            local.read_slot != 0,
            "must have a read transaction to begin a write transaction"
        );
        turso_assert!(!local.writer, "write lock already held by this connection");
        let mut st = self.shared.state.write();
        if st.writer {
            return Err(LimboError::Busy);
        }
        if local.snap.change_counter != st.change_counter || local.snap.generation != st.generation
        {
            return Err(LimboError::BusySnapshot);
        }
        st.writer = true;
        local.writer = true;
        if allowed_auto_actions.contains(WalAutoActions::Restart) {
            self.try_switch(&mut st, &mut local);
        }
        Ok(())
    }

    fn end_read_tx(&self) {
        let mut local = self.local.lock();
        if local.read_slot == 0 {
            return;
        }
        let mut st = self.shared.state.write();
        turso_assert!(st.readers[local.read_slot] > 0, "wal2 read slot underflow");
        st.readers[local.read_slot] -= 1;
        local.read_slot = 0;
    }

    fn end_write_tx(&self) {
        let mut local = self.local.lock();
        turso_assert!(local.writer, "end_write_tx without the write lock");
        let mut st = self.shared.state.write();
        st.writer = false;
        local.writer = false;
    }

    fn holds_read_lock(&self) -> bool {
        self.local.lock().read_slot != 0
    }

    fn holds_write_lock(&self) -> bool {
        self.local.lock().writer
    }

    fn should_checkpoint_on_close(&self) -> bool {
        true
    }

    fn find_frame(&self, page_id: u64, frame_watermark: Option<u64>) -> Result<Option<u64>> {
        if frame_watermark.is_some() {
            return Err(not_supported("a frame watermark"));
        }
        let snap = self.local.lock().snap;
        let st = self.shared.state.read();
        let cur = snap.current;
        if let Some(frame) = latest_frame(&st.logs[cur], page_id, snap.max_frame[cur]) {
            return Ok(Some(snap.base[cur] + frame));
        }
        if snap.use_other {
            let other = 1 - cur;
            if let Some(frame) = latest_frame(&st.logs[other], page_id, snap.max_frame[other]) {
                return Ok(Some(snap.base[other] + frame));
            }
        }
        Ok(None)
    }

    fn read_frame(
        &self,
        frame_id: u64,
        page: PageRef,
        buffer_pool: Arc<BufferPool>,
        group: Option<&mut CompletionGroup>,
    ) -> Result<Completion> {
        let snap = self.local.lock().snap;
        let cur = snap.current;
        // Each frame of the other file comes before each frame of the current file.
        let log_idx = if frame_id > snap.base[cur] {
            cur
        } else {
            1 - cur
        };
        turso_assert!(
            frame_id > snap.base[log_idx],
            "wal2 frame id must belong to a log of the snapshot",
            { "frame_id": frame_id, "base": snap.base[log_idx] }
        );
        let local_frame = frame_id - snap.base[log_idx];
        let (file, page_size, epoch_at_issue) = {
            let st = self.shared.state.read();
            let log = &st.logs[log_idx];
            let file = log
                .file
                .clone()
                .ok_or_else(|| LimboError::InternalError("wal2 log file is not open".into()))?;
            (file, log.header.page_size, st.epoch)
        };
        let offset = frame_offset(local_frame, page_size);
        page.set_locked();
        let frame = page.clone();
        let page_idx = page.get().id();
        let complete = Box::new(
            move |res: std::result::Result<(Arc<Buffer>, i32), CompletionError>| {
                let Ok((buf, bytes_read)) = res else {
                    page.clear_locked();
                    page.clear_wal_tag();
                    return None;
                };
                let buf_len = buf.len();
                if bytes_read != buf_len as i32 {
                    page.clear_locked();
                    page.clear_wal_tag();
                    return Some(CompletionError::ShortReadWalFrame {
                        offset,
                        expected: buf_len,
                        actual: bytes_read.max(0) as usize,
                    });
                }
                finish_read_page(page.get().id(), buf, frame.clone());
                frame.set_wal_tag(frame_id, epoch_at_issue);
                None
            },
        );
        begin_read_wal_frame(
            file.as_ref(),
            offset + WAL_FRAME_HEADER_SIZE as u64,
            buffer_pool,
            complete,
            page_idx,
            &self.io_ctx.read(),
            group,
        )
    }

    fn read_frames_batch(
        &self,
        _start_frame: u64,
        _pages: &[PageRef],
        _buffer_pool: Arc<BufferPool>,
        _scratch_buf: Option<Arc<Buffer>>,
        _group: Option<&mut CompletionGroup>,
    ) -> Result<Completion> {
        Err(not_supported("a batched frame read"))
    }

    fn read_frame_raw(&self, _frame_id: u64, _frame: Arc<Buffer>) -> Result<Completion> {
        Err(not_supported("a raw frame read"))
    }

    fn write_frame_raw(
        &self,
        _buffer_pool: Arc<BufferPool>,
        _frame_id: u64,
        _page_id: u64,
        _db_size: u64,
        _page: &[u8],
        _sync_type: FileSyncType,
    ) -> Result<()> {
        Err(not_supported("a raw frame write"))
    }

    fn prepare_wal_start(&self, page_sz: PageSize) -> Result<Option<Completion>> {
        let mut local = self.local.lock();
        let mut st = self.shared.state.write();
        let cur = st.current;
        if st.logs[cur].header_synced {
            return Ok(None);
        }
        turso_assert!(
            st.logs[cur].max_frame == 0,
            "a wal2 log with frames must have a synced header"
        );
        let other = st.other();
        let (checkpoint_seq, salts) = if st.logs[other].max_frame > 0 {
            // The rule of walFrames() in SQLite wal2, which recovery uses to
            // find that this file follows the other one.
            (
                st.logs[other].header.checkpoint_seq.wrapping_add(1) & 0x0F,
                st.logs[other].last_checksum,
            )
        } else {
            // A fresh start: both files are empty. Use the checkpoint
            // sequence of a header that the other file may still hold. Then
            // recovery cannot take the old frames of that file to follow this
            // file, and keeps this file.
            turso_assert!(cur == 0, "a fresh wal2 start uses the -wal file");
            (
                st.logs[other]
                    .disk_ckpt
                    .filter(|seq| *seq <= 0x0F)
                    .unwrap_or(0),
                (
                    self.io.generate_random_number() as u32,
                    self.io.generate_random_number() as u32,
                ),
            )
        };
        let mut header = WalHeader {
            magic: if cfg!(target_endian = "big") {
                WAL_MAGIC_BE
            } else {
                WAL_MAGIC_LE
            },
            file_format: WAL2_FILE_FORMAT,
            page_size: page_sz.get(),
            checkpoint_seq,
            salt_1: salts.0,
            salt_2: salts.1,
            checksum_1: 0,
            checksum_2: 0,
        };
        let prefix = &header.as_bytes()[..WAL_HEADER_SIZE - 8];
        let use_native = (header.magic & 1) != 0;
        let checksum = checksum_wal(prefix, &header, (0, 0), use_native);
        header.checksum_1 = checksum.0;
        header.checksum_2 = checksum.1;
        let log = &mut st.logs[cur];
        log.header = header;
        log.disk_ckpt = Some(checkpoint_seq);
        log.last_checksum = checksum;
        let file = log
            .file
            .clone()
            .ok_or_else(|| LimboError::InternalError("wal2 log file is not open".into()))?;
        drop(st);
        local.snap.max_frame[cur] = 0;
        local.snap.last_checksum = checksum;
        drop(local);
        tracing::debug!("wal2: new header for log {cur}: {header:?}");
        let mut group = CompletionGroup::new(|_| {});
        let _c = begin_write_wal_header(file.as_ref(), &header, Some(&mut group))?;
        Ok(Some(group.build()))
    }

    fn prepare_wal_finish(&self, sync_type: FileSyncType) -> Result<Completion> {
        let (file, cur, generation) = {
            let st = self.shared.state.read();
            let cur = st.current;
            let file = st.logs[cur]
                .file
                .clone()
                .ok_or_else(|| LimboError::InternalError("wal2 log file is not open".into()))?;
            (file, cur, st.generation)
        };
        let shared = self.shared.clone();
        file.sync(
            Completion::new_sync(move |res| {
                if res.is_err() {
                    return;
                }
                let mut st = shared.state.write();
                if st.current == cur && st.generation == generation {
                    st.logs[cur].header_synced = true;
                }
            }),
            sync_type,
        )
    }

    fn prepare_frames(
        &self,
        pages: &[PageRef],
        page_sz: PageSize,
        db_size_on_commit: Option<u32>,
        prev: Option<&PreparedFrames>,
    ) -> Result<PreparedFrames> {
        turso_assert!(
            !pages.is_empty(),
            "prepare_frames requires at least one page"
        );
        let local = self.local.lock();
        let (header, base, epoch, cur) = {
            let st = self.shared.state.read();
            let cur = st.current;
            turso_assert!(
                st.logs[cur].header_synced,
                "wal2 log header must be synced before frames"
            );
            turso_assert!(local.snap.current == cur, "writer must use the current log");
            (st.logs[cur].header, st.logs[cur].base, st.epoch, cur)
        };
        turso_assert!(
            header.page_size == page_sz.get(),
            "page size mismatch between wal2 header and requested",
            { "header_page_size": header.page_size, "requested_page_size": page_sz.get() }
        );
        let (mut rolling, mut next) = match prev {
            Some(p) => (p.final_checksum, p.final_max_frame - base + 1),
            None => (local.snap.last_checksum, local.snap.max_frame[cur] + 1),
        };
        drop(local);
        // The first frame of a generation chains from the header checksum.
        if next == 1 {
            rolling = (header.checksum_1, header.checksum_2);
        }
        let first = next;
        let page_transform = self.io_ctx.read().page_transform().clone();
        let mut bufs = Vec::with_capacity(pages.len());
        let mut metadata = Vec::with_capacity(pages.len());
        for (idx, page) in pages.iter().enumerate() {
            let page_number =
                u32::try_from(page.get().id()).map_err(|_| LimboError::IntegerOverflow)?;
            let db_size = if idx + 1 == pages.len() {
                db_size_on_commit.unwrap_or(0)
            } else {
                0
            };
            let (checksum, buf) = WalFile::prepare_transformed_frame(
                &self.buffer_pool,
                &header,
                rolling,
                page_number,
                db_size,
                page.get_contents().as_ptr(),
                &page_transform,
            )?;
            bufs.push(buf);
            metadata.push((page.clone(), base + next, checksum));
            rolling = checksum;
            next += 1;
        }
        Ok(PreparedFrames {
            offset: frame_offset(first, header.page_size),
            bufs,
            metadata,
            final_checksum: rolling,
            final_max_frame: base + next - 1,
            epoch,
        })
    }

    fn commit_prepared_frames(&self, prepared: &[PreparedFrames]) {
        let Some(last) = prepared.last() else {
            return;
        };
        let mut local = self.local.lock();
        let mut st = self.shared.state.write();
        let cur = st.current;
        turso_assert!(local.writer, "commit requires the write lock");
        let base = st.logs[cur].base;
        for batch in prepared {
            for (page, frame_id, _) in &batch.metadata {
                index_frame(&mut st.logs[cur], page.get().id() as u64, frame_id - base);
            }
        }
        local.snap.max_frame[cur] = last.final_max_frame - base;
        local.snap.last_checksum = last.final_checksum;
    }

    fn finalize_committed_pages(&self, prepared: &[PreparedFrames]) {
        for batch in prepared {
            for (page, frame_id, _) in &batch.metadata {
                page.clear_dirty();
                page.set_wal_tag(*frame_id, batch.epoch);
            }
        }
    }

    fn wal_file(&self) -> Result<Arc<dyn File>> {
        Ok(self.current_file()?.0)
    }

    fn write_frames_before_commit(
        &self,
        pages: Vec<PageRef>,
        page_sz: PageSize,
    ) -> Result<Completion> {
        let mut local = self.local.lock();
        let (header, base, epoch, cur, generation, file) = {
            let st = self.shared.state.read();
            let cur = st.current;
            turso_assert!(
                st.logs[cur].header_synced,
                "wal2 log header must be synced before frames"
            );
            turso_assert!(local.writer, "a spill requires the write lock");
            let file = st.logs[cur]
                .file
                .clone()
                .ok_or_else(|| LimboError::InternalError("wal2 log file is not open".into()))?;
            (
                st.logs[cur].header,
                st.logs[cur].base,
                st.epoch,
                cur,
                st.generation,
                file,
            )
        };
        turso_assert!(
            header.page_size == page_sz.get(),
            "page size mismatch between wal2 header and requested"
        );
        if pages.is_empty() {
            return Ok(CompletionGroup::new(|_| {}).build());
        }
        // A spill appends. Unlike the WAL, wal2 does not write over a frame of
        // the transaction, so the checksum chain is always valid.
        let first = local.snap.max_frame[cur] + 1;
        let mut rolling = if first == 1 {
            (header.checksum_1, header.checksum_2)
        } else {
            local.snap.last_checksum
        };
        let page_transform = self.io_ctx.read().page_transform().clone();
        let mut bufs = Vec::with_capacity(pages.len());
        for page in &pages {
            let page_number =
                u32::try_from(page.get().id()).map_err(|_| LimboError::IntegerOverflow)?;
            let (checksum, buf) = WalFile::prepare_transformed_frame(
                &self.buffer_pool,
                &header,
                rolling,
                page_number,
                0,
                page.get_contents().as_ptr(),
                &page_transform,
            )?;
            bufs.push(buf);
            rolling = checksum;
        }
        local.snap.max_frame[cur] = first + pages.len() as u64 - 1;
        local.snap.last_checksum = rolling;
        drop(local);
        self.dirty.store(true, Ordering::Release);
        let total_len: i32 = bufs.iter().map(|b| b.len() as i32).sum();
        let shared = self.shared.clone();
        // Make a frame visible in the index only after its write completes.
        let on_complete = move |res: std::result::Result<i32, CompletionError>| {
            let Ok(bytes_written) = res else {
                return;
            };
            turso_assert!(
                bytes_written == total_len,
                "pwritev wrote unexpected number of bytes",
                { "bytes_written": bytes_written, "expected": total_len }
            );
            {
                let mut st = shared.state.write();
                if st.current == cur && st.generation == generation {
                    for (page, frame) in pages.iter().zip(first..) {
                        index_frame(&mut st.logs[cur], page.get().id() as u64, frame);
                    }
                }
            }
            for (page, frame) in pages.iter().zip(first..) {
                page.set_wal_tag(base + frame, epoch);
            }
        };
        file.pwritev(
            frame_offset(first, header.page_size),
            bufs,
            Completion::new_write(on_complete),
        )
    }

    fn rewrite_stale_checksums(&self) -> IOResultOr<()> {
        Ok(IOResult::Done(()))
    }

    fn finish_append_frames_commit(&self) -> Result<()> {
        let mut local = self.local.lock();
        let mut st = self.shared.state.write();
        let cur = st.current;
        turso_assert!(local.writer, "commit requires the write lock");
        turso_assert!(local.snap.current == cur, "writer must use the current log");
        st.logs[cur].max_frame = local.snap.max_frame[cur];
        st.logs[cur].last_checksum = local.snap.last_checksum;
        st.change_counter = st.change_counter.wrapping_add(1);
        local.snap.change_counter = st.change_counter;
        local.seen_change_counter = Some(st.change_counter);
        Ok(())
    }

    fn should_checkpoint(&self, checkpoint_threshold: u32) -> bool {
        if checkpoint_threshold == 0 {
            return false;
        }
        // The rule of the wal hook in SQLite wal2: a checkpoint is due when
        // the other file holds frames that are not checkpointed.
        let st = self.shared.state.read();
        !st.other_done() && st.total_frames() >= u64::from(checkpoint_threshold)
    }

    fn checkpoint(
        &self,
        pager: &Pager,
        mode: CheckpointMode,
        sync_mode: SyncMode,
    ) -> IOResultOr<CheckpointResult> {
        self.checkpoint_inner(pager, mode, sync_mode, false)
            .inspect_err(|_| {
                let _ = self.checkpoint.lock().take();
            })
    }

    fn install_durable_backfill_proof(
        &self,
        _max_frame: u64,
        _db_size_pages: u32,
        _db_header_crc32c: u32,
        _sync_type: FileSyncType,
    ) -> Result<Option<Completion>> {
        Ok(None)
    }

    fn publish_backfill(&self, max_frame: u64) {
        // A wal2 checkpoint publishes its own result and reports no frames to
        // the pager, so the pager never calls this.
        turso_assert!(
            false,
            "wal2 does not publish a backfill through the pager",
            { "max_frame": max_frame }
        );
    }

    fn sync(&self, sync_type: FileSyncType) -> Result<Completion> {
        let (file, _) = self.current_file()?;
        let dirty = self.dirty.clone();
        file.sync(
            Completion::new_sync(move |res| {
                if res.is_ok() {
                    dirty.store(false, Ordering::Release);
                }
            }),
            sync_type,
        )
    }

    fn is_dirty(&self) -> bool {
        self.dirty.load(Ordering::Acquire)
    }

    fn get_max_frame_in_wal(&self) -> u64 {
        let st = self.shared.state.read();
        st.logs[st.current].base + st.logs[st.current].max_frame
    }

    fn get_checkpoint_seq(&self) -> u32 {
        self.shared.state.read().generation
    }

    fn checkpoint_epoch(&self) -> u32 {
        self.shared.state.read().epoch
    }

    fn get_max_frame(&self) -> u64 {
        self.local.lock().snap.max_virtual()
    }

    fn connection_wal_pos(&self) -> (u32, u64) {
        let local = self.local.lock();
        (local.snap.generation, local.snap.max_virtual())
    }

    fn min_pinned_read_frame(&self) -> Option<u64> {
        None
    }

    fn backfill_frame(&self) -> u64 {
        let st = self.shared.state.read();
        if st.other_done() {
            st.logs[st.current].base
        } else {
            st.logs[st.other()].base
        }
    }

    fn rollback(&self, rollback_to: Option<RollbackTo>) {
        let mut local = self.local.lock();
        if !local.writer {
            return;
        }
        let mut st = self.shared.state.write();
        let cur = st.current;
        let base = st.logs[cur].base;
        let (frame, checksum) = match rollback_to {
            Some(r) => {
                turso_assert!(
                    r.checkpoint_seq == st.generation,
                    "savepoint WAL position must be from the current wal2 generation",
                    { "savepoint_generation": r.checkpoint_seq, "generation": st.generation }
                );
                turso_assert!(
                    r.frame >= base + st.logs[cur].max_frame,
                    "savepoint WAL position must not be behind the committed frames"
                );
                (r.frame - base, r.checksum)
            }
            None => (st.logs[cur].max_frame, st.logs[cur].last_checksum),
        };
        st.logs[cur].drop_frames_after(frame);
        local.snap.max_frame[cur] = frame;
        local.snap.last_checksum = checksum;
    }

    fn abort_checkpoint(&self) {
        let _ = self.checkpoint.lock().take();
    }

    fn get_last_checksum(&self) -> (u32, u32) {
        self.local.lock().snap.last_checksum
    }

    fn changed_pages_after(&self, _frame_watermark: u64) -> Result<Vec<u32>> {
        Err(not_supported("a changed-pages query"))
    }

    fn set_io_context(&self, ctx: IOContext) {
        *self.io_ctx.write() = ctx;
    }

    fn truncate_wal(
        &self,
        result: &mut CheckpointResult,
        _sync_type: FileSyncType,
    ) -> IOResultOr<()> {
        // The drain truncated and synced both files already.
        result.wal_truncate_sent = true;
        result.wal_sync_sent = true;
        Ok(IOResult::Done(()))
    }

    fn try_begin_vacuum_checkpoint_lock(&self) -> Result<()> {
        let mut local = self.local.lock();
        let mut st = self.shared.state.write();
        if st.checkpointer {
            return Err(LimboError::Busy);
        }
        st.checkpointer = true;
        local.vacuum_checkpoint_lock = true;
        Ok(())
    }

    fn release_vacuum_checkpoint_lock(&self) {
        let mut local = self.local.lock();
        if !local.vacuum_checkpoint_lock {
            return;
        }
        let mut st = self.shared.state.write();
        st.checkpointer = false;
        local.vacuum_checkpoint_lock = false;
    }

    fn begin_vacuum_blocking_tx(&self) -> Result<()> {
        let mut local = self.local.lock();
        turso_assert!(
            local.read_slot == 0,
            "begin_vacuum_blocking_tx: must not already hold a read lock"
        );
        turso_assert!(
            !local.writer,
            "begin_vacuum_blocking_tx: must not already hold the write lock"
        );
        turso_assert!(!local.vacuum_slots, "VACUUM lock already held");
        let mut st = self.shared.state.write();
        if st.writer || !(1..SLOTS).all(|slot| st.slot_free(slot)) {
            return Err(LimboError::Busy);
        }
        for slot in 1..SLOTS {
            st.exclusive[slot] = true;
        }
        st.writer = true;
        local.writer = true;
        local.vacuum_slots = true;
        local.snap = Snapshot::of(&st);
        local.seen_change_counter = Some(st.change_counter);
        Ok(())
    }

    fn vacuum_checkpoint_with_held_lock(
        &self,
        pager: &Pager,
        sync_mode: SyncMode,
    ) -> IOResultOr<CheckpointResult> {
        self.checkpoint_inner(
            pager,
            CheckpointMode::Truncate {
                upper_bound_inclusive: None,
            },
            sync_mode,
            true,
        )
        .inspect_err(|_| {
            let _ = self.checkpoint.lock().take();
            self.release_vacuum_checkpoint_lock();
        })
    }

    fn release_vacuum_lock(&self) {
        let mut local = self.local.lock();
        turso_assert!(
            !local.writer,
            "release_vacuum_lock called while the write lock is still held"
        );
        if !local.vacuum_slots {
            return;
        }
        let mut st = self.shared.state.write();
        for slot in 1..SLOTS {
            st.exclusive[slot] = false;
        }
        local.vacuum_slots = false;
    }

    #[cfg(any(test, debug_assertions, feature = "test_helper"))]
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl Wal2File {
    /// Switches the current file if the rules of walRestartLog() in SQLite
    /// wal2 allow it. The caller holds the writer lock and a read slot.
    fn try_switch(&self, st: &mut Wal2State, local: &mut Local) {
        let cur = st.current;
        let new = 1 - cur;
        // The current file must be full, and the other file must be empty or
        // checkpointed, because the switch overwrites it. The writer must not
        // read the other file.
        if st.logs[cur].max_frame < WAL2_SWITCH_FRAMES
            || !st.other_done()
            || local.read_slot != read_slot(cur, true)
        {
            return;
        }
        // No other reader may read the other file. These are the three slots
        // that are not the slot of the writer.
        let first = 1 + usize::from(cur == 0);
        if !(first..first + 3).all(|slot| st.slot_free(slot)) {
            return;
        }
        let base = st.logs[cur].base + st.logs[cur].max_frame;
        st.logs[new].reset(base);
        st.current = new;
        st.other_checkpointed = false;
        st.generation = st.generation.wrapping_add(1);
        let slot = read_slot(new, false);
        st.readers[local.read_slot] -= 1;
        st.readers[slot] += 1;
        local.read_slot = slot;
        local.snap = Snapshot::of(st);
        tracing::debug!(
            "wal2: switched to log {new}, base={base}, generation={}",
            st.generation
        );
    }

    fn current_file(&self) -> Result<(Arc<dyn File>, usize)> {
        let st = self.shared.state.read();
        let cur = st.current;
        let file = st.logs[cur]
            .file
            .clone()
            .ok_or_else(|| LimboError::InternalError("wal2 log file is not open".into()))?;
        Ok((file, cur))
    }

    fn checkpoint_inner(
        &self,
        pager: &Pager,
        mode: CheckpointMode,
        sync_mode: SyncMode,
        checkpointer_held: bool,
    ) -> IOResultOr<CheckpointResult> {
        let mut guard = self.checkpoint.lock();
        loop {
            let Some(ckpt) = guard.as_mut() else {
                let kind = if mode.should_restart_log() {
                    CheckpointKind::Drain
                } else {
                    CheckpointKind::Other
                };
                match self.start_checkpoint(kind, sync_mode, checkpointer_held)? {
                    Ok(ckpt) => *guard = Some(ckpt),
                    Err(result) => return Ok(IOResult::Done(result)),
                }
                continue;
            };
            if let Some(c) = ckpt.pending.take() {
                if !c.finished() {
                    ckpt.pending = Some(c.clone());
                    io_yield_one!(c);
                }
                if let Some(err) = c.get_error() {
                    return Err(LimboError::CompletionError(err).into());
                }
            }
            let sync = ckpt.sync_mode != SyncMode::Off;
            match ckpt.phase {
                CheckpointPhase::SyncLogs => {
                    ckpt.phase = CheckpointPhase::Read;
                    if sync {
                        let mut group = CompletionGroup::new(|_| {});
                        for (idx, file) in ckpt.files.iter().enumerate() {
                            let Some(file) = file else { continue };
                            if ckpt.kind == CheckpointKind::Other && idx != ckpt.target {
                                continue;
                            }
                            let c = Completion::new_sync(|_| {});
                            let _c = start_in_group(Some(&mut group), c, |c| {
                                file.sync(c, pager.get_sync_type())
                            })?;
                        }
                        ckpt.pending = Some(group.build());
                    }
                }
                CheckpointPhase::Read => {
                    if ckpt.next_item == ckpt.items.len() {
                        ckpt.phase = CheckpointPhase::SyncDb;
                        continue;
                    }
                    let end = (ckpt.next_item + CHECKPOINT_BATCH_PAGES).min(ckpt.items.len());
                    let io_ctx = self.io_ctx.read();
                    let mut group = CompletionGroup::new(|_| {});
                    for item in &ckpt.items[ckpt.next_item..end] {
                        let file = ckpt.files[item.log].as_ref().ok_or_else(|| {
                            LimboError::InternalError("wal2 log file is not open".into())
                        })?;
                        let page_idx = item.page as usize;
                        let pages = ckpt.pages.clone();
                        let offset = frame_offset(item.frame, ckpt.page_sizes[item.log]);
                        let complete = Box::new(
                            move |res: std::result::Result<(Arc<Buffer>, i32), CompletionError>| {
                                let (buf, bytes_read) = match res {
                                    Ok(v) => v,
                                    Err(err) => return Some(err),
                                };
                                if bytes_read as usize != buf.len() {
                                    return Some(CompletionError::ShortReadWalFrame {
                                        offset,
                                        expected: buf.len(),
                                        actual: bytes_read.max(0) as usize,
                                    });
                                }
                                pages.lock().insert(page_idx, buf);
                                None
                            },
                        );
                        let _c = begin_read_wal_frame(
                            file.as_ref(),
                            offset + WAL_FRAME_HEADER_SIZE as u64,
                            self.buffer_pool.clone(),
                            complete,
                            page_idx,
                            &io_ctx,
                            Some(&mut group),
                        )?;
                    }
                    ckpt.next_item = end;
                    ckpt.phase = CheckpointPhase::Write;
                    ckpt.pending = Some(group.build());
                }
                CheckpointPhase::Write => {
                    if let Some(err) = ckpt.write_error.get() {
                        return Err(LimboError::CompletionError(*err).into());
                    }
                    let batch = std::mem::take(&mut *ckpt.pages.lock());
                    ckpt.write_done = Arc::new(AtomicBool::new(false));
                    let mut group = CompletionGroup::new(|_| {});
                    write_pages_vectored(
                        pager,
                        batch,
                        ckpt.write_done.clone(),
                        ckpt.write_error.clone(),
                        &mut group,
                    )?;
                    ckpt.phase = CheckpointPhase::Read;
                    ckpt.pending = Some(group.build());
                }
                CheckpointPhase::SyncDb => {
                    if let Some(err) = ckpt.write_error.get() {
                        return Err(LimboError::CompletionError(*err).into());
                    }
                    ckpt.phase = match ckpt.kind {
                        CheckpointKind::Other => CheckpointPhase::Finish,
                        CheckpointKind::Drain => CheckpointPhase::TruncateLog(0),
                    };
                    if sync && !ckpt.items.is_empty() {
                        let c = pager
                            .db_file
                            .sync(Completion::new_sync(|_| {}), pager.get_sync_type())?;
                        ckpt.pending = Some(c);
                    }
                }
                CheckpointPhase::TruncateLog(idx) => {
                    ckpt.phase = CheckpointPhase::SyncTruncatedLog(idx);
                    if let Some(file) = &ckpt.files[ckpt.truncate_order[idx]] {
                        ckpt.pending = Some(file.truncate(0, Completion::new_trunc(|_| {}))?);
                    }
                }
                CheckpointPhase::SyncTruncatedLog(idx) => {
                    ckpt.phase = if idx + 1 < ckpt.truncate_order.len() {
                        CheckpointPhase::TruncateLog(idx + 1)
                    } else {
                        CheckpointPhase::Finish
                    };
                    if let (true, Some(file)) = (sync, &ckpt.files[ckpt.truncate_order[idx]]) {
                        ckpt.pending =
                            Some(file.sync(Completion::new_sync(|_| {}), pager.get_sync_type())?);
                    }
                }
                CheckpointPhase::Finish => {
                    let ckpt = guard.take().expect("checkpoint state is set");
                    self.finish_checkpoint(&ckpt);
                    let result = CheckpointResult::new(ckpt.wal_max_frame, ckpt.backfilled, 0);
                    // Dropping `ckpt` releases the locks.
                    drop(ckpt);
                    return Ok(IOResult::Done(result));
                }
            }
        }
    }

    /// Takes the locks of a checkpoint and lists the pages to copy. Returns
    /// `Err(result)` when there is nothing to do.
    fn start_checkpoint(
        &self,
        kind: CheckpointKind,
        sync_mode: SyncMode,
        checkpointer_held: bool,
    ) -> Result<std::result::Result<Checkpoint, CheckpointResult>> {
        let mut local = self.local.lock();
        let mut st = self.shared.state.write();
        // A held checkpointer lock is released on an early return, as
        // `Wal::vacuum_checkpoint_with_held_lock` requires.
        let release_checkpointer = |st: &mut Wal2State, local: &mut Local| {
            if checkpointer_held {
                st.checkpointer = false;
                local.vacuum_checkpoint_lock = false;
            }
        };
        if !checkpointer_held && st.checkpointer {
            return Err(LimboError::Busy);
        }
        let cur = st.current;
        let other = st.other();
        let total = st.total_frames();
        let mut slots = Vec::new();
        let mut take_writer = false;
        let target;
        let backfilled;
        let mut items = Vec::new();
        match kind {
            CheckpointKind::Other => {
                target = other;
                if st.other_done() {
                    let done = if st.other_checkpointed {
                        st.logs[other].max_frame
                    } else {
                        0
                    };
                    release_checkpointer(&mut st, &mut local);
                    return Ok(Err(CheckpointResult::new(total, done, 0)));
                }
                // The readers in these slots read a part of the file only.
                let wanted = [1 + 2 * other, 2 + 2 * other];
                if !wanted.iter().all(|slot| st.slot_free(*slot)) {
                    release_checkpointer(&mut st, &mut local);
                    return Ok(Err(CheckpointResult::new(total, 0, 0)));
                }
                slots.extend(wanted);
                let log = &st.logs[other];
                for page in log.frames.keys() {
                    if let Some(frame) = latest_frame(log, *page, log.max_frame) {
                        items.push(CopyItem {
                            page: *page,
                            log: other,
                            frame,
                        });
                    }
                }
                backfilled = log.max_frame;
            }
            CheckpointKind::Drain => {
                target = cur;
                if local.read_slot != 0 {
                    release_checkpointer(&mut st, &mut local);
                    return Err(LimboError::Busy);
                }
                if st.writer && !local.writer {
                    release_checkpointer(&mut st, &mut local);
                    return Err(LimboError::Busy);
                }
                if !local.vacuum_slots {
                    if !(1..SLOTS).all(|slot| st.slot_free(slot)) {
                        release_checkpointer(&mut st, &mut local);
                        return Err(LimboError::Busy);
                    }
                    slots.extend(1..SLOTS);
                }
                take_writer = !local.writer;
                let mut newest: FxHashMap<u64, CopyItem> = FxHashMap::default();
                for log_idx in [other, cur] {
                    if log_idx == other && st.other_done() {
                        continue;
                    }
                    let log = &st.logs[log_idx];
                    for page in log.frames.keys() {
                        if let Some(frame) = latest_frame(log, *page, log.max_frame) {
                            newest.insert(
                                *page,
                                CopyItem {
                                    page: *page,
                                    log: log_idx,
                                    frame,
                                },
                            );
                        }
                    }
                }
                items.extend(newest.into_values());
                backfilled = total;
            }
        }
        items.sort_unstable_by_key(|item| item.page);
        for slot in &slots {
            st.exclusive[*slot] = true;
        }
        if take_writer {
            st.writer = true;
        }
        st.checkpointer = true;
        local.vacuum_checkpoint_lock = false;
        let files = [st.logs[0].file.clone(), st.logs[1].file.clone()];
        let page_sizes = [st.logs[0].header.page_size, st.logs[1].header.page_size];
        drop(st);
        drop(local);
        let locks = CheckpointLocks {
            shared: self.shared.clone(),
            slots,
            writer: take_writer,
            checkpointer: true,
        };
        turso_assert!(
            items
                .iter()
                .all(|item| PageSize::new(page_sizes[item.log]).is_some()),
            "a wal2 log with frames must have a valid page size"
        );
        tracing::debug!(
            "wal2: checkpoint {kind:?} of {} pages, total frames {total}",
            items.len()
        );
        Ok(Ok(Checkpoint {
            kind,
            phase: CheckpointPhase::SyncLogs,
            sync_mode,
            _locks: locks,
            files,
            page_sizes,
            items,
            next_item: 0,
            pending: None,
            pages: Arc::new(Mutex::new(BTreeMap::new())),
            write_done: Arc::new(AtomicBool::new(true)),
            write_error: Arc::new(crate::sync::OnceLock::new()),
            target,
            truncate_order: [other, cur],
            wal_max_frame: total,
            backfilled,
        }))
    }

    /// Publishes the result of a checkpoint whose IO is complete. The
    /// checkpoint still holds its locks.
    fn finish_checkpoint(&self, ckpt: &Checkpoint) {
        let mut local = self.local.lock();
        let mut st = self.shared.state.write();
        match ckpt.kind {
            CheckpointKind::Other => {
                turso_assert!(
                    st.other() == ckpt.target,
                    "the checkpointed log must stay the other log"
                );
                st.other_checkpointed = true;
            }
            CheckpointKind::Drain => {
                let cur = st.current;
                let base = st.logs[cur].base + st.logs[cur].max_frame;
                for log in &mut st.logs {
                    log.reset(base);
                    log.disk_ckpt = None;
                }
                st.current = 0;
                st.other_checkpointed = false;
                st.generation = st.generation.wrapping_add(1);
                st.epoch = st.epoch.wrapping_add(1);
                local.snap = Snapshot::of(&st);
            }
        }
    }
}

/// The WAL of a connection. It forwards each call to the WAL of the journal
/// mode of the database: the WAL or wal2. `PRAGMA journal_mode` changes the
/// mode while the connection is open, and the pager keeps one WAL for its
/// life, so the pager holds this value.
pub(crate) struct SwitchableWal {
    use_wal2: AtomicBool,
    wal: Arc<dyn Wal>,
    wal2: Arc<dyn Wal>,
}

impl fmt::Debug for SwitchableWal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.active().fmt(f)
    }
}

impl SwitchableWal {
    pub(crate) fn new(wal: Arc<dyn Wal>, wal2: Arc<dyn Wal>, use_wal2: bool) -> Self {
        Self {
            use_wal2: AtomicBool::new(use_wal2),
            wal,
            wal2,
        }
    }
}

// `turso_macros::delegate` cannot write this impl: `Wal` has a method with
// `cfg`, which `turso_macros::delegatable` does not support.
impl Wal for SwitchableWal {
    fn select_journal_wal(&self, wal2: bool) -> Result<()> {
        let active = self.active();
        if active.holds_write_lock() {
            return Err(LimboError::InternalError(
                "cannot change the journal WAL inside a write transaction".into(),
            ));
        }
        if active.holds_read_lock() {
            active.end_read_tx();
        }
        self.use_wal2.store(wal2, Ordering::Release);
        Ok(())
    }

    fn begin_read_tx(&self) -> Result<bool> {
        self.active().begin_read_tx()
    }
    fn mvcc_refresh_if_db_changed(&self) -> bool {
        self.active().mvcc_refresh_if_db_changed()
    }
    fn begin_write_tx(&self, allowed_auto_actions: WalAutoActions) -> Result<()> {
        self.active().begin_write_tx(allowed_auto_actions)
    }
    fn end_read_tx(&self) {
        self.active().end_read_tx()
    }
    fn end_write_tx(&self) {
        self.active().end_write_tx()
    }
    fn holds_read_lock(&self) -> bool {
        self.active().holds_read_lock()
    }
    fn holds_write_lock(&self) -> bool {
        self.active().holds_write_lock()
    }
    fn should_checkpoint_on_close(&self) -> bool {
        self.active().should_checkpoint_on_close()
    }
    fn find_frame(&self, page_id: u64, frame_watermark: Option<u64>) -> Result<Option<u64>> {
        self.active().find_frame(page_id, frame_watermark)
    }
    fn read_frame(
        &self,
        frame_id: u64,
        page: PageRef,
        buffer_pool: Arc<BufferPool>,
        group: Option<&mut CompletionGroup>,
    ) -> Result<Completion> {
        self.active().read_frame(frame_id, page, buffer_pool, group)
    }
    fn read_frames_batch(
        &self,
        start_frame: u64,
        pages: &[PageRef],
        buffer_pool: Arc<BufferPool>,
        scratch_buf: Option<Arc<Buffer>>,
        group: Option<&mut CompletionGroup>,
    ) -> Result<Completion> {
        self.active()
            .read_frames_batch(start_frame, pages, buffer_pool, scratch_buf, group)
    }
    fn read_frame_raw(&self, frame_id: u64, frame: Arc<Buffer>) -> Result<Completion> {
        self.active().read_frame_raw(frame_id, frame)
    }
    fn write_frame_raw(
        &self,
        buffer_pool: Arc<BufferPool>,
        frame_id: u64,
        page_id: u64,
        db_size: u64,
        page: &[u8],
        sync_type: FileSyncType,
    ) -> Result<()> {
        self.active()
            .write_frame_raw(buffer_pool, frame_id, page_id, db_size, page, sync_type)
    }
    fn prepare_wal_start(&self, page_sz: PageSize) -> Result<Option<Completion>> {
        self.active().prepare_wal_start(page_sz)
    }
    fn prepare_wal_finish(&self, sync_type: FileSyncType) -> Result<Completion> {
        self.active().prepare_wal_finish(sync_type)
    }
    fn prepare_frames(
        &self,
        pages: &[PageRef],
        page_sz: PageSize,
        db_size_on_commit: Option<u32>,
        prev: Option<&PreparedFrames>,
    ) -> Result<PreparedFrames> {
        self.active()
            .prepare_frames(pages, page_sz, db_size_on_commit, prev)
    }
    fn commit_prepared_frames(&self, prepared: &[PreparedFrames]) {
        self.active().commit_prepared_frames(prepared)
    }
    fn finalize_committed_pages(&self, prepared: &[PreparedFrames]) {
        self.active().finalize_committed_pages(prepared)
    }
    fn wal_file(&self) -> Result<Arc<dyn File>> {
        self.active().wal_file()
    }
    fn write_frames_before_commit(
        &self,
        pages: Vec<PageRef>,
        page_sz: PageSize,
    ) -> Result<Completion> {
        self.active().write_frames_before_commit(pages, page_sz)
    }
    fn rewrite_stale_checksums(&self) -> IOResultOr<()> {
        self.active().rewrite_stale_checksums()
    }
    fn finish_append_frames_commit(&self) -> Result<()> {
        self.active().finish_append_frames_commit()
    }
    fn should_checkpoint(&self, checkpoint_threshold: u32) -> bool {
        self.active().should_checkpoint(checkpoint_threshold)
    }
    fn checkpoint(
        &self,
        pager: &Pager,
        mode: CheckpointMode,
        sync_mode: SyncMode,
    ) -> IOResultOr<CheckpointResult> {
        self.active().checkpoint(pager, mode, sync_mode)
    }
    fn install_durable_backfill_proof(
        &self,
        max_frame: u64,
        db_size_pages: u32,
        db_header_crc32c: u32,
        sync_type: FileSyncType,
    ) -> Result<Option<Completion>> {
        self.active().install_durable_backfill_proof(
            max_frame,
            db_size_pages,
            db_header_crc32c,
            sync_type,
        )
    }
    fn publish_backfill(&self, max_frame: u64) {
        self.active().publish_backfill(max_frame)
    }
    fn sync(&self, sync_type: FileSyncType) -> Result<Completion> {
        self.active().sync(sync_type)
    }
    fn is_dirty(&self) -> bool {
        self.active().is_dirty()
    }
    fn get_max_frame_in_wal(&self) -> u64 {
        self.active().get_max_frame_in_wal()
    }
    fn get_checkpoint_seq(&self) -> u32 {
        self.active().get_checkpoint_seq()
    }
    fn checkpoint_epoch(&self) -> u32 {
        self.active().checkpoint_epoch()
    }
    fn get_max_frame(&self) -> u64 {
        self.active().get_max_frame()
    }
    fn connection_wal_pos(&self) -> (u32, u64) {
        self.active().connection_wal_pos()
    }
    fn min_pinned_read_frame(&self) -> Option<u64> {
        self.active().min_pinned_read_frame()
    }
    fn backfill_frame(&self) -> u64 {
        self.active().backfill_frame()
    }
    fn rollback(&self, rollback_to: Option<RollbackTo>) {
        self.active().rollback(rollback_to)
    }
    fn abort_checkpoint(&self) {
        self.active().abort_checkpoint()
    }
    fn get_last_checksum(&self) -> (u32, u32) {
        self.active().get_last_checksum()
    }
    fn changed_pages_after(&self, frame_watermark: u64) -> Result<Vec<u32>> {
        self.active().changed_pages_after(frame_watermark)
    }
    fn set_io_context(&self, ctx: IOContext) {
        // Both WALs keep the context, so a mode change keeps it.
        self.wal.set_io_context(ctx.clone());
        self.wal2.set_io_context(ctx);
    }
    fn truncate_wal(
        &self,
        result: &mut CheckpointResult,
        sync_type: FileSyncType,
    ) -> IOResultOr<()> {
        self.active().truncate_wal(result, sync_type)
    }
    fn try_begin_vacuum_checkpoint_lock(&self) -> Result<()> {
        self.active().try_begin_vacuum_checkpoint_lock()
    }
    fn release_vacuum_checkpoint_lock(&self) {
        self.active().release_vacuum_checkpoint_lock()
    }
    fn begin_vacuum_blocking_tx(&self) -> Result<()> {
        self.active().begin_vacuum_blocking_tx()
    }
    fn vacuum_checkpoint_with_held_lock(
        &self,
        pager: &Pager,
        sync_mode: SyncMode,
    ) -> IOResultOr<CheckpointResult> {
        self.active()
            .vacuum_checkpoint_with_held_lock(pager, sync_mode)
    }
    fn release_vacuum_lock(&self) {
        self.active().release_vacuum_lock()
    }
    #[cfg(any(test, debug_assertions, feature = "test_helper"))]
    fn as_any(&self) -> &dyn std::any::Any {
        self.active().as_any()
    }
}

impl SwitchableWal {
    #[inline]
    fn active(&self) -> &dyn Wal {
        if self.use_wal2.load(Ordering::Acquire) {
            self.wal2.as_ref()
        } else {
            self.wal.as_ref()
        }
    }
}

/// The path of the second log file.
fn wal2_path(wal_path: &str) -> String {
    format!("{wal_path}2")
}

/// The read slot of a reader whose current file is `current`. `other_done`
/// is true when the other file is empty or checkpointed, so the reader does
/// not read it.
fn read_slot(current: usize, other_done: bool) -> usize {
    1 + current * 2 + usize::from(usize::from(other_done) == current)
}

/// The newest local frame of `page` in `log` that is not after `max_frame`.
fn latest_frame(log: &Log, page: u64, max_frame: u64) -> Option<u64> {
    let frames = log.frames.get(&page)?;
    let end = frames.partition_point(|&frame| frame <= max_frame);
    frames[..end].last().copied()
}

/// Adds `frame` to the sorted frame list of `page`.
fn index_frame(log: &mut Log, page: u64, frame: u64) {
    let frames = log.frames.entry(page).or_default();
    let pos = frames.partition_point(|&f| f < frame);
    if frames.get(pos) != Some(&frame) {
        frames.insert(pos, frame);
    }
    log.indexed_max = log.indexed_max.max(frame);
}

/// The byte offset of local frame `frame` in a log with pages of `page_size`.
fn frame_offset(frame: u64, page_size: u32) -> u64 {
    turso_assert!(frame > 0, "wal2 frames are one-based");
    WAL_HEADER_SIZE as u64 + (frame - 1) * (u64::from(page_size) + WAL_FRAME_HEADER_SIZE as u64)
}

fn not_supported(what: &str) -> LimboError {
    LimboError::InvalidArgument(format!("{what} is not supported in wal2 journal mode"))
}

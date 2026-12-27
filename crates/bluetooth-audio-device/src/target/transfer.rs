//! BandMusic song-transfer receiver (BandMusic fork addition).
//!
//! Listens on CanopusConnect as module `bluetooth_audio` (firmware
//! 3.101.043 only, like the QuickApp bridge) and writes songs the phone
//! streams in DATA frames into the QuickApp music directory, then merges
//! `bandmusic-import.json` so the app picks the song up on next open.
//! Protocol: `docs/transfer-protocol.md`. Pure protocol logic lives in
//! `canopus_bluetooth_audio_core::transfer`; this file is the connect
//! callback plus file I/O through the Supervisor FS service (`ctx->fs`),
//! which is the only route that can mkdir/stat/rename outside `/data`.
//!
//! Threading: the connect callback runs on the module/UI task and must
//! return promptly; a 2 KiB seek+write per DATA frame is the bulk of the
//! work. Session state is guarded by a spinlock taken only here; the
//! QuickApp snapshot reads atomics and never blocks.

use core::ffi::{c_char, c_void};
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, Ordering};

use canopus_abi::{
    CONNECT_BINARY, CanopusContext, CanopusFsDirent, CanopusFsObj, CanopusFsStat, ContextV1,
    FS_CREATE, FS_RDWR, FS_SEEK_SET, SVC_FS, WAKELOCK_SCREEN, services_has,
};
use canopus_bluetooth_audio_core::transfer::{
    self, BeginMeta, Crc32, FRAME_ABORT, FRAME_BEGIN, FRAME_DATA, FRAME_END, FRAME_QUERY, Receiver,
    StateSnapshot, Text,
};

/// Candidate QuickApp music directories, in probe order. The first one
/// containing `index.json` wins (that is where the app actually lives);
/// otherwise each is created and tried in order.
const CANDIDATE_DIRS: [&str; 3] = [
    "/data/app/com.firefly.bandmusic/files/music",
    "/data/app/com.firefly.bandmusic/data/music",
    "/data/quickapp/app/com.firefly.bandmusic/files/music",
];

const PATH_CAP: usize = 192;
const IMPORT_CAP: usize = 32 * 1024;
pub(crate) const SEND_CAP: usize = 480; // CANOPUS_CONNECT_DATA_MAX

static CONTEXT: AtomicPtr<ContextV1> = AtomicPtr::new(core::ptr::null_mut());
static LOCK: AtomicBool = AtomicBool::new(false);

// Snapshot for the QuickApp bridge / QUERY, readable without the lock.
static SNAP_RECEIVING: AtomicBool = AtomicBool::new(false);
static SNAP_DONE: AtomicBool = AtomicBool::new(false);
static SNAP_RECEIVED: AtomicU32 = AtomicU32::new(0);
static SNAP_SIZE: AtomicU32 = AtomicU32::new(0);
static SNAP_ID_LEN: AtomicU32 = AtomicU32::new(0);
static mut SNAP_ID: [u8; 48] = [0; 48];

struct Session {
    receiver: Receiver,
    dir: Text<64>,
    fd: i32,
    wake_lock: i32, // <=0: none held
}

static mut SESSION: Option<Session> = None;
/// Last finished/aborted transfer, for QUERY/STATE after the session ends.
static mut LAST_ID: Text<48> = Text::from_str_const("");
static mut LAST_DIR: Text<64> = Text::from_str_const("");
static mut LAST_RECEIVED: u32 = 0;
static mut LAST_SIZE: u32 = 0;
static mut LAST_DONE: bool = false;
/// Latest reply that could not be queued (2-slot event queue busy);
/// retried on the next inbound frame. A newer reply replaces it: ACKs
/// supersede each other and DONE is always the last word.
static mut PENDING: [u8; SEND_CAP] = [0; SEND_CAP];
static mut PENDING_LEN: usize = 0;
static mut IMPORT_BUF: [u8; IMPORT_CAP] = [0; IMPORT_CAP];
static mut IMPORT_OUT: [u8; IMPORT_CAP + 512] = [0; IMPORT_CAP + 512];

pub fn bind_context(ctx: *const ContextV1) {
    CONTEXT.store(ctx.cast_mut(), Ordering::Release);
}

/// Registers the connect listener. Best-effort: failure leaves the module
/// without the transfer channel and must not fail activation. Only the
/// .043 target has both the L2 backend and the measured QuickApp layout.
pub fn register(ctx: *const ContextV1) {
    bind_context(ctx);
    #[cfg(feature = "target-xiaomi-band-10-pro-3-101-043")]
    {
        let _ = canopus_runtime::connect::listen(
            ctx.cast::<CanopusContext>(),
            on_connect,
            core::ptr::null_mut(),
        );
    }
}

pub struct Snapshot {
    pub receiving: bool,
    pub id: Text<48>,
    pub received: u32,
    pub size: u32,
    pub done: bool,
}

pub fn snapshot() -> Snapshot {
    let len = (SNAP_ID_LEN.load(Ordering::Acquire) as usize).min(48);
    // SAFETY: SNAP_ID is only written under LOCK before SNAP_ID_LEN is
    // published with Release ordering; a torn read can at worst show a
    // stale id in the UI snapshot.
    let bytes = unsafe { &*core::ptr::addr_of!(SNAP_ID) };
    Snapshot {
        receiving: SNAP_RECEIVING.load(Ordering::Acquire),
        id: Text::from_str(core::str::from_utf8(&bytes[..len]).unwrap_or("")).unwrap_or_default(),
        received: SNAP_RECEIVED.load(Ordering::Acquire),
        size: SNAP_SIZE.load(Ordering::Acquire),
        done: SNAP_DONE.load(Ordering::Acquire),
    }
}

fn publish_snapshot(receiving: bool, id: &str, received: u32, size: u32, done: bool) {
    // SAFETY: called only under LOCK.
    unsafe {
        let buf = &mut *core::ptr::addr_of_mut!(SNAP_ID);
        buf[..id.len()].copy_from_slice(id.as_bytes());
    }
    SNAP_ID_LEN.store(id.len() as u32, Ordering::Release);
    SNAP_RECEIVED.store(received, Ordering::Release);
    SNAP_SIZE.store(size, Ordering::Release);
    SNAP_DONE.store(done, Ordering::Release);
    SNAP_RECEIVING.store(receiving, Ordering::Release);
}

struct Guard;
impl Guard {
    fn lock() -> Self {
        while LOCK
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
        Guard
    }
}
impl Drop for Guard {
    fn drop(&mut self) {
        LOCK.store(false, Ordering::Release);
    }
}

pub(crate) fn ctx() -> *const CanopusContext {
    CONTEXT.load(Ordering::Acquire).cast::<CanopusContext>()
}

pub(crate) fn now_ms() -> u32 {
    super::audio_stream::monotonic_ms().unwrap_or(0)
}

// ---- Supervisor FS wrappers ------------------------------------------------

fn fs() -> Option<*const CanopusFsObj> {
    let ctx = ctx();
    if ctx.is_null() {
        return None;
    }
    let fs = unsafe { (*ctx).fs };
    if fs.is_null() { None } else { Some(fs) }
}

fn path_buf(path: &str) -> Option<[u8; PATH_CAP]> {
    if path.len() >= PATH_CAP {
        return None;
    }
    let mut buf = [0u8; PATH_CAP];
    buf[..path.len()].copy_from_slice(path.as_bytes());
    Some(buf)
}

pub(crate) fn fs_stat_size(path: &str) -> Option<u32> {
    let fs = fs()?;
    let buf = path_buf(path)?;
    let mut stat = CanopusFsStat {
        size: 0,
        is_dir: 0,
        _pad: [0; 3],
        mtime: 0,
    };
    let rc = unsafe { ((*fs).stat)(ctx().cast(), buf.as_ptr().cast::<c_char>(), &mut stat) };
    if rc < 0 { None } else { Some(stat.size) }
}

pub(crate) fn fs_mkdir(path: &str) -> bool {
    let Some(fs) = fs() else { return false };
    let Some(buf) = path_buf(path) else {
        return false;
    };
    // Existing directories are fine; callers verify by opening files.
    let rc = unsafe { ((*fs).mkdir)(ctx().cast(), buf.as_ptr().cast::<c_char>()) };
    rc >= 0 || fs_stat_size(path).is_some()
}

/// mkdir -p for an absolute path (each prefix, ignoring failures).
fn ensure_dir_chain(dir: &str) {
    let mut end = 1;
    while end <= dir.len() {
        if end == dir.len() || dir.as_bytes()[end] == b'/' {
            let _ = fs_mkdir(&dir[..end]);
        }
        end += 1;
    }
}

pub(crate) fn fs_open(path: &str, flags: u32) -> Option<i32> {
    let fs = fs()?;
    let buf = path_buf(path)?;
    let fd = unsafe { ((*fs).open)(ctx().cast(), buf.as_ptr().cast::<c_char>(), flags) };
    if fd < 0 { None } else { Some(fd) }
}

pub(crate) fn fs_close(fd: i32) {
    if fd < 0 {
        return;
    }
    if let Some(fs) = fs() {
        unsafe { ((*fs).close)(ctx().cast(), fd) };
    }
}

pub(crate) fn fs_sync(fd: i32) -> bool {
    match fs() {
        Some(fs) => unsafe { ((*fs).sync)(ctx().cast(), fd) >= 0 },
        None => false,
    }
}

pub(crate) fn fs_seek(fd: i32, offset: u32) -> bool {
    match fs() {
        Some(fs) => {
            let rc = unsafe { ((*fs).seek)(ctx().cast(), fd, i64::from(offset), FS_SEEK_SET) };
            rc == i64::from(offset)
        }
        None => false,
    }
}

pub(crate) fn fs_write_all_fd(fd: i32, data: &[u8]) -> bool {
    let Some(fs) = fs() else { return false };
    let mut written = 0;
    while written < data.len() {
        let rc = unsafe {
            ((*fs).write)(
                ctx().cast(),
                fd,
                data[written..].as_ptr().cast::<c_void>(),
                (data.len() - written) as u32,
            )
        };
        if rc <= 0 {
            return false;
        }
        written += rc as usize;
    }
    true
}

pub(crate) fn fs_read_fd(fd: i32, buf: &mut [u8]) -> Option<usize> {
    let fs = fs()?;
    let rc = unsafe {
        ((*fs).read)(
            ctx().cast(),
            fd,
            buf.as_mut_ptr().cast::<c_void>(),
            buf.len() as u32,
        )
    };
    if rc < 0 { None } else { Some(rc as usize) }
}

fn fs_remove(path: &str) {
    let _ = fs_remove_ok(path);
}

pub(crate) fn fs_remove_ok(path: &str) -> bool {
    match (fs(), path_buf(path)) {
        (Some(fs), Some(buf)) => unsafe {
            ((*fs).remove)(ctx().cast(), buf.as_ptr().cast::<c_char>()) >= 0
        },
        _ => false,
    }
}

/// Full stat for the file service: (size, is_dir, mtime).
pub(crate) fn fs_stat_full(path: &str) -> Option<(u32, bool, u32)> {
    let fs = fs()?;
    let buf = path_buf(path)?;
    let mut stat = CanopusFsStat {
        size: 0,
        is_dir: 0,
        _pad: [0; 3],
        mtime: 0,
    };
    let rc = unsafe { ((*fs).stat)(ctx().cast(), buf.as_ptr().cast::<c_char>(), &mut stat) };
    if rc < 0 {
        None
    } else {
        Some((stat.size, stat.is_dir != 0, stat.mtime))
    }
}

/// Raw mkdir (no exists-tolerance) for the file service.
pub(crate) fn fs_mkdir_raw(path: &str) -> bool {
    match (fs(), path_buf(path)) {
        (Some(fs), Some(buf)) => unsafe {
            ((*fs).mkdir)(ctx().cast(), buf.as_ptr().cast::<c_char>()) >= 0
        },
        _ => false,
    }
}

/// rmdir is FS service version 2; check before touching the appended
/// member. Returns the raw rc, or -38 when unsupported.
pub(crate) fn fs_rmdir(path: &str) -> i32 {
    // SAFETY: services_has only reads the context header.
    if !unsafe { services_has(ctx().cast::<ContextV1>(), SVC_FS, 2) } {
        return -38;
    }
    match (fs(), path_buf(path)) {
        (Some(fs), Some(buf)) => unsafe {
            ((*fs).rmdir)(ctx().cast(), buf.as_ptr().cast::<c_char>())
        },
        _ => -38,
    }
}

/// opendir/readdir walk for the file service. Entry names are capped at
/// 64 bytes by the ABI; non-UTF-8 names are skipped (they cannot be
/// represented in the JSON reply or addressed by a later request).
pub(crate) fn fs_list(path: &str, visit: &mut dyn FnMut(&str, bool) -> bool) -> bool {
    let (Some(fs), Some(buf)) = (fs(), path_buf(path)) else {
        return false;
    };
    let dir = unsafe { ((*fs).opendir)(ctx().cast(), buf.as_ptr().cast::<c_char>()) };
    if dir.is_null() {
        return false;
    }
    loop {
        let mut entry = CanopusFsDirent {
            name: [0; 64],
            is_dir: 0,
            _pad: [0; 3],
        };
        let rc = unsafe { ((*fs).readdir)(ctx().cast(), dir, &mut entry) };
        if rc < 0 {
            break;
        }
        let end = entry
            .name
            .iter()
            .position(|b| *b == 0)
            .unwrap_or(entry.name.len());
        if let Ok(name) = core::str::from_utf8(&entry.name[..end]) {
            if !name.is_empty() && !visit(name, entry.is_dir != 0) {
                break;
            }
        }
    }
    unsafe { ((*fs).closedir)(ctx().cast(), dir) };
    true
}

pub(crate) fn fs_rename(old: &str, new: &str) -> bool {
    let (Some(fs), Some(old_buf), Some(new_buf)) = (fs(), path_buf(old), path_buf(new)) else {
        return false;
    };
    unsafe {
        ((*fs).rename)(
            ctx().cast(),
            old_buf.as_ptr().cast::<c_char>(),
            new_buf.as_ptr().cast::<c_char>(),
        ) >= 0
    }
}

fn fs_read_all(path: &str, buf: &mut [u8]) -> Option<usize> {
    let fs = fs()?;
    let path = path_buf(path)?;
    let rc = unsafe {
        ((*fs).read_all)(
            ctx().cast(),
            path.as_ptr().cast::<c_char>(),
            buf.as_mut_ptr().cast::<c_void>(),
            buf.len() as u32,
        )
    };
    if rc < 0 { None } else { Some(rc as usize) }
}

fn fs_write_all(path: &str, data: &[u8]) -> bool {
    let (Some(fs), Some(path)) = (fs(), path_buf(path)) else {
        return false;
    };
    let rc = unsafe {
        ((*fs).write_all)(
            ctx().cast(),
            path.as_ptr().cast::<c_char>(),
            data.as_ptr().cast::<c_void>(),
            data.len() as u32,
        )
    };
    rc == data.len() as i32
}

// ---- path building -----------------------------------------------------------

fn join(dir: &str, name: &str) -> Option<Text<160>> {
    let mut buf = [0u8; 160];
    let mut w = transfer::JsonWriter::new(&mut buf);
    w.raw(dir);
    w.raw("/");
    w.raw(name);
    let len = w.finish()?;
    Text::from_str(core::str::from_utf8(&buf[..len]).ok()?)
}

fn file_name(meta: &BeginMeta) -> Option<Text<64>> {
    let mut buf = [0u8; 64];
    let mut w = transfer::JsonWriter::new(&mut buf);
    w.raw(meta.id.as_str());
    w.raw(".");
    w.raw(meta.ext.as_str());
    let len = w.finish()?;
    Text::from_str(core::str::from_utf8(&buf[..len]).ok()?)
}

fn part_name(meta: &BeginMeta) -> Option<Text<72>> {
    let name = file_name(meta)?;
    let mut buf = [0u8; 72];
    let mut w = transfer::JsonWriter::new(&mut buf);
    w.raw(name.as_str());
    w.raw(".part");
    let len = w.finish()?;
    Text::from_str(core::str::from_utf8(&buf[..len]).ok()?)
}

fn sidecar_name(meta: &BeginMeta) -> Option<Text<80>> {
    let part = part_name(meta)?;
    let mut buf = [0u8; 80];
    let mut w = transfer::JsonWriter::new(&mut buf);
    w.raw(part.as_str());
    w.raw(".meta");
    let len = w.finish()?;
    Text::from_str(core::str::from_utf8(&buf[..len]).ok()?)
}

// ---- sending -----------------------------------------------------------------

fn send_frame(frame: &[u8]) {
    // SAFETY: called only under LOCK.
    unsafe {
        if PENDING_LEN > 0 {
            let pending = &*core::ptr::addr_of!(PENDING);
            match canopus_runtime::connect::send_binary(ctx(), &pending[..PENDING_LEN]) {
                Ok(_) => PENDING_LEN = 0,
                Err(_) => {
                    // Still busy: keep only the newest reply.
                    let n = frame.len().min(SEND_CAP);
                    let buf = &mut *core::ptr::addr_of_mut!(PENDING);
                    buf[..n].copy_from_slice(&frame[..n]);
                    PENDING_LEN = n;
                    return;
                }
            }
        }
    }
    if canopus_runtime::connect::send_binary(ctx(), frame).is_err() {
        // SAFETY: under LOCK.
        unsafe {
            let n = frame.len().min(SEND_CAP);
            let buf = &mut *core::ptr::addr_of_mut!(PENDING);
            buf[..n].copy_from_slice(&frame[..n]);
            PENDING_LEN = n;
        }
    }
}

/// Queues one reply frame, reporting whether it actually entered the send
/// ring. On busy the frame becomes the pending reply (retried on the next
/// inbound frame, replacing any older pending reply) and false is
/// returned, so the file service can stop a download burst and let the
/// phone resume by offset.
pub(crate) fn try_send_frame(frame: &[u8]) -> bool {
    // SAFETY: called only under LOCK.
    unsafe {
        if PENDING_LEN > 0 {
            let pending = &*core::ptr::addr_of!(PENDING);
            match canopus_runtime::connect::send_binary(ctx(), &pending[..PENDING_LEN]) {
                Ok(_) => PENDING_LEN = 0,
                Err(_) => {
                    let n = frame.len().min(SEND_CAP);
                    let buf = &mut *core::ptr::addr_of_mut!(PENDING);
                    buf[..n].copy_from_slice(&frame[..n]);
                    PENDING_LEN = n;
                    return false;
                }
            }
        }
    }
    if canopus_runtime::connect::send_binary(ctx(), frame).is_err() {
        // SAFETY: under LOCK.
        unsafe {
            let n = frame.len().min(SEND_CAP);
            let buf = &mut *core::ptr::addr_of_mut!(PENDING);
            buf[..n].copy_from_slice(&frame[..n]);
            PENDING_LEN = n;
        }
        return false;
    }
    true
}

fn send_ack(receiver: &Receiver) {
    let mut buf = [0u8; SEND_CAP];
    if let Some(n) = transfer::build_ack(
        &mut buf,
        receiver.meta.id.as_str(),
        receiver.next_offset,
        receiver.window_bytes(),
    ) {
        send_frame(&buf[..n]);
    }
}

fn send_done(id: &str, ok: bool, error: &str) {
    let mut buf = [0u8; SEND_CAP];
    if let Some(n) = transfer::build_done(&mut buf, id, ok, error) {
        send_frame(&buf[..n]);
    }
}

fn send_state() {
    // SAFETY: under LOCK.
    let (receiving, id, received, next, size, done, dir) = unsafe {
        match &*core::ptr::addr_of!(SESSION) {
            Some(session) => (
                true,
                session.receiver.meta.id,
                session.receiver.received,
                session.receiver.next_offset,
                session.receiver.meta.size,
                false,
                session.dir,
            ),
            None => (
                false,
                LAST_ID,
                LAST_RECEIVED,
                LAST_RECEIVED,
                LAST_SIZE,
                LAST_DONE,
                LAST_DIR,
            ),
        }
    };
    let mut buf = [0u8; SEND_CAP];
    if let Some(n) = transfer::build_state(
        &mut buf,
        &StateSnapshot {
            receiving,
            id: id.as_str(),
            received,
            next_offset: next,
            size,
            done,
            dir: dir.as_str(),
        },
    ) {
        send_frame(&buf[..n]);
    }
}

// ---- session lifecycle ---------------------------------------------------------

fn write_sidecar(dir: &str, meta: &BeginMeta, next_offset: u32) {
    let Some(name) = sidecar_name(meta) else {
        return;
    };
    let Some(path) = join(dir, name.as_str()) else {
        return;
    };
    let mut buf = [0u8; 256];
    if let Some(n) = transfer::build_sidecar(&mut buf, meta, next_offset) {
        let _ = fs_write_all(path.as_str(), &buf[..n]);
    }
}

fn release_wake(session: &mut Session) {
    if session.wake_lock > 0 {
        let _ = canopus_runtime::display::release_wake_lock(ctx(), session.wake_lock);
        session.wake_lock = 0;
    }
}

/// Ends the current session without completing it (ABORT, or a BEGIN for a
/// different song). The .part + sidecar stay for resume.
fn drop_session(done: bool) {
    // SAFETY: under LOCK.
    unsafe {
        if let Some(mut session) = (*core::ptr::addr_of_mut!(SESSION)).take() {
            write_sidecar(
                session.dir.as_str(),
                &session.receiver.meta,
                session.receiver.next_offset,
            );
            fs_sync(session.fd);
            fs_close(session.fd);
            release_wake(&mut session);
            LAST_ID = session.receiver.meta.id;
            LAST_DIR = session.dir;
            LAST_RECEIVED = session.receiver.next_offset;
            LAST_SIZE = session.receiver.meta.size;
            LAST_DONE = done;
            let last_id = LAST_ID;
            publish_snapshot(false, last_id.as_str(), LAST_RECEIVED, LAST_SIZE, done);
        }
    }
}

fn merge_import(dir: &str, meta: &BeginMeta) -> bool {
    let (Some(name), Some(path)) = (file_name(meta), join(dir, "bandmusic-import.json")) else {
        return false;
    };
    let mut entry = [0u8; 512];
    let Some(entry_len) = transfer::build_import_entry(&mut entry, meta, name.as_str()) else {
        return false;
    };
    // SAFETY: under LOCK; buffers are only used here.
    unsafe {
        let existing_buf = &mut *core::ptr::addr_of_mut!(IMPORT_BUF);
        let existing_len = fs_read_all(path.as_str(), existing_buf).unwrap_or(0);
        // A full buffer may mean truncation; refuse to merge blindly.
        if existing_len >= IMPORT_CAP {
            return false;
        }
        let out = &mut *core::ptr::addr_of_mut!(IMPORT_OUT);
        let Some(n) = transfer::merge_import(
            &existing_buf[..existing_len],
            &entry[..entry_len],
            meta.id.as_str(),
            out,
        ) else {
            return false;
        };
        fs_write_all(path.as_str(), &out[..n])
    }
}

/// Streaming CRC-32 of an open file from offset 0; None on I/O error or a
/// short read.
fn crc_of_fd(fd: i32, size: u32) -> Option<u32> {
    if !fs_seek(fd, 0) {
        return None;
    }
    let mut crc = Crc32::new();
    let mut remaining = size;
    let mut buf = [0u8; 2048];
    while remaining > 0 {
        let want = (remaining as usize).min(buf.len());
        let got = fs_read_fd(fd, &mut buf[..want])?;
        if got == 0 {
            return None;
        }
        crc.update(&buf[..got]);
        remaining -= got as u32;
    }
    Some(crc.finish())
}

fn on_begin(json: &[u8]) {
    let meta = match transfer::parse_begin(json) {
        Ok(meta) => meta,
        Err(error) => {
            send_done("", false, error.message());
            return;
        }
    };
    // A BEGIN replaces any current session (same id = resume re-BEGIN).
    drop_session(false);

    // Pick the directory: index.json presence first, then mkdir+try.
    let mut chosen: Option<(&str, i32, u32)> = None; // dir, part fd, part len
    let part = match part_name(&meta) {
        Some(part) => part,
        None => {
            send_done(meta.id.as_str(), false, "bad id");
            return;
        }
    };
    for pass in 0..2 {
        for dir in CANDIDATE_DIRS {
            if pass == 0 {
                let Some(index) = join(dir, "index.json") else {
                    continue;
                };
                if fs_stat_size(index.as_str()).is_none() {
                    continue;
                }
            } else {
                ensure_dir_chain(dir);
            }
            let Some(part_path) = join(dir, part.as_str()) else {
                continue;
            };
            if let Some(fd) = fs_open(part_path.as_str(), FS_RDWR | FS_CREATE) {
                let part_len = fs_stat_size(part_path.as_str()).unwrap_or(0);
                chosen = Some((dir, fd, part_len));
                break;
            }
        }
        if chosen.is_some() {
            break;
        }
    }
    let Some((dir, fd, mut part_len)) = chosen else {
        send_done(meta.id.as_str(), false, "no writable music dir");
        return;
    };
    let dir_text = Text::<64>::from_str(dir).unwrap_or_default();

    // Already-complete song: verify and just (re)merge the import entry.
    if let Some(name) = file_name(&meta) {
        if let Some(final_path) = join(dir, name.as_str()) {
            if fs_stat_size(final_path.as_str()) == Some(meta.size) {
                if let Some(final_fd) = fs_open(final_path.as_str(), FS_RDWR) {
                    let ok = crc_of_fd(final_fd, meta.size) == Some(meta.crc32);
                    fs_close(final_fd);
                    if ok {
                        fs_close(fd);
                        if let Some(part_path) = join(dir, part.as_str()) {
                            fs_remove(part_path.as_str());
                        }
                        if let Some(sidecar) = sidecar_name(&meta) {
                            if let Some(path) = join(dir, sidecar.as_str()) {
                                fs_remove(path.as_str());
                            }
                        }
                        let merged = merge_import(dir, &meta);
                        // SAFETY: under LOCK.
                        unsafe {
                            LAST_ID = meta.id;
                            LAST_DIR = dir_text;
                            LAST_RECEIVED = meta.size;
                            LAST_SIZE = meta.size;
                            LAST_DONE = merged;
                        }
                        publish_snapshot(false, meta.id.as_str(), meta.size, meta.size, merged);
                        send_done(
                            meta.id.as_str(),
                            merged,
                            if merged { "" } else { "import merge failed" },
                        );
                        return;
                    }
                }
            }
        }
    }

    // Resume point: durable sidecar watermark, bounded by the .part size.
    let mut resume = 0;
    if part_len > meta.size {
        // Stale longer file: start clean so the final length is exact.
        fs_close(fd);
        if let Some(part_path) = join(dir, part.as_str()) {
            fs_remove(part_path.as_str());
        }
        let Some(new_fd) =
            join(dir, part.as_str()).and_then(|p| fs_open(p.as_str(), FS_RDWR | FS_CREATE))
        else {
            send_done(meta.id.as_str(), false, "cannot recreate part file");
            return;
        };
        return start_session(meta, dir_text, new_fd, 0);
    }
    if let Some(sidecar) = sidecar_name(&meta) {
        if let Some(path) = join(dir, sidecar.as_str()) {
            let mut buf = [0u8; 256];
            if let Some(n) = fs_read_all(path.as_str(), &mut buf) {
                if let Some(next) = transfer::parse_sidecar(&buf[..n], &meta) {
                    resume = next.min(part_len - part_len % meta.chunk_size.max(1));
                    if next == meta.size && part_len == meta.size {
                        resume = meta.size;
                    }
                }
            }
        }
    }
    let _ = &mut part_len;
    start_session(meta, dir_text, fd, resume);
}

fn start_session(meta: BeginMeta, dir: Text<64>, fd: i32, resume: u32) {
    let receiver = Receiver::new(meta, resume, now_ms());
    write_sidecar(dir.as_str(), &meta, receiver.next_offset);
    // Wake lock if the target offers one; failure is not fatal.
    let wake_lock =
        canopus_runtime::display::acquire_wake_lock(ctx(), WAKELOCK_SCREEN).unwrap_or(0);
    publish_snapshot(true, meta.id.as_str(), receiver.received, meta.size, false);
    send_ack(&receiver);
    // SAFETY: under LOCK.
    unsafe {
        *core::ptr::addr_of_mut!(SESSION) = Some(Session {
            receiver,
            dir,
            fd,
            wake_lock,
        });
    }
}

fn on_data(frame: &[u8]) {
    // [type][seq u32LE][offset u32LE][payload]
    if frame.len() < 9 {
        send_state();
        return;
    }
    let seq = u32::from_le_bytes(frame[1..5].try_into().unwrap_or([0; 4]));
    let offset = u32::from_le_bytes(frame[5..9].try_into().unwrap_or([0; 4]));
    let payload = &frame[9..];
    // SAFETY: under LOCK.
    let session = unsafe { &mut *core::ptr::addr_of_mut!(SESSION) };
    let Some(session) = session.as_mut() else {
        send_state();
        return;
    };
    let meta = session.receiver.meta;
    if seq != offset / meta.chunk_size.max(1) {
        send_ack(&session.receiver);
        return;
    }
    match session.receiver.check_data(offset, payload.len() as u32) {
        Ok(true) => {
            if !fs_seek(session.fd, offset) || !fs_write_all_fd(session.fd, payload) {
                send_done(meta.id.as_str(), false, "write failed");
                drop_session(false);
                return;
            }
            let ack = session
                .receiver
                .on_data(offset, payload.len() as u32, now_ms());
            publish_snapshot(
                true,
                meta.id.as_str(),
                session.receiver.received,
                meta.size,
                false,
            );
            if ack {
                // ACK means durable: sync + persist the watermark first.
                fs_sync(session.fd);
                write_sidecar(session.dir.as_str(), &meta, session.receiver.next_offset);
                session.receiver.mark_acked(now_ms());
                send_ack(&session.receiver);
            }
        }
        Ok(false) => send_ack(&session.receiver), // duplicate: resync
        Err(_) => send_ack(&session.receiver),    // outside window/bad: resync
    }
}

fn on_end(json: &[u8]) {
    let want_id = transfer::parse_frame_id(json);
    // SAFETY: under LOCK.
    let session = unsafe { &mut *core::ptr::addr_of_mut!(SESSION) };
    let Some(session) = session.as_mut() else {
        // END after completion (DONE was lost): answer from last state.
        let (id, done) = unsafe { (LAST_ID, LAST_DONE) };
        if done && want_id.is_none_or(|w| w == id) {
            send_done(id.as_str(), true, "");
        } else {
            send_state();
        }
        return;
    };
    let meta = session.receiver.meta;
    if want_id.is_some_and(|w| w != meta.id) {
        send_state();
        return;
    }
    if !session.receiver.complete() {
        send_ack(&session.receiver); // phone resumes from nextOffset
        return;
    }
    let dir = session.dir;
    let fd = session.fd;
    fs_sync(fd);
    let crc_ok = crc_of_fd(fd, meta.size) == Some(meta.crc32);
    if !crc_ok {
        // Keep the .part but reset the watermark: content is untrusted.
        write_sidecar(dir.as_str(), &meta, 0);
        send_done(meta.id.as_str(), false, "crc32 mismatch");
        // drop_session would rewrite the sidecar with the full watermark.
        // SAFETY: under LOCK.
        unsafe {
            if let Some(mut session) = (*core::ptr::addr_of_mut!(SESSION)).take() {
                fs_close(session.fd);
                release_wake(&mut session);
                LAST_ID = meta.id;
                LAST_DIR = dir;
                LAST_RECEIVED = 0;
                LAST_SIZE = meta.size;
                LAST_DONE = false;
            }
        }
        publish_snapshot(false, meta.id.as_str(), 0, meta.size, false);
        return;
    }
    fs_close(fd);
    // SAFETY: under LOCK; fd already closed, prevent double-close paths.
    unsafe {
        if let Some(session) = (*core::ptr::addr_of_mut!(SESSION)).as_mut() {
            session.fd = -1;
        }
    }
    let (Some(name), Some(part)) = (file_name(&meta), part_name(&meta)) else {
        send_done(meta.id.as_str(), false, "bad id");
        drop_session(false);
        return;
    };
    let (Some(part_path), Some(final_path)) = (
        join(dir.as_str(), part.as_str()),
        join(dir.as_str(), name.as_str()),
    ) else {
        send_done(meta.id.as_str(), false, "path too long");
        drop_session(false);
        return;
    };
    fs_remove(final_path.as_str());
    if !fs_rename(part_path.as_str(), final_path.as_str()) {
        send_done(meta.id.as_str(), false, "rename failed");
        drop_session(false);
        return;
    }
    if let Some(sidecar) = sidecar_name(&meta) {
        if let Some(path) = join(dir.as_str(), sidecar.as_str()) {
            fs_remove(path.as_str());
        }
    }
    let merged = merge_import(dir.as_str(), &meta);
    // SAFETY: under LOCK.
    unsafe {
        if let Some(mut session) = (*core::ptr::addr_of_mut!(SESSION)).take() {
            release_wake(&mut session);
        }
        LAST_ID = meta.id;
        LAST_DIR = dir;
        LAST_RECEIVED = meta.size;
        LAST_SIZE = meta.size;
        LAST_DONE = merged;
    }
    publish_snapshot(false, meta.id.as_str(), meta.size, meta.size, merged);
    send_done(
        meta.id.as_str(),
        merged,
        if merged { "" } else { "import merge failed" },
    );
}

fn on_abort(json: &[u8]) {
    let want_id = transfer::parse_frame_id(json);
    // SAFETY: under LOCK.
    let current = unsafe {
        (*core::ptr::addr_of!(SESSION))
            .as_ref()
            .map(|s| s.receiver.meta.id)
    };
    match current {
        Some(id) if want_id.is_none_or(|w| w == id) => {
            drop_session(false);
            send_done(id.as_str(), false, "aborted");
        }
        _ => send_state(),
    }
}

unsafe extern "C" fn on_connect(
    _ctx: *const ContextV1,
    kind: u32,
    data: *const c_void,
    len: u32,
    _user_data: *mut c_void,
) {
    if kind != CONNECT_BINARY || data.is_null() || len == 0 {
        return;
    }
    // SAFETY: supervisor guarantees `len` readable bytes for the callback.
    let frame = unsafe { core::slice::from_raw_parts(data.cast::<u8>(), len as usize) };
    let _guard = Guard::lock();
    match frame[0] {
        FRAME_BEGIN => on_begin(&frame[1..]),
        FRAME_DATA => on_data(frame),
        FRAME_END => on_end(&frame[1..]),
        FRAME_ABORT => on_abort(&frame[1..]),
        FRAME_QUERY => send_state(),
        // File service (frames 10..=19) shares this callback and lock.
        _ if super::file_service::handle(frame) => {}
        _ => send_state(),
    }
}

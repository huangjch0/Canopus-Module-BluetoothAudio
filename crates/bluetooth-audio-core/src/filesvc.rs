//! BandMusic file-service protocol: pure, allocator-free core.
//!
//! Wire format (see `docs/file-service-protocol.md` in this fork): one
//! CanopusConnect binary message per frame, first byte is the frame type,
//! sharing the song-transfer channel, callback, and lock.
//! Phone -> module: LIST=10, STAT=11, DELETE=12, DOWNLOAD=13,
//! UPLOAD_BEGIN=14, UPLOAD_DATA=15, UPLOAD_END=16, DF=17, RENAME=18,
//! MKDIR=19. JSON payloads except UPLOAD_DATA, which is
//! `[seq u32LE][offset u32LE][payload]` like transfer DATA.
//! Module -> phone (each <= 480 bytes): LIST_RESP=140, STAT_RESP=141,
//! RESULT=142, DATA_DOWN=143 (`[seq u32LE][offset u32LE][payload<=440]`),
//! DF_RESP=144, ACK_UP=145. JSON payloads except DATA_DOWN.
//!
//! This module owns the protocol and the operation logic, generic over an
//! [`Fs`] backend. The device crate implements `Fs` over the Supervisor FS
//! service; host tests implement it over a temporary directory. Upload
//! reuses the transfer receiver's watermark/window/ACK policy, seek writes,
//! resume sidecar, and CRC-32 verification, writing `<path>.part` and
//! renaming over the target only after the CRC matches.

use crate::transfer::{
    self, BeginMeta, Crc32, JsonWriter, MAX_CHUNK_PAYLOAD, MIN_CHUNK_PAYLOAD, Receiver, Text,
};

pub const FRAME_LIST: u8 = 10;
pub const FRAME_STAT: u8 = 11;
pub const FRAME_DELETE: u8 = 12;
pub const FRAME_DOWNLOAD: u8 = 13;
pub const FRAME_UPLOAD_BEGIN: u8 = 14;
pub const FRAME_UPLOAD_DATA: u8 = 15;
pub const FRAME_UPLOAD_END: u8 = 16;
pub const FRAME_DF: u8 = 17;
pub const FRAME_RENAME: u8 = 18;
pub const FRAME_MKDIR: u8 = 19;

pub const FRAME_LIST_RESP: u8 = 140;
pub const FRAME_STAT_RESP: u8 = 141;
pub const FRAME_RESULT: u8 = 142;
pub const FRAME_DATA_DOWN: u8 = 143;
pub const FRAME_DF_RESP: u8 = 144;
pub const FRAME_ACK_UP: u8 = 145;

/// Largest module -> phone message (`CANOPUS_CONNECT_DATA_MAX`).
pub const SEND_CAP: usize = 480;
/// DATA_DOWN payload cap from the protocol spec (frame is 9 + payload).
pub const DOWNLOAD_CHUNK: usize = 440;
/// DATA_DOWN frames sent per DOWNLOAD request before yielding the callback.
/// The send ring holds only a few frames, so `send` normally reports busy
/// long before this; the phone resumes with a new DOWNLOAD at its next
/// expected offset either way.
pub const DOWNLOAD_BURST: u32 = 64;
pub const MAX_PATH: usize = 160;
pub const MAX_UPLOAD_SIZE: u32 = 512 * 1024 * 1024;
const MAX_DELETE_DEPTH: u32 = 16;
const MAX_DELETE_NODES: u32 = 8192;
/// Directory entries collected per list/delete pass. A 480-byte LIST_RESP
/// fits at most ~13 minimal entries, so 24 candidates always fill a page.
const LIST_CANDIDATES: usize = 24;

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct FileStat {
    pub size: u32,
    pub is_dir: bool,
    pub mtime: u32,
}

/// Filesystem backend. Paths are the validated wire paths (`/`, `/data`,
/// `/data/...`); the backend maps them onto its own storage. Error strings
/// are forwarded verbatim in RESULT frames, so keep them short and stable:
/// "not found", "not empty", "not dir", "is dir", "exists", "io error".
pub trait Fs {
    type File;
    fn stat(&mut self, path: &str) -> Option<FileStat>;
    /// Visits each entry (name, is_dir); the visitor returns false to stop.
    /// Names are bare entry names, at most 64 bytes on device (readdir cap).
    fn list(
        &mut self,
        path: &str,
        visit: &mut dyn FnMut(&str, bool) -> bool,
    ) -> Result<(), &'static str>;
    fn mkdir(&mut self, path: &str) -> Result<(), &'static str>;
    fn remove_file(&mut self, path: &str) -> Result<(), &'static str>;
    /// Removes an empty directory only.
    fn rmdir(&mut self, path: &str) -> Result<(), &'static str>;
    fn rename(&mut self, from: &str, to: &str) -> Result<(), &'static str>;
    fn open_read(&mut self, path: &str) -> Result<Self::File, &'static str>;
    /// Creates the file if missing; truncates only when `trunc` is set.
    fn open_write(&mut self, path: &str, trunc: bool) -> Result<Self::File, &'static str>;
    fn read(&mut self, file: &mut Self::File, buf: &mut [u8]) -> Result<usize, &'static str>;
    /// Writes all of `data` at the current position.
    fn write(&mut self, file: &mut Self::File, data: &[u8]) -> Result<(), &'static str>;
    fn seek(&mut self, file: &mut Self::File, offset: u32) -> Result<(), &'static str>;
    fn sync(&mut self, file: &mut Self::File);
    fn close(&mut self, file: Self::File);
}

/// Validates a wire path: `/` (only when `allow_root`, for LIST/STAT) or
/// `/data` itself or under `/data/`. Rejects `..`/`.` segments, empty
/// segments, trailing slashes, backslashes, and control characters.
pub fn validate_path(path: &str, allow_root: bool) -> Result<(), &'static str> {
    if path == "/" {
        return if allow_root { Ok(()) } else { Err("protected") };
    }
    if path.len() > MAX_PATH
        || !(path == "/data" || path.starts_with("/data/"))
        || path.ends_with('/')
        || path.bytes().any(|b| b < 0x20 || b == 0x7f || b == b'\\')
    {
        return Err("bad path");
    }
    for segment in path[1..].split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err("bad path");
        }
    }
    Ok(())
}

/// Paths that must never be deleted, renamed, or overwritten: `/data`
/// itself, the top-level system directories, and the whole Canopus
/// supervisor tree (it holds `supervisor.elf` and the module registry).
/// Reading (LIST/STAT/DOWNLOAD) them is allowed; writing *inside*
/// `/data/app` or `/data/quickapp` is allowed, only the directories
/// themselves are protected.
pub fn is_protected(path: &str) -> bool {
    matches!(
        path,
        "/" | "/data" | "/data/app" | "/data/quickapp" | "/data/RAM" | "/data/nobusiness"
    ) || path == "/data/canopus"
        || path.starts_with("/data/canopus/")
}

struct Upload<F> {
    req: u32,
    path: Text<MAX_PATH>,
    receiver: Receiver,
    file: Option<F>,
    /// Target already held the exact bytes at UPLOAD_BEGIN; END just
    /// confirms success without touching the file.
    already_complete: bool,
}

pub struct Service<B: Fs> {
    fs: B,
    upload: Option<Upload<B::File>>,
}

type Send<'a> = &'a mut dyn FnMut(&[u8]) -> bool;

impl<B: Fs> Service<B> {
    pub fn new(fs: B) -> Self {
        Self { fs, upload: None }
    }

    pub fn fs_mut(&mut self) -> &mut B {
        &mut self.fs
    }

    /// Handles one inbound frame. Returns false when the frame type is not
    /// a file-service frame (the caller falls through to transfer handling).
    /// `send` queues one module -> phone message and returns false when the
    /// send ring is busy; small replies are then the caller's to retry,
    /// while a busy DATA_DOWN stops the download burst for phone resume.
    pub fn handle(&mut self, frame: &[u8], now_ms: u32, send: Send) -> bool {
        let Some((&kind, json)) = frame.split_first() else {
            return false;
        };
        match kind {
            FRAME_LIST => self.on_list(json, send),
            FRAME_STAT => self.on_stat(json, send),
            FRAME_DELETE => self.on_delete(json, send),
            FRAME_DOWNLOAD => self.on_download(json, send),
            FRAME_UPLOAD_BEGIN => self.on_upload_begin(json, now_ms, send),
            FRAME_UPLOAD_DATA => self.on_upload_data(frame, now_ms, send),
            FRAME_UPLOAD_END => self.on_upload_end(json, send),
            FRAME_DF => {
                let req = req_of(json);
                // No statvfs in the Supervisor FS ABI: 0/0 means unknown.
                emit(send, FRAME_DF_RESP, |w| {
                    w.raw("{\"req\":");
                    w.num(req);
                    w.raw(",\"total\":0,\"free\":0}");
                });
            }
            FRAME_RENAME => self.on_rename(json, send),
            FRAME_MKDIR => self.on_mkdir(json, send),
            _ => return false,
        }
        true
    }

    fn on_list(&mut self, json: &[u8], send: Send) {
        let req = req_of(json);
        let Some(path) = path_of(json, "path") else {
            return result(send, req, "list", false, "bad path");
        };
        if let Err(error) = validate_path(path.as_str(), true) {
            return result(send, req, "list", false, error);
        }
        let offset = transfer::json_u32(json, "offset").unwrap_or(0);
        if path.as_str() != "/" {
            match self.fs.stat(path.as_str()) {
                None => return result(send, req, "list", false, "not found"),
                Some(stat) if !stat.is_dir => {
                    return result(send, req, "list", false, "not dir");
                }
                Some(_) => {}
            }
        }
        // One pass: count the total and collect the page candidates after
        // `offset`; size/mtime come from a stat per emitted entry (readdir
        // only yields name + is_dir).
        let mut total: u32 = 0;
        let mut candidates: [Option<(Text<64>, bool)>; LIST_CANDIDATES] =
            [const { None }; LIST_CANDIDATES];
        let mut collected = 0usize;
        let listed = self.fs.list(path.as_str(), &mut |name, is_dir| {
            if name == "." || name == ".." || name.is_empty() {
                return true;
            }
            if total >= offset && collected < LIST_CANDIDATES {
                candidates[collected] = Some((truncate_text(name), is_dir));
                collected += 1;
            }
            total += 1;
            true
        });
        if let Err(error) = listed {
            return result(send, req, "list", false, error);
        }
        let mut buf = [0u8; SEND_CAP];
        buf[0] = FRAME_LIST_RESP;
        let mut w = JsonWriter::new(&mut buf[1..]);
        w.raw("{\"req\":");
        w.num(req);
        w.raw(",\"path\":\"");
        w.escaped(path.as_str());
        w.raw("\",\"total\":");
        w.num(total);
        w.raw(",\"offset\":");
        w.num(offset);
        w.raw(",\"entries\":[");
        // Reserve room for the `],"more":false}` footer (15 bytes).
        let budget = SEND_CAP - 1 - 15;
        let mut emitted: u32 = 0;
        for candidate in candidates.iter().take(collected) {
            let Some((name, is_dir)) = candidate else {
                break;
            };
            let child = join(path.as_str(), name.as_str());
            let stat = child
                .as_ref()
                .and_then(|child| self.fs.stat(child.as_str()));
            let (size, mtime) = stat.map_or((0, 0), |s| (s.size, s.mtime));
            let dir = stat.map_or(*is_dir, |s| s.is_dir);
            let mut entry = [0u8; 192];
            let Some(entry_len) =
                build_entry(&mut entry, name.as_str(), size, dir, mtime, emitted == 0)
            else {
                break;
            };
            let comma = usize::from(emitted > 0);
            if w.len_so_far() + comma + entry_len > budget {
                break;
            }
            if emitted > 0 {
                w.raw(",");
            }
            w.raw(core::str::from_utf8(&entry[..entry_len]).unwrap_or(""));
            emitted += 1;
        }
        let more = offset.saturating_add(emitted) < total;
        w.raw("],\"more\":");
        w.raw(if more { "true" } else { "false" });
        w.raw("}");
        if let Some(n) = w.finish() {
            send(&buf[..n + 1]);
        }
    }

    fn on_stat(&mut self, json: &[u8], send: Send) {
        let req = req_of(json);
        let Some(path) = path_of(json, "path") else {
            return result(send, req, "stat", false, "bad path");
        };
        if let Err(error) = validate_path(path.as_str(), true) {
            return result(send, req, "stat", false, error);
        }
        let stat = if path.as_str() == "/" {
            Some(FileStat {
                size: 0,
                is_dir: true,
                mtime: 0,
            })
        } else {
            self.fs.stat(path.as_str())
        };
        emit(send, FRAME_STAT_RESP, |w| {
            w.raw("{\"req\":");
            w.num(req);
            w.raw(",\"path\":\"");
            w.escaped(path.as_str());
            w.raw("\",\"exists\":");
            w.raw(if stat.is_some() { "true" } else { "false" });
            w.raw(",\"size\":");
            w.num(stat.map_or(0, |s| s.size));
            w.raw(",\"dir\":");
            w.raw(if stat.is_some_and(|s| s.is_dir) {
                "true"
            } else {
                "false"
            });
            w.raw(",\"mtime\":");
            w.num(stat.map_or(0, |s| s.mtime));
            w.raw("}");
        });
    }

    fn on_delete(&mut self, json: &[u8], send: Send) {
        let req = req_of(json);
        let Some(path) = path_of(json, "path") else {
            return result(send, req, "delete", false, "bad path");
        };
        if let Err(error) = validate_path(path.as_str(), false) {
            return result(send, req, "delete", false, error);
        }
        if is_protected(path.as_str()) {
            return result(send, req, "delete", false, "protected");
        }
        let recursive = json_bool(json, "recursive");
        let outcome = match self.fs.stat(path.as_str()) {
            None => Err("not found"),
            Some(stat) if stat.is_dir && recursive => {
                let mut nodes = 0;
                self.delete_recursive(path.as_str(), 0, &mut nodes)
            }
            Some(stat) if stat.is_dir => self.fs.rmdir(path.as_str()),
            Some(_) => self.fs.remove_file(path.as_str()),
        };
        match outcome {
            Ok(()) => result(send, req, "delete", true, ""),
            Err(error) => result(send, req, "delete", false, error),
        }
    }

    fn delete_recursive(
        &mut self,
        path: &str,
        depth: u32,
        nodes: &mut u32,
    ) -> Result<(), &'static str> {
        *nodes += 1;
        if *nodes > MAX_DELETE_NODES {
            return Err("too many entries");
        }
        if depth > MAX_DELETE_DEPTH {
            return Err("too deep");
        }
        let Some(stat) = self.fs.stat(path) else {
            return Err("not found");
        };
        if !stat.is_dir {
            return self.fs.remove_file(path);
        }
        // Delete children in collected batches; re-list until empty so a
        // directory with more children than one batch still drains.
        loop {
            let mut names: [Option<Text<64>>; 16] = [const { None }; 16];
            let mut collected = 0usize;
            self.fs.list(path, &mut |name, _| {
                if name == "." || name == ".." || name.is_empty() {
                    return true;
                }
                if collected < names.len() {
                    names[collected] = Some(truncate_text(name));
                    collected += 1;
                }
                collected < names.len()
            })?;
            if collected == 0 {
                break;
            }
            for name in names.iter().take(collected).flatten() {
                let child = join(path, name.as_str()).ok_or("bad path")?;
                // A protected path can only appear here if an ancestor was
                // deletable but contains e.g. the canopus tree; refuse.
                if is_protected(child.as_str()) {
                    return Err("protected");
                }
                self.delete_recursive(child.as_str(), depth + 1, nodes)?;
            }
        }
        self.fs.rmdir(path)
    }

    fn on_download(&mut self, json: &[u8], send: Send) {
        let req = req_of(json);
        let Some(path) = path_of(json, "path") else {
            return result(send, req, "download", false, "bad path");
        };
        if let Err(error) = validate_path(path.as_str(), false) {
            return result(send, req, "download", false, error);
        }
        let offset = transfer::json_u32(json, "offset").unwrap_or(0);
        let stat = match self.fs.stat(path.as_str()) {
            None => return result(send, req, "download", false, "not found"),
            Some(stat) if stat.is_dir => {
                return result(send, req, "download", false, "is dir");
            }
            Some(stat) => stat,
        };
        if offset > stat.size {
            return result(send, req, "download", false, "bad offset");
        }
        let mut file = match self.fs.open_read(path.as_str()) {
            Ok(file) => file,
            Err(error) => return result(send, req, "download", false, error),
        };
        if self.fs.seek(&mut file, offset).is_err() {
            self.fs.close(file);
            return result(send, req, "download", false, "io error");
        }
        let mut pos = offset;
        let mut sent_chunks = 0;
        loop {
            let mut frame = [0u8; 9 + DOWNLOAD_CHUNK];
            frame[0] = FRAME_DATA_DOWN;
            frame[1..5].copy_from_slice(&(pos / DOWNLOAD_CHUNK as u32).to_le_bytes());
            frame[5..9].copy_from_slice(&pos.to_le_bytes());
            let want = ((stat.size - pos) as usize).min(DOWNLOAD_CHUNK);
            let got = if want == 0 {
                0
            } else {
                match self.fs.read(&mut file, &mut frame[9..9 + want]) {
                    Ok(got) => got.min(want),
                    Err(error) => {
                        self.fs.close(file);
                        return result(send, req, "download", false, error);
                    }
                }
            };
            // A short read (including the empty terminator at EOF, which
            // also covers sizes that are exact chunk multiples) ends the
            // stream; RESULT then confirms completion.
            let eof = got < DOWNLOAD_CHUNK;
            if !send(&frame[..9 + got]) {
                // Ring busy: stop. The phone resumes with DOWNLOAD at its
                // next expected offset; chunks are idempotent by offset.
                self.fs.close(file);
                return;
            }
            pos += got as u32;
            sent_chunks += 1;
            if eof {
                self.fs.close(file);
                return result(send, req, "download", true, "");
            }
            if sent_chunks >= DOWNLOAD_BURST {
                self.fs.close(file);
                return;
            }
        }
    }

    fn on_upload_begin(&mut self, json: &[u8], now_ms: u32, send: Send) {
        let req = req_of(json);
        let Some(path) = path_of(json, "path") else {
            return result(send, req, "upload", false, "bad path");
        };
        if let Err(error) = validate_path(path.as_str(), false) {
            return result(send, req, "upload", false, error);
        }
        if is_protected(path.as_str()) {
            return result(send, req, "upload", false, "protected");
        }
        let (Some(size), Some(crc32), Some(chunk_size)) = (
            transfer::json_u32(json, "size"),
            transfer::json_u32(json, "crc32"),
            transfer::json_u32(json, "chunkSize"),
        ) else {
            return result(send, req, "upload", false, "bad upload json");
        };
        if size > MAX_UPLOAD_SIZE {
            return result(send, req, "upload", false, "bad size");
        }
        if !(MIN_CHUNK_PAYLOAD..=MAX_CHUNK_PAYLOAD).contains(&chunk_size) {
            return result(send, req, "upload", false, "bad chunkSize");
        }
        // `<path>.part.meta` must fit the path cap too.
        if path.as_str().len() + ".part.meta".len() > MAX_PATH {
            return result(send, req, "upload", false, "bad path");
        }
        if let Some(stat) = self.fs.stat(path.as_str()) {
            if stat.is_dir {
                return result(send, req, "upload", false, "is dir");
            }
        }
        self.drop_upload();
        // Reuse the transfer receiver (watermark/bitmap/window/ACK policy)
        // and sidecar format; id/ext are placeholders the sidecar carries.
        let meta = BeginMeta {
            id: Text::from_str("upload").unwrap_or_default(),
            ext: Text::from_str("bin").unwrap_or_default(),
            size,
            crc32,
            chunk_size,
            ..BeginMeta::default()
        };
        let part = suffix_path(path.as_str(), ".part");
        let sidecar = suffix_path(path.as_str(), ".part.meta");
        let (Some(part), Some(sidecar)) = (part, sidecar) else {
            return result(send, req, "upload", false, "bad path");
        };
        // Idempotent re-upload: target already holds the exact bytes.
        if self
            .fs
            .stat(path.as_str())
            .is_some_and(|s| !s.is_dir && s.size == size)
        {
            if let Ok(mut file) = self.fs.open_read(path.as_str()) {
                let matches = self.crc_of(&mut file, size) == Some(crc32);
                self.fs.close(file);
                if matches {
                    let _ = self.fs.remove_file(part.as_str());
                    let _ = self.fs.remove_file(sidecar.as_str());
                    let receiver = Receiver::new(meta, size, now_ms);
                    let ack = (receiver.next_offset, receiver.window_bytes());
                    self.upload = Some(Upload {
                        req,
                        path,
                        receiver,
                        file: None,
                        already_complete: true,
                    });
                    return ack_up(send, req, ack.0, ack.1);
                }
            }
        }
        // Resume point: durable sidecar watermark bounded by the .part
        // length, exactly like song transfer.
        let part_len = self.fs.stat(part.as_str()).map_or(0, |s| s.size);
        let mut resume = 0;
        if part_len > size {
            let _ = self.fs.remove_file(part.as_str());
            let _ = self.fs.remove_file(sidecar.as_str());
        } else if let Ok(mut file) = self.fs.open_read(sidecar.as_str()) {
            let mut buf = [0u8; 256];
            if let Ok(n) = self.fs.read(&mut file, &mut buf) {
                if let Some(next) = transfer::parse_sidecar(&buf[..n], &meta) {
                    resume = if next == size && part_len == size {
                        size
                    } else {
                        next.min(part_len - part_len % chunk_size.max(1))
                    };
                }
            }
            self.fs.close(file);
        }
        let file = match self.fs.open_write(part.as_str(), false) {
            Ok(file) => file,
            Err(error) => return result(send, req, "upload", false, error),
        };
        let receiver = Receiver::new(meta, resume, now_ms);
        self.write_sidecar(sidecar.as_str(), &meta, receiver.next_offset);
        let ack = (receiver.next_offset, receiver.window_bytes());
        self.upload = Some(Upload {
            req,
            path,
            receiver,
            file: Some(file),
            already_complete: false,
        });
        ack_up(send, req, ack.0, ack.1);
    }

    fn on_upload_data(&mut self, frame: &[u8], now_ms: u32, send: Send) {
        if frame.len() < 9 {
            return result(send, 0, "upload", false, "bad frame");
        }
        let seq = u32::from_le_bytes(frame[1..5].try_into().unwrap_or([0; 4]));
        let offset = u32::from_le_bytes(frame[5..9].try_into().unwrap_or([0; 4]));
        let payload = &frame[9..];
        let Some(upload) = self.upload.as_mut() else {
            return result(send, 0, "upload", false, "no upload session");
        };
        let req = upload.req;
        let meta = upload.receiver.meta;
        if upload.already_complete || seq != offset / meta.chunk_size.max(1) {
            return ack_up(
                send,
                req,
                upload.receiver.next_offset,
                upload.receiver.window_bytes(),
            );
        }
        match upload.receiver.check_data(offset, payload.len() as u32) {
            Ok(true) => {
                let Some(file) = upload.file.as_mut() else {
                    return result(send, req, "upload", false, "io error");
                };
                if self.fs.seek(file, offset).is_err() || self.fs.write(file, payload).is_err() {
                    self.drop_upload();
                    return result(send, req, "upload", false, "write failed");
                }
                let ack = upload
                    .receiver
                    .on_data(offset, payload.len() as u32, now_ms);
                if ack {
                    // ACK means durable: sync + persist the watermark first.
                    if let Some(file) = upload.file.as_mut() {
                        self.fs.sync(file);
                    }
                    let next = upload.receiver.next_offset;
                    if let Some(sidecar) = suffix_path(upload.path.as_str(), ".part.meta") {
                        self.write_sidecar(sidecar.as_str(), &meta, next);
                    }
                    if let Some(upload) = self.upload.as_mut() {
                        upload.receiver.mark_acked(now_ms);
                    }
                    ack_up(send, req, next, meta.chunk_size * transfer::WINDOW_CHUNKS);
                }
            }
            // Duplicate or outside the window: resync from the watermark.
            Ok(false) | Err(_) => ack_up(
                send,
                req,
                upload.receiver.next_offset,
                upload.receiver.window_bytes(),
            ),
        }
    }

    fn on_upload_end(&mut self, json: &[u8], send: Send) {
        let req = req_of(json);
        let Some(upload) = self.upload.as_ref() else {
            return result(send, req, "upload", false, "no upload session");
        };
        if req != upload.req {
            return result(send, req, "upload", false, "req mismatch");
        }
        if !upload.receiver.complete() {
            return ack_up(
                send,
                req,
                upload.receiver.next_offset,
                upload.receiver.window_bytes(),
            );
        }
        let mut upload = self.upload.take().expect("checked above");
        if upload.already_complete {
            return result(send, req, "upload", true, "");
        }
        let meta = upload.receiver.meta;
        let part = suffix_path(upload.path.as_str(), ".part");
        let sidecar = suffix_path(upload.path.as_str(), ".part.meta");
        let (Some(part), Some(sidecar)) = (part, sidecar) else {
            if let Some(file) = upload.file.take() {
                self.fs.close(file);
            }
            return result(send, req, "upload", false, "bad path");
        };
        let crc_ok = match upload.file.as_mut() {
            Some(file) => {
                self.fs.sync(file);
                self.crc_of(file, meta.size) == Some(meta.crc32)
            }
            None => false,
        };
        if let Some(file) = upload.file.take() {
            self.fs.close(file);
        }
        if !crc_ok {
            // Keep the .part but reset the watermark: content is untrusted.
            self.write_sidecar(sidecar.as_str(), &meta, 0);
            return result(send, req, "upload", false, "crc32 mismatch");
        }
        let _ = self.fs.remove_file(upload.path.as_str());
        if self.fs.rename(part.as_str(), upload.path.as_str()).is_err() {
            // .part + sidecar (watermark = size) stay, so a fresh
            // UPLOAD_BEGIN + UPLOAD_END retries the rename.
            return result(send, req, "upload", false, "rename failed");
        }
        let _ = self.fs.remove_file(sidecar.as_str());
        result(send, req, "upload", true, "");
    }

    fn on_rename(&mut self, json: &[u8], send: Send) {
        let req = req_of(json);
        let (Some(from), Some(to)) = (path_of(json, "from"), path_of(json, "to")) else {
            return result(send, req, "rename", false, "bad path");
        };
        for path in [from.as_str(), to.as_str()] {
            if let Err(error) = validate_path(path, false) {
                return result(send, req, "rename", false, error);
            }
            if is_protected(path) {
                return result(send, req, "rename", false, "protected");
            }
        }
        if self.fs.stat(from.as_str()).is_none() {
            return result(send, req, "rename", false, "not found");
        }
        if self.fs.stat(to.as_str()).is_some() {
            return result(send, req, "rename", false, "exists");
        }
        match self.fs.rename(from.as_str(), to.as_str()) {
            Ok(()) => result(send, req, "rename", true, ""),
            Err(error) => result(send, req, "rename", false, error),
        }
    }

    fn on_mkdir(&mut self, json: &[u8], send: Send) {
        let req = req_of(json);
        let Some(path) = path_of(json, "path") else {
            return result(send, req, "mkdir", false, "bad path");
        };
        if let Err(error) = validate_path(path.as_str(), false) {
            return result(send, req, "mkdir", false, error);
        }
        if is_protected(path.as_str()) {
            return result(send, req, "mkdir", false, "protected");
        }
        if self.fs.stat(path.as_str()).is_some() {
            return result(send, req, "mkdir", false, "exists");
        }
        match self.fs.mkdir(path.as_str()) {
            Ok(()) => result(send, req, "mkdir", true, ""),
            Err(error) => result(send, req, "mkdir", false, error),
        }
    }

    fn drop_upload(&mut self) {
        if let Some(mut upload) = self.upload.take() {
            if let Some(mut file) = upload.file.take() {
                self.fs.sync(&mut file);
                self.fs.close(file);
            }
        }
    }

    fn write_sidecar(&mut self, path: &str, meta: &BeginMeta, next_offset: u32) {
        let mut buf = [0u8; 256];
        let Some(n) = transfer::build_sidecar(&mut buf, meta, next_offset) else {
            return;
        };
        if let Ok(mut file) = self.fs.open_write(path, true) {
            let _ = self.fs.write(&mut file, &buf[..n]);
            self.fs.sync(&mut file);
            self.fs.close(file);
        }
    }

    /// Streaming CRC-32 of an open file from offset 0.
    fn crc_of(&mut self, file: &mut B::File, size: u32) -> Option<u32> {
        self.fs.seek(file, 0).ok()?;
        let mut crc = Crc32::new();
        let mut remaining = size;
        let mut buf = [0u8; 1024];
        while remaining > 0 {
            let want = (remaining as usize).min(buf.len());
            let got = self.fs.read(file, &mut buf[..want]).ok()?;
            if got == 0 {
                return None;
            }
            crc.update(&buf[..got]);
            remaining -= got as u32;
        }
        Some(crc.finish())
    }
}

fn req_of(json: &[u8]) -> u32 {
    transfer::json_u32(json, "req").unwrap_or(0)
}

fn path_of(json: &[u8], key: &str) -> Option<Text<MAX_PATH>> {
    transfer::json_string(json, key)
}

fn json_bool(json: &[u8], key: &str) -> bool {
    // `"key":true` with optional spaces; anything else is false.
    let mut needle = [0u8; 24];
    let mut w = JsonWriter::new(&mut needle);
    w.raw("\"");
    w.raw(key);
    w.raw("\"");
    let Some(n) = w.finish() else {
        return false;
    };
    let needle = &needle[..n];
    let mut i = 0;
    while i + needle.len() <= json.len() {
        if &json[i..i + needle.len()] == needle {
            let rest = &json[i + needle.len()..];
            let rest = trim_start(rest);
            let Some(rest) = rest.strip_prefix(b":") else {
                return false;
            };
            return trim_start(rest).starts_with(b"true");
        }
        i += 1;
    }
    false
}

fn trim_start(mut bytes: &[u8]) -> &[u8] {
    while matches!(bytes.first(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
        bytes = &bytes[1..];
    }
    bytes
}

/// Name truncated to the 64-byte readdir cap on a char boundary.
fn truncate_text(name: &str) -> Text<64> {
    if let Some(text) = Text::from_str(name) {
        return text;
    }
    let mut end = 64.min(name.len());
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    Text::from_str(&name[..end]).unwrap_or_default()
}

fn join(dir: &str, name: &str) -> Option<Text<MAX_PATH>> {
    let mut buf = [0u8; MAX_PATH];
    let mut w = JsonWriter::new(&mut buf);
    if dir != "/" {
        w.raw(dir);
    }
    w.raw("/");
    w.raw(name);
    let len = w.finish()?;
    Text::from_str(core::str::from_utf8(&buf[..len]).ok()?)
}

fn suffix_path(path: &str, suffix: &str) -> Option<Text<MAX_PATH>> {
    let mut buf = [0u8; MAX_PATH];
    let mut w = JsonWriter::new(&mut buf);
    w.raw(path);
    w.raw(suffix);
    let len = w.finish()?;
    Text::from_str(core::str::from_utf8(&buf[..len]).ok()?)
}

/// One LIST_RESP entry. When it is the first on the page it must fit, so
/// an over-long name (only possible from a host backend; readdir caps at
/// 64) is truncated on a char boundary rather than stalling pagination.
fn build_entry(
    buf: &mut [u8],
    name: &str,
    size: u32,
    is_dir: bool,
    mtime: u32,
    must_fit: bool,
) -> Option<usize> {
    let mut name = name;
    loop {
        let mut w = JsonWriter::new(buf);
        w.raw("{\"n\":\"");
        w.escaped(name);
        w.raw("\",\"s\":");
        w.num(size);
        w.raw(",\"d\":");
        w.raw(if is_dir { "true" } else { "false" });
        w.raw(",\"t\":");
        w.num(mtime);
        w.raw("}");
        if let Some(n) = w.finish() {
            return Some(n);
        }
        if !must_fit || name.is_empty() {
            return None;
        }
        let mut end = name.len() - 1;
        while !name.is_char_boundary(end) {
            end -= 1;
        }
        name = &name[..end];
    }
}

fn emit(send: Send, kind: u8, body: impl FnOnce(&mut JsonWriter)) {
    let mut buf = [0u8; SEND_CAP];
    buf[0] = kind;
    let mut w = JsonWriter::new(&mut buf[1..]);
    body(&mut w);
    if let Some(n) = w.finish() {
        send(&buf[..n + 1]);
    }
}

fn result(send: Send, req: u32, op: &str, ok: bool, error: &str) {
    emit(send, FRAME_RESULT, |w| {
        w.raw("{\"req\":");
        w.num(req);
        w.raw(",\"op\":\"");
        w.raw(op);
        w.raw("\",\"ok\":");
        w.raw(if ok { "true" } else { "false" });
        w.raw(",\"error\":\"");
        w.escaped(error);
        w.raw("\"}");
    });
}

fn ack_up(send: Send, req: u32, next_offset: u32, window: u32) {
    emit(send, FRAME_ACK_UP, |w| {
        w.raw("{\"req\":");
        w.num(req);
        w.raw(",\"nextOffset\":");
        w.num(next_offset);
        w.raw(",\"window\":");
        w.num(window);
        w.raw("}");
    });
}

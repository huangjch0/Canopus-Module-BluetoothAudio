//! BandMusic song-transfer protocol: pure, allocator-free core.
//!
//! Wire format (see `docs/transfer-protocol.md` in this fork): one
//! CanopusConnect binary message per frame, first byte is the frame type.
//! Phone -> module: BEGIN=1, DATA=2, END=3, ABORT=4, QUERY=5.
//! Module -> phone: ACK=129, DONE=130, STATE=131, each `[u8][JSON]`.
//!
//! This module owns everything that does not touch hardware: BEGIN JSON
//! parsing and whitelists, CRC-32, the receive watermark/bitmap and ACK
//! policy, reply JSON building, the resume sidecar format, and the
//! `bandmusic-import.json` merge. The device crate owns the connect
//! callback and all file I/O.

/// Largest DATA payload: inbound binary data is at most 2031 bytes
/// (2048-byte L2 payload - 2-byte connect header - 15-byte module id
/// `bluetooth_audio`), minus the 9-byte DATA header.
pub const MAX_CHUNK_PAYLOAD: u32 = 2022;
pub const MIN_CHUNK_PAYLOAD: u32 = 64;
/// Chunks the phone may have unacknowledged. The supervisor RX ring has
/// 16 large slots (4 in the static fallback); a window of 8 with an ACK
/// every half window keeps the fallback survivable via retransmit.
pub const WINDOW_CHUNKS: u32 = 8;
pub const ACK_EVERY_CHUNKS: u32 = WINDOW_CHUNKS / 2;
pub const ACK_MAX_DELAY_MS: u32 = 100;
pub const MAX_SONG_SIZE: u32 = 128 * 1024 * 1024;

pub const FRAME_BEGIN: u8 = 1;
pub const FRAME_DATA: u8 = 2;
pub const FRAME_END: u8 = 3;
pub const FRAME_ABORT: u8 = 4;
pub const FRAME_QUERY: u8 = 5;
pub const FRAME_ACK: u8 = 129;
pub const FRAME_DONE: u8 = 130;
pub const FRAME_STATE: u8 = 131;

/// Fixed-capacity UTF-8 text, truncated never: constructors reject overflow.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct Text<const N: usize> {
    buf: [u8; N],
    len: u8,
}

impl<const N: usize> Default for Text<N> {
    fn default() -> Self {
        Self {
            buf: [0; N],
            len: 0,
        }
    }
}

impl<const N: usize> Text<N> {
    pub const fn from_str_const(value: &str) -> Self {
        let mut text = Self {
            buf: [0; N],
            len: 0,
        };
        let bytes = value.as_bytes();
        let mut i = 0;
        while i < bytes.len() && i < N {
            text.buf[i] = bytes[i];
            i += 1;
        }
        text.len = i as u8;
        text
    }
    pub fn from_str(value: &str) -> Option<Self> {
        if value.len() > N {
            return None;
        }
        let mut text = Self::default();
        text.buf[..value.len()].copy_from_slice(value.as_bytes());
        text.len = value.len() as u8;
        Some(text)
    }
    pub fn as_str(&self) -> &str {
        core::str::from_utf8(&self.buf[..self.len as usize]).unwrap_or("")
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct BeginMeta {
    pub id: Text<48>,
    pub ext: Text<8>,
    pub title: Text<96>,
    pub artist: Text<64>,
    pub album: Text<64>,
    pub size: u32,
    pub crc32: u32,
    pub duration_ms: u32,
    pub chunk_size: u32,
}

impl Default for BeginMeta {
    fn default() -> Self {
        Self {
            id: Text::default(),
            ext: Text::default(),
            title: Text::default(),
            artist: Text::default(),
            album: Text::default(),
            size: 0,
            crc32: 0,
            duration_ms: 0,
            chunk_size: 0,
        }
    }
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum TransferError {
    BadJson,
    BadId,
    BadExt,
    BadSize,
    BadChunkSize,
    TextTooLong,
    BadOffset,
    BadLength,
    OutsideWindow,
}

impl TransferError {
    pub fn message(self) -> &'static str {
        match self {
            Self::BadJson => "bad begin json",
            Self::BadId => "bad id",
            Self::BadExt => "bad ext",
            Self::BadSize => "bad size",
            Self::BadChunkSize => "bad chunkSize",
            Self::TextTooLong => "metadata too long",
            Self::BadOffset => "bad offset",
            Self::BadLength => "bad chunk length",
            Self::OutsideWindow => "outside window",
        }
    }
}

const EXTS: [&str; 7] = ["mp3", "m4a", "aac", "flac", "opus", "wav", "ogg"];

pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 48
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub fn valid_ext(ext: &str) -> bool {
    EXTS.contains(&ext)
}

// ---- minimal JSON field extraction -------------------------------------
// The BEGIN object is flat and phone-generated; a full parser is not
// warranted. Keys are matched as `"key"` followed by `:`; string values
// decode the standard escapes including \uXXXX surrogate pairs.

fn find_value<'a>(json: &'a [u8], key: &str) -> Option<&'a [u8]> {
    let mut i = 0;
    while i + key.len() + 2 <= json.len() {
        if json[i] == b'"'
            && &json[i + 1..i + 1 + key.len()] == key.as_bytes()
            && json[i + 1 + key.len()] == b'"'
        {
            let mut j = i + key.len() + 2;
            while j < json.len() && matches!(json[j], b' ' | b'\t' | b'\n' | b'\r' | b':') {
                if json[j] == b':' {
                    j += 1;
                    break;
                }
                j += 1;
            }
            while j < json.len() && matches!(json[j], b' ' | b'\t' | b'\n' | b'\r') {
                j += 1;
            }
            return Some(&json[j..]);
        }
        i += 1;
    }
    None
}

fn hex4(bytes: &[u8]) -> Option<u32> {
    if bytes.len() < 4 {
        return None;
    }
    let mut value = 0u32;
    for &b in &bytes[..4] {
        value = value * 16
            + match b {
                b'0'..=b'9' => u32::from(b - b'0'),
                b'a'..=b'f' => u32::from(b - b'a') + 10,
                b'A'..=b'F' => u32::from(b - b'A') + 10,
                _ => return None,
            };
    }
    Some(value)
}

/// Decodes a JSON string value into `out`; returns bytes written.
fn decode_string(value: &[u8], out: &mut [u8]) -> Option<usize> {
    if value.first() != Some(&b'"') {
        return None;
    }
    let mut i = 1;
    let mut n = 0;
    while i < value.len() {
        match value[i] {
            b'"' => return Some(n),
            b'\\' => {
                i += 1;
                let esc = *value.get(i)?;
                i += 1;
                let mut tmp = [0u8; 4];
                let decoded: &[u8] = match esc {
                    b'"' => b"\"",
                    b'\\' => b"\\",
                    b'/' => b"/",
                    b'b' => b"\x08",
                    b'f' => b"\x0c",
                    b'n' => b"\n",
                    b'r' => b"\r",
                    b't' => b"\t",
                    b'u' => {
                        let mut cp = hex4(value.get(i..)?)?;
                        i += 4;
                        if (0xd800..0xdc00).contains(&cp) {
                            // High surrogate: expect \uDC00..\uDFFF next.
                            if value.get(i) == Some(&b'\\') && value.get(i + 1) == Some(&b'u') {
                                let lo = hex4(value.get(i + 2..)?)?;
                                if (0xdc00..0xe000).contains(&lo) {
                                    cp = 0x10000 + ((cp - 0xd800) << 10) + (lo - 0xdc00);
                                    i += 6;
                                } else {
                                    return None;
                                }
                            } else {
                                return None;
                            }
                        }
                        let ch = char::from_u32(cp)?;
                        let len = ch.encode_utf8(&mut tmp).len();
                        if n + len > out.len() {
                            return None;
                        }
                        out[n..n + len].copy_from_slice(&tmp[..len]);
                        n += len;
                        continue;
                    }
                    _ => return None,
                };
                if n + decoded.len() > out.len() {
                    return None;
                }
                out[n..n + decoded.len()].copy_from_slice(decoded);
                n += decoded.len();
            }
            b if b < 0x20 => return None,
            b => {
                if n >= out.len() {
                    return None;
                }
                out[n] = b;
                n += 1;
                i += 1;
            }
        }
    }
    None
}

pub fn json_string<const N: usize>(json: &[u8], key: &str) -> Option<Text<N>> {
    let value = find_value(json, key)?;
    let mut text = Text::<N>::default();
    let n = decode_string(value, &mut text.buf)?;
    text.len = n as u8;
    core::str::from_utf8(&text.buf[..n]).ok()?;
    Some(text)
}

pub fn json_u32(json: &[u8], key: &str) -> Option<u32> {
    let value = find_value(json, key)?;
    let mut result: u64 = 0;
    let mut digits = 0;
    for &b in value {
        if b.is_ascii_digit() {
            result = result * 10 + u64::from(b - b'0');
            if result > u64::from(u32::MAX) {
                return None;
            }
            digits += 1;
        } else {
            break;
        }
    }
    if digits == 0 {
        None
    } else {
        Some(result as u32)
    }
}

pub fn parse_begin(json: &[u8]) -> Result<BeginMeta, TransferError> {
    let id: Text<48> = json_string(json, "id").ok_or(TransferError::BadId)?;
    if !valid_id(id.as_str()) {
        return Err(TransferError::BadId);
    }
    let ext_raw: Text<8> = json_string(json, "ext").ok_or(TransferError::BadExt)?;
    let mut ext_buf = [0u8; 8];
    for (i, b) in ext_raw.as_str().bytes().enumerate() {
        ext_buf[i] = b.to_ascii_lowercase();
    }
    let ext = Text::from_str(core::str::from_utf8(&ext_buf[..ext_raw.len as usize]).unwrap_or(""))
        .ok_or(TransferError::BadExt)?;
    if !valid_ext(ext.as_str()) {
        return Err(TransferError::BadExt);
    }
    let size = json_u32(json, "size").ok_or(TransferError::BadSize)?;
    if size == 0 || size > MAX_SONG_SIZE {
        return Err(TransferError::BadSize);
    }
    let crc32 = json_u32(json, "crc32").ok_or(TransferError::BadJson)?;
    let chunk_size = json_u32(json, "chunkSize").ok_or(TransferError::BadChunkSize)?;
    if !(MIN_CHUNK_PAYLOAD..=MAX_CHUNK_PAYLOAD).contains(&chunk_size) {
        return Err(TransferError::BadChunkSize);
    }
    let title: Text<96> = match json_string(json, "title") {
        Some(t) if !t.is_empty() => t,
        Some(_) => Text::from_str(id.as_str()).ok_or(TransferError::TextTooLong)?,
        None if find_value(json, "title").is_some() => return Err(TransferError::TextTooLong),
        None => Text::from_str(id.as_str()).ok_or(TransferError::TextTooLong)?,
    };
    let artist: Text<64> = match json_string(json, "artist") {
        Some(t) => t,
        None if find_value(json, "artist").is_some() => return Err(TransferError::TextTooLong),
        None => Text::default(),
    };
    let album: Text<64> = match json_string(json, "album") {
        Some(t) => t,
        None if find_value(json, "album").is_some() => return Err(TransferError::TextTooLong),
        None => Text::default(),
    };
    Ok(BeginMeta {
        id,
        ext,
        title,
        artist,
        album,
        size,
        crc32,
        duration_ms: json_u32(json, "durationMs").unwrap_or(0),
        chunk_size,
    })
}

/// Extracts the optional `id` of END/ABORT/QUERY frames.
pub fn parse_frame_id(json: &[u8]) -> Option<Text<48>> {
    json_string(json, "id").filter(|id| valid_id(id.as_str()))
}

// ---- CRC-32 (IEEE, reflected) -------------------------------------------

const CRC_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

#[derive(Copy, Clone, Debug)]
pub struct Crc32 {
    state: u32,
}

impl Default for Crc32 {
    fn default() -> Self {
        Self::new()
    }
}

impl Crc32 {
    pub fn new() -> Self {
        Self { state: 0xffff_ffff }
    }
    pub fn update(&mut self, data: &[u8]) {
        let mut crc = self.state;
        for &b in data {
            crc = CRC_TABLE[((crc ^ u32::from(b)) & 0xff) as usize] ^ (crc >> 8);
        }
        self.state = crc;
    }
    pub fn finish(&self) -> u32 {
        self.state ^ 0xffff_ffff
    }
}

pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = Crc32::new();
    crc.update(data);
    crc.finish()
}

// ---- receive state -------------------------------------------------------

#[derive(Copy, Clone, Debug)]
pub struct Receiver {
    pub meta: BeginMeta,
    /// Contiguous bytes received from offset 0; the ACK watermark.
    pub next_offset: u32,
    /// Unique bytes received, including out-of-order chunks past the
    /// watermark.
    pub received: u32,
    /// Bit i: chunk starting at next_offset + i*chunk_size is on disk.
    bitmap: u64,
    chunks_since_ack: u32,
    last_ack_ms: u32,
}

impl Receiver {
    pub fn new(meta: BeginMeta, resume_offset: u32, now_ms: u32) -> Self {
        let resume = resume_offset.min(meta.size);
        Self {
            meta,
            next_offset: resume,
            received: resume,
            bitmap: 0,
            chunks_since_ack: 0,
            last_ack_ms: now_ms,
        }
    }

    pub fn window_bytes(&self) -> u32 {
        WINDOW_CHUNKS * self.meta.chunk_size
    }

    pub fn complete(&self) -> bool {
        self.next_offset >= self.meta.size
    }

    fn expected_len(&self, offset: u32) -> u32 {
        self.meta.chunk_size.min(self.meta.size - offset)
    }

    /// Validates a DATA chunk without mutating state, so the caller can
    /// write it to disk first and only then commit with `on_data`.
    /// Returns `Ok(true)` if the chunk is new, `Ok(false)` for a duplicate.
    pub fn check_data(&self, offset: u32, len: u32) -> Result<bool, TransferError> {
        if offset >= self.meta.size || offset % self.meta.chunk_size != 0 {
            return Err(TransferError::BadOffset);
        }
        if len != self.expected_len(offset) {
            return Err(TransferError::BadLength);
        }
        if offset < self.next_offset {
            return Ok(false);
        }
        let idx = (offset - self.next_offset) / self.meta.chunk_size;
        if idx >= WINDOW_CHUNKS {
            return Err(TransferError::OutsideWindow);
        }
        Ok(self.bitmap & (1u64 << idx) == 0)
    }

    /// Commits a chunk already written to disk. Returns true when an ACK
    /// should be sent now (half window, 100 ms, completion, or duplicate
    /// resync).
    pub fn on_data(&mut self, offset: u32, len: u32, now_ms: u32) -> bool {
        if offset < self.next_offset {
            return true; // duplicate below watermark: re-ACK to resync
        }
        let idx = (offset - self.next_offset) / self.meta.chunk_size;
        if idx < 64 && self.bitmap & (1u64 << idx) != 0 {
            return true; // duplicate in window
        }
        if idx < 64 {
            self.bitmap |= 1u64 << idx;
        }
        self.received = self.received.saturating_add(len).min(self.meta.size);
        while self.bitmap & 1 != 0 && self.next_offset < self.meta.size {
            self.next_offset += self.expected_len(self.next_offset);
            self.bitmap >>= 1;
        }
        self.chunks_since_ack += 1;
        self.ack_due(now_ms)
    }

    pub fn ack_due(&self, now_ms: u32) -> bool {
        self.complete()
            || self.chunks_since_ack >= ACK_EVERY_CHUNKS
            || (self.chunks_since_ack > 0
                && now_ms.wrapping_sub(self.last_ack_ms) >= ACK_MAX_DELAY_MS)
    }

    pub fn mark_acked(&mut self, now_ms: u32) {
        self.chunks_since_ack = 0;
        self.last_ack_ms = now_ms;
    }
}

// ---- JSON building --------------------------------------------------------

pub struct JsonWriter<'a> {
    buf: &'a mut [u8],
    len: usize,
    overflow: bool,
}

impl<'a> JsonWriter<'a> {
    pub fn new(buf: &'a mut [u8]) -> Self {
        Self {
            buf,
            len: 0,
            overflow: false,
        }
    }
    pub fn raw(&mut self, text: &str) {
        if self.len + text.len() > self.buf.len() {
            self.overflow = true;
            return;
        }
        self.buf[self.len..self.len + text.len()].copy_from_slice(text.as_bytes());
        self.len += text.len();
    }
    pub fn escaped(&mut self, text: &str) {
        for ch in text.chars() {
            match ch {
                '"' => self.raw("\\\""),
                '\\' => self.raw("\\\\"),
                '\n' => self.raw("\\n"),
                '\r' => self.raw("\\r"),
                '\t' => self.raw("\\t"),
                c if (c as u32) < 0x20 => self.raw(" "),
                c => {
                    let mut tmp = [0u8; 4];
                    self.raw(c.encode_utf8(&mut tmp));
                }
            }
        }
    }
    pub fn num(&mut self, value: u32) {
        let mut tmp = [0u8; 10];
        let mut i = tmp.len();
        let mut v = value;
        if v == 0 {
            self.raw("0");
            return;
        }
        while v > 0 {
            i -= 1;
            tmp[i] = b'0' + (v % 10) as u8;
            v /= 10;
        }
        self.raw(core::str::from_utf8(&tmp[i..]).unwrap_or(""));
    }
    pub fn len_so_far(&self) -> usize {
        self.len
    }
    pub fn finish(self) -> Option<usize> {
        if self.overflow { None } else { Some(self.len) }
    }
}

fn frame(buf: &mut [u8], kind: u8, body: impl FnOnce(&mut JsonWriter)) -> Option<usize> {
    if buf.is_empty() {
        return None;
    }
    buf[0] = kind;
    let mut w = JsonWriter::new(&mut buf[1..]);
    body(&mut w);
    w.finish().map(|n| n + 1)
}

pub fn build_ack(buf: &mut [u8], id: &str, next_offset: u32, window: u32) -> Option<usize> {
    frame(buf, FRAME_ACK, |w| {
        w.raw("{\"id\":\"");
        w.escaped(id);
        w.raw("\",\"nextOffset\":");
        w.num(next_offset);
        w.raw(",\"window\":");
        w.num(window);
        w.raw("}");
    })
}

pub fn build_done(buf: &mut [u8], id: &str, ok: bool, error: &str) -> Option<usize> {
    frame(buf, FRAME_DONE, |w| {
        w.raw("{\"id\":\"");
        w.escaped(id);
        w.raw("\",\"ok\":");
        w.raw(if ok { "true" } else { "false" });
        w.raw(",\"error\":\"");
        w.escaped(error);
        w.raw("\"}");
    })
}

pub struct StateSnapshot<'a> {
    pub receiving: bool,
    pub id: &'a str,
    pub received: u32,
    pub next_offset: u32,
    pub size: u32,
    pub done: bool,
    pub dir: &'a str,
}

pub fn build_state(buf: &mut [u8], state: &StateSnapshot) -> Option<usize> {
    frame(buf, FRAME_STATE, |w| {
        w.raw("{\"receiving\":");
        w.raw(if state.receiving { "true" } else { "false" });
        w.raw(",\"id\":\"");
        w.escaped(state.id);
        w.raw("\",\"received\":");
        w.num(state.received);
        w.raw(",\"nextOffset\":");
        w.num(state.next_offset);
        w.raw(",\"size\":");
        w.num(state.size);
        w.raw(",\"done\":");
        w.raw(if state.done { "true" } else { "false" });
        w.raw(",\"dir\":\"");
        w.escaped(state.dir);
        w.raw("\"}");
    })
}

// ---- resume sidecar --------------------------------------------------------
// `<id>.<ext>.part.meta`: written on BEGIN and on every ACK so a reboot or
// module reload resumes from the durable watermark, never from the sparse
// .part length (out-of-order chunks may have punched holes in it).

pub fn build_sidecar(buf: &mut [u8], meta: &BeginMeta, next_offset: u32) -> Option<usize> {
    let mut w = JsonWriter::new(buf);
    w.raw("{\"id\":\"");
    w.escaped(meta.id.as_str());
    w.raw("\",\"ext\":\"");
    w.escaped(meta.ext.as_str());
    w.raw("\",\"size\":");
    w.num(meta.size);
    w.raw(",\"crc32\":");
    w.num(meta.crc32);
    w.raw(",\"chunkSize\":");
    w.num(meta.chunk_size);
    w.raw(",\"nextOffset\":");
    w.num(next_offset);
    w.raw("}");
    w.finish()
}

/// Returns the durable watermark if the sidecar matches this BEGIN.
pub fn parse_sidecar(json: &[u8], meta: &BeginMeta) -> Option<u32> {
    if json_u32(json, "size")? != meta.size
        || json_u32(json, "crc32")? != meta.crc32
        || json_u32(json, "chunkSize")? != meta.chunk_size
    {
        return None;
    }
    let next = json_u32(json, "nextOffset")?;
    if next > meta.size {
        return None;
    }
    // Round down to a chunk boundary (a torn final write must not be
    // claimed); a complete file keeps its exact size.
    Some(if next == meta.size {
        next
    } else {
        next - next % meta.chunk_size
    })
}

// ---- bandmusic-import.json merge -------------------------------------------
// The QuickApp merges this file into index.json on open, skipping ids that
// are already indexed. We merge idempotently here as well so re-sending a
// song never duplicates the entry.

pub fn build_import_entry(buf: &mut [u8], meta: &BeginMeta, file_name: &str) -> Option<usize> {
    let mut w = JsonWriter::new(buf);
    w.raw("{\"id\":\"");
    w.escaped(meta.id.as_str());
    w.raw("\",\"title\":\"");
    w.escaped(meta.title.as_str());
    w.raw("\",\"artist\":\"");
    w.escaped(meta.artist.as_str());
    w.raw("\",\"album\":\"");
    w.escaped(meta.album.as_str());
    w.raw("\",\"file\":\"");
    w.escaped(file_name);
    w.raw("\",\"size\":");
    w.num(meta.size);
    w.raw(",\"durationMs\":");
    w.num(meta.duration_ms);
    w.raw(",\"ext\":\"");
    w.escaped(meta.ext.as_str());
    w.raw("\"}");
    w.finish()
}

fn import_contains_id(existing: &[u8], id: &str) -> bool {
    let mut cursor = 0;
    while cursor < existing.len() {
        let Some(value) = find_value(&existing[cursor..], "id") else {
            return false;
        };
        let value_at = existing.len() - value.len();
        let mut buf = [0u8; 48];
        if let Some(n) = decode_string(value, &mut buf) {
            if &buf[..n] == id.as_bytes() {
                return true;
            }
        }
        cursor = value_at + 4;
    }
    false
}

/// Merges `entry` (one JSON object) into the existing import array.
/// Returns bytes written to `out`, or None if `out` is too small.
/// A missing/empty/corrupt existing file is replaced by `[entry]`.
pub fn merge_import(existing: &[u8], entry: &[u8], id: &str, out: &mut [u8]) -> Option<usize> {
    let trimmed_end = existing
        .iter()
        .rposition(|b| !matches!(b, b' ' | b'\t' | b'\n' | b'\r'))
        .map(|i| i + 1)
        .unwrap_or(0);
    let existing = &existing[..trimmed_end];
    let mut w = JsonWriter::new(out);
    if existing.is_empty() || existing[0] != b'[' || existing[existing.len() - 1] != b']' {
        w.raw("[");
        w.raw(core::str::from_utf8(entry).ok()?);
        w.raw("]");
        return w.finish();
    }
    if import_contains_id(existing, id) {
        w.raw(core::str::from_utf8(existing).ok()?);
        return w.finish();
    }
    let inner = &existing[1..existing.len() - 1];
    let inner_empty = inner
        .iter()
        .all(|b| matches!(b, b' ' | b'\t' | b'\n' | b'\r'));
    w.raw(core::str::from_utf8(&existing[..existing.len() - 1]).ok()?);
    if !inner_empty {
        w.raw(",");
    }
    w.raw(core::str::from_utf8(entry).ok()?);
    w.raw("]");
    w.finish()
}

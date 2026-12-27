//! Host tests for the file service: the core `Service` over a std::fs
//! backend rooted at a temporary directory that stands in for `/`.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use canopus_bluetooth_audio_core::filesvc::*;
use canopus_bluetooth_audio_core::transfer::crc32;

struct TempFs {
    root: PathBuf,
}

impl TempFs {
    fn new() -> Self {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let root = std::env::temp_dir().join(format!(
            "filesvc-test-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("data")).unwrap();
        Self { root }
    }
    fn map(&self, path: &str) -> PathBuf {
        self.root.join(path.trim_start_matches('/'))
    }
    fn put(&self, path: &str, data: &[u8]) {
        let mapped = self.map(path);
        std::fs::create_dir_all(mapped.parent().unwrap()).unwrap();
        std::fs::write(mapped, data).unwrap();
    }
    fn get(&self, path: &str) -> Vec<u8> {
        std::fs::read(self.map(path)).unwrap()
    }
    fn has(&self, path: &str) -> bool {
        self.map(path).exists()
    }
}

impl Drop for TempFs {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn io_err(error: &std::io::Error) -> &'static str {
    use std::io::ErrorKind::*;
    match error.kind() {
        NotFound => "not found",
        AlreadyExists => "exists",
        DirectoryNotEmpty => "not empty",
        NotADirectory => "not dir",
        IsADirectory => "is dir",
        _ => "io error",
    }
}

impl Fs for TempFs {
    type File = File;
    fn stat(&mut self, path: &str) -> Option<FileStat> {
        let meta = std::fs::metadata(self.map(path)).ok()?;
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs() as u32);
        Some(FileStat {
            size: meta.len().min(u64::from(u32::MAX)) as u32,
            is_dir: meta.is_dir(),
            mtime,
        })
    }
    fn list(
        &mut self,
        path: &str,
        visit: &mut dyn FnMut(&str, bool) -> bool,
    ) -> Result<(), &'static str> {
        let entries = std::fs::read_dir(self.map(path)).map_err(|e| io_err(&e))?;
        // Sorted for deterministic pagination in tests; device order is
        // whatever readdir yields.
        let mut names: Vec<(String, bool)> = entries
            .filter_map(|entry| entry.ok())
            .map(|entry| {
                (
                    entry.file_name().to_string_lossy().into_owned(),
                    entry.file_type().map(|t| t.is_dir()).unwrap_or(false),
                )
            })
            .collect();
        names.sort();
        for (name, is_dir) in &names {
            if !visit(name, *is_dir) {
                break;
            }
        }
        Ok(())
    }
    fn mkdir(&mut self, path: &str) -> Result<(), &'static str> {
        std::fs::create_dir(self.map(path)).map_err(|e| io_err(&e))
    }
    fn remove_file(&mut self, path: &str) -> Result<(), &'static str> {
        std::fs::remove_file(self.map(path)).map_err(|e| io_err(&e))
    }
    fn rmdir(&mut self, path: &str) -> Result<(), &'static str> {
        std::fs::remove_dir(self.map(path)).map_err(|e| io_err(&e))
    }
    fn rename(&mut self, from: &str, to: &str) -> Result<(), &'static str> {
        std::fs::rename(self.map(from), self.map(to)).map_err(|e| io_err(&e))
    }
    fn open_read(&mut self, path: &str) -> Result<File, &'static str> {
        File::open(self.map(path)).map_err(|e| io_err(&e))
    }
    fn open_write(&mut self, path: &str, trunc: bool) -> Result<File, &'static str> {
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(trunc)
            .open(self.map(path))
            .map_err(|e| io_err(&e))
    }
    fn read(&mut self, file: &mut File, buf: &mut [u8]) -> Result<usize, &'static str> {
        file.read(buf).map_err(|e| io_err(&e))
    }
    fn write(&mut self, file: &mut File, data: &[u8]) -> Result<(), &'static str> {
        file.write_all(data).map_err(|e| io_err(&e))
    }
    fn seek(&mut self, file: &mut File, offset: u32) -> Result<(), &'static str> {
        file.seek(SeekFrom::Start(u64::from(offset)))
            .map(|_| ())
            .map_err(|e| io_err(&e))
    }
    fn sync(&mut self, file: &mut File) {
        let _ = file.sync_all();
    }
    fn close(&mut self, _file: File) {}
}

struct Harness {
    service: Service<TempFs>,
    sent: Vec<Vec<u8>>,
    /// When set, `send` reports busy after this many queued frames.
    send_budget: Option<usize>,
    now_ms: u32,
}

impl Harness {
    fn new() -> Self {
        Self {
            service: Service::new(TempFs::new()),
            sent: Vec::new(),
            send_budget: None,
            now_ms: 0,
        }
    }
    fn fs(&mut self) -> &mut TempFs {
        self.service.fs_mut()
    }
    fn send(&mut self, frame: &[u8]) -> bool {
        let sent = &mut self.sent;
        let budget = &mut self.send_budget;
        self.service.handle(frame, self.now_ms, &mut |bytes| {
            if let Some(left) = budget {
                if *left == 0 {
                    return false;
                }
                *left -= 1;
            }
            assert!(bytes.len() <= SEND_CAP, "reply {}B over cap", bytes.len());
            sent.push(bytes.to_vec());
            true
        })
    }
    fn json(&mut self, kind: u8, body: &str) {
        let mut frame = vec![kind];
        frame.extend_from_slice(body.as_bytes());
        assert!(self.send(&frame), "frame {kind} not handled");
    }
    fn take(&mut self) -> Vec<Vec<u8>> {
        std::mem::take(&mut self.sent)
    }
    fn last_json(&mut self) -> String {
        let frame = self.sent.last().expect("a reply").clone();
        String::from_utf8(frame[1..].to_vec()).unwrap()
    }
}

fn num(json: &str, key: &str) -> u32 {
    let needle = format!("\"{key}\":");
    let at = json
        .find(&needle)
        .unwrap_or_else(|| panic!("{key} in {json}"))
        + needle.len();
    json[at..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect::<String>()
        .parse()
        .unwrap()
}

#[test]
fn list_paginates_within_budget_and_stats_entries() {
    let mut h = Harness::new();
    for i in 0..30 {
        h.fs()
            .put(&format!("/data/dir/file-{i:02}.bin"), &vec![7u8; i + 1]);
    }
    h.fs().put("/data/dir/sub/inner.txt", b"hi");
    let mut seen = Vec::new();
    let mut offset = 0;
    loop {
        h.json(
            FRAME_LIST,
            &format!(r#"{{"req":1,"path":"/data/dir","offset":{offset}}}"#),
        );
        let json = h.last_json();
        assert_eq!(num(&json, "total"), 31, "{json}");
        assert_eq!(num(&json, "offset"), offset);
        let page: Vec<&str> = json.matches("\"n\":\"").collect();
        assert!(!page.is_empty(), "empty page at {offset}: {json}");
        for part in json.split("\"n\":\"").skip(1) {
            seen.push(part.split('"').next().unwrap().to_string());
        }
        offset += page.len() as u32;
        if !json.contains("\"more\":true") {
            break;
        }
    }
    assert_eq!(seen.len(), 31);
    assert!(seen.contains(&"sub".to_string()));
    // Sizes/mtimes come from per-entry stat.
    h.json(FRAME_LIST, r#"{"req":2,"path":"/data/dir/sub","offset":0}"#);
    let json = h.last_json();
    assert!(
        json.contains(r#"{"n":"inner.txt","s":2,"d":false,"t":"#),
        "{json}"
    );
    // Root lists the top level; missing and non-directory paths error.
    h.json(FRAME_LIST, r#"{"req":3,"path":"/","offset":0}"#);
    assert!(h.last_json().contains("\"n\":\"data\""));
    h.json(FRAME_LIST, r#"{"req":4,"path":"/data/nope","offset":0}"#);
    assert!(h.last_json().contains(r#""error":"not found""#));
    h.json(
        FRAME_LIST,
        r#"{"req":5,"path":"/data/dir/sub/inner.txt","offset":0}"#,
    );
    assert!(h.last_json().contains(r#""error":"not dir""#));
}

#[test]
fn stat_reports_exists_size_dir_mtime() {
    let mut h = Harness::new();
    h.fs().put("/data/a.txt", b"hello");
    h.json(FRAME_STAT, r#"{"req":7,"path":"/data/a.txt"}"#);
    let json = h.last_json();
    assert_eq!(h.sent.last().unwrap()[0], FRAME_STAT_RESP);
    assert!(json.contains(r#""exists":true"#), "{json}");
    assert_eq!(num(&json, "size"), 5);
    assert!(json.contains(r#""dir":false"#));
    assert!(num(&json, "mtime") > 0);
    h.json(FRAME_STAT, r#"{"req":8,"path":"/data/missing"}"#);
    assert!(h.last_json().contains(r#""exists":false"#));
    h.json(FRAME_STAT, r#"{"req":9,"path":"/"}"#);
    assert!(h.last_json().contains(r#""dir":true"#));
}

#[test]
fn mkdir_rename_delete_and_recursive_delete() {
    let mut h = Harness::new();
    h.json(FRAME_MKDIR, r#"{"req":1,"path":"/data/new"}"#);
    assert!(h.last_json().contains(r#""ok":true"#));
    h.json(FRAME_MKDIR, r#"{"req":2,"path":"/data/new"}"#);
    assert!(h.last_json().contains(r#""error":"exists""#));
    h.fs().put("/data/new/a/b/c.txt", b"x");
    h.fs().put("/data/new/top.txt", b"y");
    // Non-recursive delete of a nonempty directory fails.
    h.json(
        FRAME_DELETE,
        r#"{"req":3,"path":"/data/new","recursive":false}"#,
    );
    assert!(h.last_json().contains(r#""ok":false"#), "{}", h.last_json());
    // Rename moves the tree; renaming onto an existing path is refused.
    h.json(
        FRAME_RENAME,
        r#"{"req":4,"from":"/data/new","to":"/data/moved"}"#,
    );
    assert!(h.last_json().contains(r#""ok":true"#));
    assert!(h.fs().has("/data/moved/a/b/c.txt"));
    h.fs().put("/data/other.txt", b"z");
    h.json(
        FRAME_RENAME,
        r#"{"req":5,"from":"/data/other.txt","to":"/data/moved/top.txt"}"#,
    );
    assert!(h.last_json().contains(r#""error":"exists""#));
    h.json(
        FRAME_RENAME,
        r#"{"req":6,"from":"/data/nope","to":"/data/x"}"#,
    );
    assert!(h.last_json().contains(r#""error":"not found""#));
    // Recursive delete removes the whole tree; a file deletes plainly.
    h.json(
        FRAME_DELETE,
        r#"{"req":7,"path":"/data/moved","recursive":true}"#,
    );
    assert!(h.last_json().contains(r#""ok":true"#));
    assert!(!h.fs().has("/data/moved"));
    h.json(FRAME_DELETE, r#"{"req":8,"path":"/data/other.txt"}"#);
    assert!(h.last_json().contains(r#""ok":true"#));
    h.json(FRAME_DELETE, r#"{"req":9,"path":"/data/other.txt"}"#);
    assert!(h.last_json().contains(r#""error":"not found""#));
}

#[test]
fn traversal_and_protected_paths_are_rejected() {
    let mut h = Harness::new();
    h.fs().put("/data/canopus/supervisor.elf", b"elf");
    for (kind, body) in [
        (FRAME_LIST, r#"{"req":1,"path":"/etc","offset":0}"#),
        (FRAME_LIST, r#"{"req":1,"path":"/data/../etc","offset":0}"#),
        (FRAME_STAT, r#"{"req":1,"path":"/data/./a"}"#),
        (FRAME_STAT, r#"{"req":1,"path":"/data//a"}"#),
        (FRAME_STAT, r#"{"req":1,"path":"data/a"}"#),
        (FRAME_STAT, r#"{"req":1,"path":"/datafoo"}"#),
        (FRAME_STAT, "{\"req\":1,\"path\":\"/data/a\\u0001b\"}"),
        (FRAME_DELETE, r#"{"req":1,"path":"/data","recursive":true}"#),
        (FRAME_DELETE, r#"{"req":1,"path":"/","recursive":true}"#),
        (
            FRAME_DELETE,
            r#"{"req":1,"path":"/data/app","recursive":true}"#,
        ),
        (
            FRAME_DELETE,
            r#"{"req":1,"path":"/data/canopus","recursive":true}"#,
        ),
        (
            FRAME_DELETE,
            r#"{"req":1,"path":"/data/canopus/supervisor.elf"}"#,
        ),
        (
            FRAME_RENAME,
            r#"{"req":1,"from":"/data/canopus","to":"/data/x"}"#,
        ),
        (FRAME_MKDIR, r#"{"req":1,"path":"/data/canopus/evil"}"#),
        (
            FRAME_UPLOAD_BEGIN,
            r#"{"req":1,"path":"/data/canopus/supervisor.elf","size":1,"crc32":0,"chunkSize":512}"#,
        ),
    ] {
        h.json(kind, body);
        let json = h.last_json();
        assert!(
            json.contains(r#""ok":false"#),
            "kind {kind} {body} -> {json}"
        );
    }
    assert!(h.fs().has("/data/canopus/supervisor.elf"));
    // Reading protected paths is fine.
    h.json(
        FRAME_STAT,
        r#"{"req":2,"path":"/data/canopus/supervisor.elf"}"#,
    );
    assert!(h.last_json().contains(r#""exists":true"#));
}

#[test]
fn df_reports_unknown_zeroes() {
    let mut h = Harness::new();
    h.json(FRAME_DF, r#"{"req":42}"#);
    assert_eq!(h.sent.last().unwrap()[0], FRAME_DF_RESP);
    assert_eq!(h.last_json(), r#"{"req":42,"total":0,"free":0}"#);
}

fn upload_data(h: &mut Harness, seq: u32, offset: u32, payload: &[u8]) {
    let mut frame = vec![FRAME_UPLOAD_DATA];
    frame.extend_from_slice(&seq.to_le_bytes());
    frame.extend_from_slice(&offset.to_le_bytes());
    frame.extend_from_slice(payload);
    assert!(h.send(&frame));
}

#[test]
fn upload_streams_out_of_order_resumes_and_verifies_crc() {
    let mut h = Harness::new();
    h.fs().put("/data/up/keep.txt", b"keep");
    let data: Vec<u8> = (0..2500u32).map(|i| (i % 251) as u8).collect();
    let begin = format!(
        r#"{{"req":10,"path":"/data/up/blob.bin","size":{},"crc32":{},"chunkSize":1000}}"#,
        data.len(),
        crc32(&data)
    );
    h.json(FRAME_UPLOAD_BEGIN, &begin);
    assert_eq!(h.sent.last().unwrap()[0], FRAME_ACK_UP);
    assert_eq!(num(&h.last_json(), "nextOffset"), 0);
    assert_eq!(num(&h.last_json(), "window"), 8000);
    // Out of order + duplicate within the window.
    upload_data(&mut h, 1, 1000, &data[1000..2000]);
    upload_data(&mut h, 1, 1000, &data[1000..2000]); // duplicate: resync ACK
    assert_eq!(num(&h.last_json(), "nextOffset"), 0);
    // END before completion resyncs instead of finishing.
    h.json(FRAME_UPLOAD_END, r#"{"req":10}"#);
    assert_eq!(num(&h.last_json(), "nextOffset"), 0);
    h.now_ms += 200; // past the 100 ms ACK delay
    upload_data(&mut h, 0, 0, &data[0..1000]);
    assert_eq!(num(&h.last_json(), "nextOffset"), 2000);
    // A fresh BEGIN (e.g. after a reconnect) resumes from the watermark.
    h.json(FRAME_UPLOAD_BEGIN, &begin);
    assert_eq!(num(&h.last_json(), "nextOffset"), 2000);
    upload_data(&mut h, 2, 2000, &data[2000..]);
    h.json(FRAME_UPLOAD_END, r#"{"req":10}"#);
    assert!(
        h.last_json().contains(r#""op":"upload","ok":true"#),
        "{}",
        h.last_json()
    );
    assert_eq!(h.fs().get("/data/up/blob.bin"), data);
    assert!(!h.fs().has("/data/up/blob.bin.part"));
    assert!(!h.fs().has("/data/up/blob.bin.part.meta"));
    // Re-uploading identical bytes is idempotent: ACK at full size, END ok.
    h.json(FRAME_UPLOAD_BEGIN, &begin);
    assert_eq!(num(&h.last_json(), "nextOffset"), 2500);
    h.json(FRAME_UPLOAD_END, r#"{"req":10}"#);
    assert!(h.last_json().contains(r#""ok":true"#));
}

#[test]
fn upload_crc_mismatch_and_bad_params_are_rejected() {
    let mut h = Harness::new();
    let data = b"abcd".repeat(100);
    let begin = format!(
        r#"{{"req":3,"path":"/data/bad.bin","size":{},"crc32":{},"chunkSize":512}}"#,
        data.len(),
        crc32(&data) ^ 1
    );
    h.json(FRAME_UPLOAD_BEGIN, &begin);
    upload_data(&mut h, 0, 0, &data);
    h.json(FRAME_UPLOAD_END, r#"{"req":3}"#);
    assert!(h.last_json().contains(r#""error":"crc32 mismatch""#));
    assert!(!h.fs().has("/data/bad.bin"));
    assert!(h.fs().has("/data/bad.bin.part")); // kept, watermark reset
    // Bad chunk size / oversize are refused at BEGIN.
    h.json(
        FRAME_UPLOAD_BEGIN,
        r#"{"req":4,"path":"/data/x","size":1,"crc32":0,"chunkSize":63}"#,
    );
    assert!(h.last_json().contains(r#""error":"bad chunkSize""#));
    // Zero-byte upload round-trips.
    h.json(
        FRAME_UPLOAD_BEGIN,
        r#"{"req":5,"path":"/data/empty","size":0,"crc32":0,"chunkSize":512}"#,
    );
    h.json(FRAME_UPLOAD_END, r#"{"req":5}"#);
    assert!(h.last_json().contains(r#""ok":true"#));
    assert_eq!(h.fs().get("/data/empty"), Vec::<u8>::new());
}

#[test]
fn download_streams_chunks_and_resumes_after_busy() {
    let mut h = Harness::new();
    let data: Vec<u8> = (0..2000u32).map(|i| (i % 253) as u8).collect();
    h.fs().put("/data/dl.bin", &data);
    // Ring accepts only 2 frames, then reports busy mid-stream.
    h.send_budget = Some(2);
    h.json(
        FRAME_DOWNLOAD,
        r#"{"req":20,"path":"/data/dl.bin","offset":0}"#,
    );
    let frames = h.take();
    assert_eq!(frames.len(), 2);
    assert!(frames.iter().all(|f| f[0] == FRAME_DATA_DOWN));
    assert_eq!(frames[0].len(), 9 + DOWNLOAD_CHUNK);
    let mut received = Vec::new();
    for frame in &frames {
        let offset = u32::from_le_bytes(frame[5..9].try_into().unwrap()) as usize;
        assert_eq!(offset, received.len());
        received.extend_from_slice(&frame[9..]);
    }
    // Phone resumes from its next expected offset; stream completes with a
    // short final chunk plus RESULT ok.
    h.send_budget = None;
    h.json(
        FRAME_DOWNLOAD,
        &format!(
            r#"{{"req":21,"path":"/data/dl.bin","offset":{}}}"#,
            received.len()
        ),
    );
    let frames = h.take();
    let (result_frame, chunks) = frames.split_last().unwrap();
    assert_eq!(result_frame[0], FRAME_RESULT);
    for frame in chunks {
        assert_eq!(frame[0], FRAME_DATA_DOWN);
        let seq = u32::from_le_bytes(frame[1..5].try_into().unwrap());
        let offset = u32::from_le_bytes(frame[5..9].try_into().unwrap()) as usize;
        assert_eq!(seq, offset as u32 / DOWNLOAD_CHUNK as u32);
        assert_eq!(offset, received.len());
        received.extend_from_slice(&frame[9..]);
    }
    assert_eq!(received, data);
    // Exact chunk multiple: empty terminator chunk, then RESULT.
    h.fs()
        .put("/data/exact.bin", &vec![9u8; DOWNLOAD_CHUNK * 2]);
    h.json(
        FRAME_DOWNLOAD,
        r#"{"req":22,"path":"/data/exact.bin","offset":0}"#,
    );
    let frames = h.take();
    assert_eq!(frames.len(), 4); // 2 chunks + empty terminator + RESULT
    assert_eq!(frames[2].len(), 9);
    // Errors: directory, missing file, offset past EOF.
    h.json(FRAME_DOWNLOAD, r#"{"req":23,"path":"/data","offset":0}"#);
    assert!(h.last_json().contains(r#""error":"is dir""#));
    h.json(
        FRAME_DOWNLOAD,
        r#"{"req":24,"path":"/data/nope","offset":0}"#,
    );
    assert!(h.last_json().contains(r#""error":"not found""#));
    h.json(
        FRAME_DOWNLOAD,
        r#"{"req":25,"path":"/data/dl.bin","offset":2001}"#,
    );
    assert!(h.last_json().contains(r#""error":"bad offset""#));
}

#[test]
fn unknown_frames_fall_through_to_transfer() {
    let mut h = Harness::new();
    assert!(!h.send(&[1, b'{', b'}'])); // transfer BEGIN
    assert!(!h.send(&[200]));
    assert!(!h.send(&[]));
}

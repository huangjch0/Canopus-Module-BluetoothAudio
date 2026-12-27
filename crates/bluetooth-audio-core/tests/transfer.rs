use canopus_bluetooth_audio_core::transfer::*;

fn meta(size: u32, chunk: u32) -> BeginMeta {
    let json = format!(
        r#"{{"id":"song-1","ext":"MP3","size":{size},"crc32":305419896,"title":"Té \"x\"","artist":"A","album":"","durationMs":1234,"chunkSize":{chunk}}}"#
    );
    parse_begin(json.as_bytes()).unwrap()
}

#[test]
fn parse_begin_validates_and_normalises() {
    let m = meta(10_000, 2016);
    assert_eq!(m.id.as_str(), "song-1");
    assert_eq!(m.ext.as_str(), "mp3");
    assert_eq!(m.title.as_str(), "Té \"x\"");
    assert_eq!(m.crc32, 305419896);
    assert_eq!(m.duration_ms, 1234);
}

#[test]
fn parse_begin_rejects_bad_fields() {
    for json in [
        r#"{"id":"../evil","ext":"mp3","size":1,"crc32":0,"chunkSize":512}"#,
        r#"{"id":"a/b","ext":"mp3","size":1,"crc32":0,"chunkSize":512}"#,
        r#"{"id":"ok","ext":"exe","size":1,"crc32":0,"chunkSize":512}"#,
        r#"{"id":"ok","ext":"mp3","size":0,"crc32":0,"chunkSize":512}"#,
        r#"{"id":"ok","ext":"mp3","size":1,"crc32":0,"chunkSize":2023}"#,
        r#"{"id":"ok","ext":"mp3","size":1,"crc32":0,"chunkSize":63}"#,
        r#"{"id":"ok","ext":"mp3","size":1,"chunkSize":512}"#,
    ] {
        assert!(parse_begin(json.as_bytes()).is_err(), "{json}");
    }
}

#[test]
fn crc32_matches_known_vector() {
    assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
    let mut crc = Crc32::new();
    crc.update(b"1234");
    crc.update(b"56789");
    assert_eq!(crc.finish(), 0xcbf4_3926);
}

#[test]
fn receiver_watermark_bitmap_and_ack_policy() {
    let m = meta(1000, 100);
    let mut rx = Receiver::new(m, 0, 0);
    // Out of order within the window: watermark stays, received grows.
    assert_eq!(rx.check_data(200, 100), Ok(true));
    assert!(!rx.on_data(200, 100, 0));
    assert_eq!(rx.next_offset, 0);
    assert_eq!(rx.received, 100);
    // Duplicate is detected and forces a resync ACK.
    assert_eq!(rx.check_data(200, 100), Ok(false));
    assert!(rx.on_data(200, 100, 0));
    // Filling the hole advances past the buffered chunk.
    assert!(!rx.on_data(0, 100, 0));
    assert_eq!(rx.next_offset, 100);
    rx.on_data(100, 100, 0);
    assert_eq!(rx.next_offset, 300);
    // Outside the 8-chunk window is rejected.
    assert_eq!(
        rx.check_data(1100 - 100, 100),
        Err(TransferError::BadOffset)
    );
    assert_eq!(rx.check_data(900, 0), Err(TransferError::BadLength));
    let mut rx2 = Receiver::new(meta(100_000, 100), 0, 0);
    assert_eq!(rx2.check_data(800, 100), Err(TransferError::OutsideWindow));
    // ACK every half window (4 new chunks).
    for i in 0..3 {
        assert!(!rx2.on_data(i * 100, 100, 0));
    }
    assert!(rx2.on_data(300, 100, 0));
    rx2.mark_acked(0);
    // ... or after 100 ms with data outstanding.
    assert!(!rx2.on_data(400, 100, 50));
    assert!(rx2.ack_due(100));
}

#[test]
fn receiver_resume_and_completion() {
    let mut rx = Receiver::new(meta(250, 100), 200, 0);
    assert_eq!(rx.next_offset, 200);
    assert_eq!(rx.check_data(100, 100), Ok(false)); // below watermark
    assert!(rx.on_data(200, 50, 0)); // final partial chunk completes
    assert!(rx.complete());
    assert_eq!(rx.received, 250);
}

#[test]
fn sidecar_roundtrip_and_mismatch() {
    let m = meta(10_000, 2016);
    let mut buf = [0u8; 256];
    let n = build_sidecar(&mut buf, &m, 4032).unwrap();
    assert_eq!(parse_sidecar(&buf[..n], &m), Some(4032));
    // Torn watermark rounds down to a chunk boundary.
    let n = build_sidecar(&mut buf, &m, 4033).unwrap();
    assert_eq!(parse_sidecar(&buf[..n], &m), Some(4032));
    let other = meta(9_999, 2016);
    assert_eq!(parse_sidecar(&buf[..n], &other), None);
}

#[test]
fn import_merge_is_idempotent() {
    let m = meta(10_000, 2016);
    let mut entry = [0u8; 512];
    let entry_len = build_import_entry(&mut entry, &m, "song-1.mp3").unwrap();
    let mut out = [0u8; 4096];
    let n = merge_import(b"", &entry[..entry_len], "song-1", &mut out).unwrap();
    let first = String::from_utf8(out[..n].to_vec()).unwrap();
    assert!(first.starts_with("[{\"id\":\"song-1\""));
    // Merging again changes nothing.
    let n2 = merge_import(first.as_bytes(), &entry[..entry_len], "song-1", &mut out).unwrap();
    assert_eq!(&out[..n2], first.as_bytes());
    // A different id appends; corrupt content is replaced.
    let n3 = merge_import(first.as_bytes(), &entry[..entry_len], "song-2", &mut out).unwrap();
    assert_eq!(out[..n3].iter().filter(|b| **b == b'{').count(), 2);
    let n4 = merge_import(b"garbage", &entry[..entry_len], "song-1", &mut out).unwrap();
    assert_eq!(&out[..n4], first.as_bytes());
    let n5 = merge_import(b"[]", &entry[..entry_len], "song-1", &mut out).unwrap();
    assert_eq!(&out[..n5], first.as_bytes());
}

#[test]
fn reply_frames_are_typed_json() {
    let mut buf = [0u8; 480];
    let n = build_ack(&mut buf, "song-1", 4032, 16128).unwrap();
    assert_eq!(buf[0], FRAME_ACK);
    assert_eq!(
        &buf[1..n],
        br#"{"id":"song-1","nextOffset":4032,"window":16128}"#
    );
    let n = build_done(&mut buf, "song-1", false, "crc32 mismatch").unwrap();
    assert_eq!(buf[0], FRAME_DONE);
    assert!(
        core::str::from_utf8(&buf[1..n])
            .unwrap()
            .contains("\"ok\":false")
    );
    let n = build_state(
        &mut buf,
        &StateSnapshot {
            receiving: true,
            id: "song-1",
            received: 5,
            next_offset: 5,
            size: 10,
            done: false,
            dir: "/data/app/com.firefly.bandmusic/files/music",
        },
    )
    .unwrap();
    assert_eq!(buf[0], FRAME_STATE);
    assert!(n <= 480);
}

//! BandMusic file service device layer (BandMusic fork addition).
//!
//! Implements the core file-service `Fs` trait over the Supervisor FS
//! service (`ctx->fs`) and dispatches frames 10..=19 from the shared
//! CanopusConnect callback in `transfer.rs`, under the same lock.
//! Protocol and operation logic: `canopus_bluetooth_audio_core::filesvc`
//! and `docs/file-service-protocol.md`.
//!
//! The Supervisor FS ABI has no statvfs, so DF reports total/free 0
//! (unknown). `rmdir` needs FS service version 2 and is version-checked
//! before use; recursive delete is built from opendir/readdir + remove +
//! rmdir in the core.

use canopus_abi::{FS_CREATE, FS_RDWR, FS_TRUNC};
use canopus_bluetooth_audio_core::filesvc::{FileStat, Fs, Service};

use super::transfer;

struct DeviceFs;

impl Fs for DeviceFs {
    type File = i32;

    fn stat(&mut self, path: &str) -> Option<FileStat> {
        transfer::fs_stat_full(path).map(|(size, is_dir, mtime)| FileStat {
            size,
            is_dir,
            mtime,
        })
    }

    fn list(
        &mut self,
        path: &str,
        visit: &mut dyn FnMut(&str, bool) -> bool,
    ) -> Result<(), &'static str> {
        if transfer::fs_list(path, visit) {
            Ok(())
        } else {
            Err("io error")
        }
    }

    fn mkdir(&mut self, path: &str) -> Result<(), &'static str> {
        if transfer::fs_mkdir_raw(path) {
            Ok(())
        } else {
            Err("io error")
        }
    }

    fn remove_file(&mut self, path: &str) -> Result<(), &'static str> {
        if transfer::fs_remove_ok(path) {
            Ok(())
        } else {
            Err("io error")
        }
    }

    fn rmdir(&mut self, path: &str) -> Result<(), &'static str> {
        match transfer::fs_rmdir(path) {
            rc if rc >= 0 => Ok(()),
            -39 => Err("not empty"),
            -20 => Err("not dir"),
            -38 => Err("rmdir unsupported"),
            _ => Err("io error"),
        }
    }

    fn rename(&mut self, from: &str, to: &str) -> Result<(), &'static str> {
        if transfer::fs_rename(from, to) {
            Ok(())
        } else {
            Err("io error")
        }
    }

    fn open_read(&mut self, path: &str) -> Result<i32, &'static str> {
        // RDWR like the transfer receiver: upload CRC verification reads
        // back through the write handle.
        transfer::fs_open(path, FS_RDWR).ok_or("io error")
    }

    fn open_write(&mut self, path: &str, trunc: bool) -> Result<i32, &'static str> {
        let flags = FS_RDWR | FS_CREATE | if trunc { FS_TRUNC } else { 0 };
        transfer::fs_open(path, flags).ok_or("io error")
    }

    fn read(&mut self, file: &mut i32, buf: &mut [u8]) -> Result<usize, &'static str> {
        transfer::fs_read_fd(*file, buf).ok_or("io error")
    }

    fn write(&mut self, file: &mut i32, data: &[u8]) -> Result<(), &'static str> {
        if transfer::fs_write_all_fd(*file, data) {
            Ok(())
        } else {
            Err("io error")
        }
    }

    fn seek(&mut self, file: &mut i32, offset: u32) -> Result<(), &'static str> {
        if transfer::fs_seek(*file, offset) {
            Ok(())
        } else {
            Err("io error")
        }
    }

    fn sync(&mut self, file: &mut i32) {
        transfer::fs_sync(*file);
    }

    fn close(&mut self, file: i32) {
        transfer::fs_close(file);
    }
}

static mut SERVICE: Option<Service<DeviceFs>> = None;

/// Handles one inbound frame if it is a file-service frame (10..=19).
/// Called only from the transfer connect callback, under its lock, so the
/// static service state needs no further synchronisation. Replies go
/// through `transfer::try_send_frame`: a busy ring keeps the newest reply
/// pending for the next inbound frame, and a busy DATA_DOWN stops the
/// download burst so the phone can resume by offset.
pub fn handle(frame: &[u8]) -> bool {
    // SAFETY: under the transfer lock (see above).
    let service = unsafe {
        let slot = &mut *core::ptr::addr_of_mut!(SERVICE);
        slot.get_or_insert_with(|| Service::new(DeviceFs))
    };
    service.handle(frame, transfer::now_ms(), &mut |bytes| {
        transfer::try_send_frame(bytes)
    })
}

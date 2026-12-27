//! QuickApp JS Feature bridge: `canopus.btaudio` (BandMusic fork addition).
//!
//! Deliberately tiny: one synchronous method `call(op, arg)` returning a JSON
//! snapshot string. The QuickApp polls `call("getState","")` while its headset
//! page is open, so no async event plumbing is needed. Registration goes
//! through the Supervisor QuickApp service (ADR-CAN-014), measured on
//! xiaomi-band-10-pro-3.101.043 only; other targets skip registration.

use core::ffi::{c_char, c_void};
use core::{mem, ptr};

use canopus_bluetooth_audio_core::{ConnectionState, ScanState};

use super::runtime::with_core;

const NAME: &[u8] = b"canopus.btaudio\0";
const INSTANCE_HANDLE: usize = 112;

macro_rules! fw {
    ($address:expr, $ty:ty) => {
        mem::transmute::<usize, $ty>($address | 1)
    };
}

type Context = *mut c_void;
type Value = u64;
const UNDEFINED: Value = 3u64 << 32;
const EXCEPTION: Value = 6u64 << 32;

#[repr(C)]
struct Lifecycle {
    registered: Option<unsafe extern "C" fn(*const c_char)>,
    create: unsafe extern "C" fn(Context, usize),
    required: unsafe extern "C" fn(Context, usize),
    released: Option<unsafe extern "C" fn(Context, usize)>,
    destroy: unsafe extern "C" fn(Context, usize),
    final_hook: Option<unsafe extern "C" fn(Context, usize)>,
}

#[repr(C)]
struct Description {
    version: u32,
    name: *const c_char,
    interface_name: *const c_char,
    reserved: u32,
    lifecycle: *const Lifecycle,
    member_count: u32,
    members: *const c_void,
}
unsafe impl Sync for Description {}
unsafe impl Sync for Lifecycle {}

static LIFECYCLE: Lifecycle = Lifecycle {
    registered: None,
    create: on_create,
    required: on_required,
    released: None,
    destroy: on_destroy,
    final_hook: None,
};
static DESCRIPTION: Description = Description {
    version: 1,
    name: NAME.as_ptr().cast(),
    interface_name: NAME.as_ptr().cast(),
    reserved: 0,
    lifecycle: &LIFECYCLE,
    member_count: 0,
    members: ptr::null(),
};

/// Publish the Feature. Best-effort: failure leaves the native headset app
/// as the only control surface and must not fail module activation.
pub fn register(ctx: *const canopus_abi::ContextV1) {
    #[cfg(feature = "target-xiaomi-band-10-pro-3-101-043")]
    {
        let description = (&DESCRIPTION as *const Description).cast::<c_void>();
        let _ = unsafe {
            canopus_runtime::quickapp::register_feature(
                ctx as *const canopus_abi::CanopusContext,
                description,
            )
        };
    }
    #[cfg(not(feature = "target-xiaomi-band-10-pro-3-101-043"))]
    let _ = ctx;
}

#[allow(unsafe_op_in_unsafe_fn)]
unsafe extern "C" fn on_create(_context: Context, _prototype: usize) {}
#[allow(unsafe_op_in_unsafe_fn)]
unsafe extern "C" fn on_destroy(_context: Context, _prototype: usize) {}

#[allow(unsafe_op_in_unsafe_fn)]
unsafe extern "C" fn on_required(context: Context, instance: usize) {
    let object = ptr::read_unaligned((instance + INSTANCE_HANDLE) as *const Value);
    let name = b"call\0";
    let function = fw!(
        canopus_target_generated::CANOPUS_FW_QJS_NEW_C_FUNCTION2_CALLABLE,
        unsafe extern "C" fn(Context, usize, *const c_char, i32, i32, i32) -> Value
    )(
        context,
        native_call as *const () as usize,
        name.as_ptr().cast::<c_char>(),
        2,
        1,
        0,
    );
    if function == EXCEPTION {
        clear_exception(context);
        return;
    }
    let rc = fw!(
        canopus_target_generated::CANOPUS_FW_QJS_DEFINE_PROPERTY_VALUE_STR_CALLABLE,
        unsafe extern "C" fn(Context, Value, *const u8, Value, i32) -> i32
    )(context, object, name.as_ptr(), function, 7);
    if rc < 0 {
        clear_exception(context);
    }
}

#[allow(unsafe_op_in_unsafe_fn)]
unsafe fn clear_exception(context: Context) {
    let value = fw!(
        canopus_target_generated::CANOPUS_FW_QJS_GET_EXCEPTION_CALLABLE,
        unsafe extern "C" fn(Context) -> Value
    )(context);
    fw!(
        canopus_target_generated::CANOPUS_FW_QJS_FREE_VALUE_CALLABLE,
        unsafe extern "C" fn(Context, Value)
    )(context, value);
}

#[allow(unsafe_op_in_unsafe_fn)]
unsafe fn read_string(context: Context, value: Value, out: &mut [u8]) -> usize {
    if (value >> 32) as i32 != -7 {
        return 0;
    }
    let mut len = 0usize;
    let pointer = fw!(
        canopus_target_generated::CANOPUS_FW_QJS_TO_CSTRING_LEN2_CALLABLE,
        unsafe extern "C" fn(Context, *mut usize, Value, i32) -> *const u8
    )(context, &mut len, value, 0);
    if pointer.is_null() {
        clear_exception(context);
        return 0;
    }
    let n = len.min(out.len());
    out[..n].copy_from_slice(core::slice::from_raw_parts(pointer, n));
    fw!(
        canopus_target_generated::CANOPUS_FW_QJS_FREE_CSTRING_CALLABLE,
        unsafe extern "C" fn(Context, *const u8)
    )(context, pointer);
    n
}

#[allow(unsafe_op_in_unsafe_fn)]
unsafe extern "C" fn native_call(
    context: Context,
    _this: Value,
    argc: i32,
    argv: *const Value,
    _magic: i32,
) -> Value {
    let mut op = [0u8; 24];
    let mut arg = [0u8; 32];
    let (mut op_len, mut arg_len) = (0, 0);
    if argc > 0 && !argv.is_null() {
        op_len = read_string(context, *argv, &mut op);
        if argc > 1 {
            arg_len = read_string(context, *argv.add(1), &mut arg);
        }
    }
    let op = core::str::from_utf8(&op[..op_len]).unwrap_or("");
    let arg = core::str::from_utf8(&arg[..arg_len]).unwrap_or("");
    let mut buf = [0u8; 2048];
    let len = dispatch(op, arg, &mut buf);
    fw!(
        canopus_target_generated::CANOPUS_FW_QJS_NEW_STRING_LEN_CALLABLE,
        unsafe extern "C" fn(Context, *const u8, usize) -> Value
    )(context, buf.as_ptr(), len)
}

fn dispatch(op: &str, arg: &str, buf: &mut [u8]) -> usize {
    let mut error = "";
    with_core(|core| {
        let result = match op {
            "startScan" => core.controller.start_scan(),
            "stopScan" => core.controller.stop_scan(),
            "reconnectLast" => core.controller.reconnect(),
            "disconnect" => core.controller.disconnect(),
            "connect" => {
                let index = core
                    .controller
                    .model
                    .devices
                    .entries()
                    .iter()
                    .position(|d| d.address.text().as_str() == arg);
                match index {
                    Some(i) => core.controller.select(i),
                    None => {
                        error = "device not in scan list";
                        Ok(())
                    }
                }
            }
            // Snapshot-only: the transfer object is embedded below.
            "getState" | "transferState" => Ok(()),
            _ => Ok(()),
        };
        if result.is_err() && error.is_empty() {
            error = "operation failed";
        }
    });
    snapshot_json(error, buf)
}

struct Writer<'a> {
    buf: &'a mut [u8],
    len: usize,
}
impl Writer<'_> {
    fn s(&mut self, text: &str) {
        let n = text.len().min(self.buf.len() - self.len);
        self.buf[self.len..self.len + n].copy_from_slice(&text.as_bytes()[..n]);
        self.len += n;
    }
    fn esc(&mut self, text: &str) {
        for ch in text.chars() {
            match ch {
                '"' => self.s("\\\""),
                '\\' => self.s("\\\\"),
                c if (c as u32) < 0x20 => self.s(" "),
                c => {
                    let mut tmp = [0u8; 4];
                    self.s(c.encode_utf8(&mut tmp));
                }
            }
        }
    }
    fn num(&mut self, value: i32) {
        let mut tmp = [0u8; 12];
        let mut i = tmp.len();
        let mut v = (value as i64).unsigned_abs();
        if v == 0 {
            self.s("0");
            return;
        }
        while v > 0 {
            i -= 1;
            tmp[i] = b'0' + (v % 10) as u8;
            v /= 10;
        }
        if value < 0 {
            self.s("-");
        }
        self.s(core::str::from_utf8(&tmp[i..]).unwrap_or(""));
    }
}

fn snapshot_json(error: &str, buf: &mut [u8]) -> usize {
    let mut w = Writer { buf, len: 0 };
    with_core(|core| {
        super::sync_target_model(core);
        let model = &core.controller.model;
        let status = match model.connection {
            ConnectionState::Ready => "connected",
            ConnectionState::Pairing
            | ConnectionState::CheckingBond
            | ConnectionState::RemovingBond => "pairing",
            ConnectionState::Connecting
            | ConnectionState::Configuring
            | ConnectionState::WaitingForScanStop => "connecting",
            ConnectionState::Failed => "error",
            _ if matches!(model.scan, ScanState::Scanning | ScanState::Starting) => "scanning",
            _ => "idle",
        };
        w.s("{\"status\":\"");
        w.s(status);
        w.s("\",\"devices\":[");
        for (i, device) in model.devices.entries().iter().enumerate() {
            if i > 0 {
                w.s(",");
            }
            w.s("{\"address\":\"");
            w.s(device.address.text().as_str());
            w.s("\",\"name\":\"");
            w.esc(device.name.as_str());
            w.s("\",\"rssi\":");
            w.num(device.rssi);
            w.s(",\"bonded\":false}");
        }
        w.s("],\"connectedName\":\"");
        if let Some(peer) = model.connected {
            w.esc(peer.name.as_str());
        }
        w.s("\",\"connectedAddress\":\"");
        if let Some(peer) = model.connected {
            w.s(peer.address.text().as_str());
        }
        w.s("\",\"lastName\":\"");
        if let Some(peer) = model.remembered {
            w.esc(peer.name.as_str());
        }
        w.s("\",\"error\":\"");
        w.esc(if error.is_empty() && model.last_error != 0 {
            "operation failed"
        } else {
            error
        });
        w.s("\",\"transfer\":{\"receiving\":");
        let transfer = super::transfer::snapshot();
        w.s(if transfer.receiving { "true" } else { "false" });
        w.s(",\"id\":\"");
        w.esc(transfer.id.as_str());
        w.s("\",\"received\":");
        w.num(transfer.received as i32);
        w.s(",\"size\":");
        w.num(transfer.size as i32);
        w.s(",\"done\":");
        w.s(if transfer.done { "true" } else { "false" });
        w.s("}}");
    });
    w.len
}

#[allow(dead_code)]
const _: Value = UNDEFINED;

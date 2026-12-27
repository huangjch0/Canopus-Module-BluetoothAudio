#!/bin/sh
set -eu

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
CANOPUS=${CANOPUS_ROOT:-"$ROOT/../Canopus"}
TARGET_ID=${1:?usage: build-install-payload.sh target-id output-dir [extra-features]}
OUT=${2:?usage: build-install-payload.sh target-id output-dir [extra-features]}
EXTRA_FEATURES=${3:-}
TARGET_PROFILE="$ROOT/targets/$TARGET_ID.env"
[ -f "$TARGET_PROFILE" ] || {
  echo "error: unsupported module target: $TARGET_ID" >&2
  exit 1
}
. "$TARGET_PROFILE"
export CANOPUS_STATIC_CANDIDATE="${CANOPUS_STATIC_CANDIDATE:-0}"

TARGET_FIRMWARE_SHA256=$(python3 - "$CANOPUS/targets/$TARGET_ID/target.toml" "$TARGET_ID" <<'PY'
import pathlib, sys, tomllib
profile = tomllib.loads(pathlib.Path(sys.argv[1]).read_text())
if profile.get("target_id") != sys.argv[2]:
    raise SystemExit("target profile identity does not match requested target")
digest = profile.get("firmware_sha256", "")
if len(digest) != 64:
    raise SystemExit("target profile has no valid firmware_sha256")
try:
    bytes.fromhex(digest)
except ValueError as error:
    raise SystemExit("target profile firmware_sha256 is not hexadecimal") from error
print(digest)
PY
)
LIFECYCLE=$(python3 - "$ROOT/Canopus.toml" <<'PY'
import pathlib, sys, tomllib
value = tomllib.loads(pathlib.Path(sys.argv[1]).read_text())["module"]["lifecycle"]
classes = {
    "removable": 0,
    "resident-after-activation": 1,
    "always-resident": 2,
    "patch-reboot-required": 3,
}
if value not in classes:
    raise SystemExit(f"unsupported module lifecycle: {value}")
print(classes[value])
PY
)

TRIPLE=$RUST_TARGET_TRIPLE
CC=${CC:-clang}
FEATURES=$RUST_TARGET_FEATURE
if [ -n "$EXTRA_FEATURES" ]; then
  FEATURES="$FEATURES,$EXTRA_FEATURES"
fi
mkdir -p "$OUT"

NIGHTLY=${NIGHTLY_CARGO:-cargo +nightly}
LEAN_RUSTFLAGS="-C panic=abort -C target-cpu=$RUST_TARGET_CPU -Z unstable-options \
  -Z function-sections=no -C symbol-mangling-version=hashed \
  -Z location-detail=none -Z fmt-debug=none"

echo "[payload 1/3] cross-build Rust staticlib for $TARGET_ID"
# The default contains two words so rustup receives +nightly as a separate arg.
RUSTFLAGS="$LEAN_RUSTFLAGS" $NIGHTLY build \
  --manifest-path "$ROOT/Cargo.toml" --release --target "$TRIPLE" \
  -p canopus-bluetooth-audio-device --no-default-features \
  --features "$FEATURES"

echo "[payload 2/3] link, strip, and verify $TARGET_ID"
"$CC" --target=arm-none-eabi -mcpu="$RUST_TARGET_CPU" -mthumb -mfloat-abi=soft \
  -ffreestanding -fno-common -fno-builtin -fno-stack-protector \
  -fno-unwind-tables -fno-asynchronous-unwind-tables \
  -fdata-sections -ffunction-sections -Os -Wall -Wextra -Werror \
  -I"$CANOPUS/sdk/c" \
  -DCANOPUS_STATIC_CANDIDATE="$CANOPUS_STATIC_CANDIDATE" \
  -c "$ROOT/crates/bluetooth-audio-device/c_shim/canopus_ctor.c" \
  -o "$OUT/canopus_ctor.o"
"$ROOT/scripts/compile-sbc.sh" "$OUT" "$CC" "$RUST_TARGET_CPU"
"$ROOT/scripts/link-device.sh" \
  "$OUT" "$CC" "$RUST_TARGET_CPU" "$CANOPUS" "$TARGET_ID" "$ROOT" "$TRIPLE"
OBJCOPY=${RUST_OBJCOPY:-$(command -v rust-objcopy || find "$HOME/.rustup" -name rust-objcopy 2>/dev/null | head -1)}
if [ -n "$OBJCOPY" ]; then
  "$OBJCOPY" --remove-section=.llvmbc --strip-debug \
    "$OUT/bluetooth-audio.elf" "$OUT/bluetooth-audio.elf.strip"
  mv "$OUT/bluetooth-audio.elf.strip" "$OUT/bluetooth-audio.elf"
fi
"$CANOPUS/target/debug/canopus" verify "$OUT/bluetooth-audio.elf" \
  --target "$TARGET_ID" --targets-dir "$CANOPUS/targets"
"$ROOT/scripts/verify-device.sh" "$OUT/bluetooth-audio.elf" "$MODULE_MAX_SIZE"

echo "[payload 3/3] write and validate CMI2 receipt for $TARGET_ID"
# CMI2 receipts are unsigned: a 176-byte header carrying the module id,
# target id, firmware SHA-256 and module SHA-256 (see Canopus
# manager/package/canopus_installer_bundle.h). The version field is the
# module version_code from Canopus.toml.
python3 - "$OUT" "$LIFECYCLE" "$TARGET_ID" "$TARGET_FIRMWARE_SHA256" "$ROOT/Canopus.toml" <<'PY'
import hashlib, pathlib, struct, sys, tomllib
out = pathlib.Path(sys.argv[1])
lifecycle = int(sys.argv[2])
target_id = sys.argv[3]
firmware = bytes.fromhex(sys.argv[4])
version_code = tomllib.loads(pathlib.Path(sys.argv[5]).read_text())["module"]["version_code"]
module = (out / "bluetooth-audio.elf").read_bytes()
assert module[:4] == b"\x7fELF" and 512 <= len(module) <= 262144
module_sha = hashlib.sha256(module).digest()
receipt = struct.pack("<8I", 0x32494D43, 2, 176, 0, lifecycle, version_code, len(module), 0)
receipt += b"bluetooth_audio".ljust(32, b"\0")
receipt += target_id.encode("ascii").ljust(48, b"\0")
receipt += firmware + module_sha
assert len(receipt) == 176
(out / "receipt.bin").write_bytes(receipt)
print(
    f"payload OK: target={target_id} module={len(module)}B receipt={len(receipt)}B "
    f"version_code={version_code} sha256={module_sha.hex()}"
)
PY

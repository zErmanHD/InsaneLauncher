//! Intel `libxess_fg.dll` multi-frame unlock.
//!
//! Intel's XeSS 3 frame generation library caps non-Intel GPUs at 2x (one
//! interpolated frame). The cap is a handful of checks in the provider's
//! `.text`; the known 1.3.1.78 build (XeSS SDK 3.0.1 / 3.0.2) can be patched
//! in memory before its context is made, raising the reported and accepted
//! maximum interpolated frames to the requested count.
//!
//! Patch table and logic follow OptiScaler / AMD-NR's XeFGUnlock
//! (GPL-3.0): the provider build is identified by its PE timestamp and
//! `SizeOfImage`, every expected byte sequence is checked before writing,
//! each write is verified and a failed apply rolls all earlier writes back,
//! leaving the provider at its original 2x cap.

use std::ffi::c_void;
use std::sync::OnceLock;

use windows_sys::Win32::System::Memory::{PAGE_EXECUTE_READWRITE, VirtualProtect};

/// The only provider build this table was checked against.
const BUILD_NAME: &str = "libxess_fg.dll 1.3.1.78 (XeSS SDK 3.0.1 / 3.0.2)";
const BUILD_TIMESTAMP: u32 = 0x69cb_0f4d;
const BUILD_SIZE_OF_IMAGE: u32 = 0x015e_d000;

const P1_OFFSET: u32 = 0x20da4f;
const P1_EXPECTED: &[u8] = &[0x0f, 0x85, 0xcc, 0x00, 0x00, 0x00];
const P1_PATCHED: &[u8] = &[0xe9, 0xcd, 0x00, 0x00, 0x00, 0x90];
const P1_NAME: &str = "U1/frame-count-fallback";

const P2_OFFSET: u32 = 0x1a5de4;
const P2_EXPECTED: &[u8] = &[0x74, 0x09];
const P2_PATCHED: &[u8] = &[0xeb, 0x06];
const P2_NAME: &str = "U2/model-downgrade";

const P3_OFFSET: u32 = 0x1a517d;
const P3_EXPECTED: &[u8] = &[0xbb, 0x03, 0x00, 0x00, 0x00];
const P3_NAME: &str = "U3/default-ceiling";

const P4_OFFSET: u32 = 0x1a45c2;
const P4_EXPECTED: &[u8] = &[0xc7, 0x87, 0x6c, 0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00];
const P4_NAME: &str = "U4/override-clamp";

const P5_OFFSET: u32 = 0x20973b;
const P5_EXPECTED: &[u8] = &[0xb8, 0x01, 0x00, 0x00, 0x00];
const P5_NAME: &str = "U5/reported-maximum";

struct Plan {
    name: &'static str,
    offset: u32,
    expected: &'static [u8],
    patched: Vec<u8>,
}

fn plan(frames: u32) -> [Plan; 5] {
    let n = frames.to_le_bytes();
    [
        Plan {
            name: P1_NAME,
            offset: P1_OFFSET,
            expected: P1_EXPECTED,
            patched: P1_PATCHED.to_vec(),
        },
        Plan {
            name: P2_NAME,
            offset: P2_OFFSET,
            expected: P2_EXPECTED,
            patched: P2_PATCHED.to_vec(),
        },
        Plan {
            name: P3_NAME,
            offset: P3_OFFSET,
            expected: P3_EXPECTED,
            patched: [b"\xbb".as_slice(), &n].concat(),
        },
        Plan {
            name: P4_NAME,
            offset: P4_OFFSET,
            expected: P4_EXPECTED,
            patched: [b"\xc7\x87\x6c\x01\x00\x00".as_slice(), &n].concat(),
        },
        Plan {
            name: P5_NAME,
            offset: P5_OFFSET,
            expected: P5_EXPECTED,
            patched: [b"\xb8".as_slice(), &n].concat(),
        },
    ]
}

/// Whether the unlock is allowed (`LARP_XESS_MFG_UNLOCK=0` turns it off).
pub(crate) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        !matches!(
            std::env::var("LARP_XESS_MFG_UNLOCK").unwrap_or_default().trim().to_ascii_lowercase().as_str(),
            "0" | "off" | "false" | "no"
        )
    })
}

/// Check the in-memory PE headers of a loaded `libxess_fg.dll` against the
/// build this patch table knows.
fn check_build(base: *const u8) -> Result<(), String> {
    // SAFETY: `base` is the module handle of a loaded DLL, so its PE header
    // is mapped and readable; all offsets are inside the header before any
    // allocation is trusted.
    unsafe {
        if u16::from_le_bytes([*base, *base.add(1)]) != 0x5a4d {
            return Err("not a PE module (no MZ signature)".to_owned());
        }
        let lfanew = u32::from_le_bytes([
            *base.add(0x3c),
            *base.add(0x3d),
            *base.add(0x3e),
            *base.add(0x3f),
        ]) as usize;
        if lfanew < 0x40 || lfanew > 0x10000 {
            return Err(format!("unreasonable PE header offset {lfanew:#x}"));
        }
        let nt = base.add(lfanew);
        let sig = u32::from_le_bytes([*nt, *nt.add(1), *nt.add(2), *nt.add(3)]);
        if sig != 0x0000_4550 {
            return Err("not a PE module (no PE signature)".to_owned());
        }
        let timestamp = read_u32(nt.add(8));
        let magic = u16::from_le_bytes([*nt.add(24), *nt.add(25)]);
        if magic != 0x020b {
            return Err(format!("Pe32+ magic expected, got {magic:#x}"));
        }
        let size_of_image = read_u32(nt.add(24 + 56));
        if timestamp != BUILD_TIMESTAMP || size_of_image != BUILD_SIZE_OF_IMAGE {
            return Err(format!(
                "unrecognised libxess_fg build (timestamp {timestamp:#x}, SizeOfImage {size_of_image:#x}; \
                 the patch table is for {BUILD_NAME})"
            ));
        }
    }
    Ok(())
}

unsafe fn read_u32(p: *const u8) -> u32 {
    unsafe { std::ptr::read_unaligned(p.cast::<u32>()) }
}

fn bytes_at(base: *const u8, offset: u32, len: usize) -> &'static [u8] {
    // SAFETY: callers checked `offset + len` is inside the loaded image.
    unsafe { std::slice::from_raw_parts(base.add(offset as usize), len) }
}

fn set_protection(ptr: *const u8, len: usize, protection: u32) -> Result<u32, String> {
    let mut old = 0u32;
    // SAFETY: a mapped module range and a valid out pointer.
    let ok = unsafe { VirtualProtect(ptr.cast::<c_void>(), len, protection, &mut old) };
    if ok == 0 {
        return Err(format!("VirtualProtect failed for {len} bytes at {ptr:p}"));
    }
    Ok(old)
}

fn write_raw(ptr: *const u8, bytes: &[u8]) -> Result<(), String> {
    let old = set_protection(ptr, bytes.len(), PAGE_EXECUTE_READWRITE)?;
    // SAFETY: the range is writable now and `bytes` is a valid source.
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.cast_mut(), bytes.len()) };
    // SAFETY: restore the previous protection; the pointer and length are the same.
    unsafe {
        let mut tmp = 0u32;
        if VirtualProtect(ptr.cast::<c_void>(), bytes.len(), old, &mut tmp) == 0 {
            return Err(format!("VirtualProtect restore failed for {} bytes at {ptr:p}", bytes.len()));
        }
    }
    Ok(())
}

/// Unlock `module` (the HMODULE of `libxess_fg.dll`) for `frames` interpolated
/// frames (2 = 3x, 3 = 4x). Returns the provider build name on success; on
/// any mismatch or write failure all earlier writes are restored and an error
/// explains what did not fit.
pub(crate) fn apply(module: *mut c_void, frames: u32) -> Result<&'static str, String> {
    if module.is_null() {
        return Err("libxess_fg.dll module handle is null".to_owned());
    }
    if !(2..=5).contains(&frames) {
        return Err(format!("interpolated frame count {frames} out of the table's 2..=5 range"));
    }
    let base = module.cast::<u8>() as *const u8;
    check_build(base)?;
    let plan = plan(frames);

    // Check everything before the first write: a provider build that matches
    // the header but not the bytes is left untouched.
    for p in &plan {
        let len = p.expected.len();
        let got = bytes_at(base, p.offset, len);
        if got != p.expected {
            return Err(format!(
                "{} at {:#x} has unexpected bytes ({:02x?}); expected {:02x?}; provider left untouched",
                p.name, p.offset, got, p.expected
            ));
        }
    }

    let mut applied: Vec<&Plan> = Vec::with_capacity(plan.len());
    for p in &plan {
        let ptr = unsafe { base.add(p.offset as usize) };
        if let Err(why) = write_raw(ptr, &p.patched) {
            for done in applied.iter().rev() {
                let done_ptr = unsafe { base.add(done.offset as usize) };
                let _ = write_raw(done_ptr, done.expected);
            }
            return Err(format!("{}: {why}; earlier patches rolled back", p.name));
        }
        // Read back to verify the write actually landed.
        let got = bytes_at(base, p.offset, p.patched.len());
        if got != p.patched.as_slice() {
            for done in applied.iter().rev() {
                let done_ptr = unsafe { base.add(done.offset as usize) };
                let _ = write_raw(done_ptr, done.expected);
            }
            let _ = write_raw(ptr, p.expected);
            return Err(format!(
                "{} at {:#x} did not read back as written; earlier patches rolled back",
                p.name, p.offset
            ));
        }
        applied.push(p);
        tracing::debug!(patch = p.name, offset = format_args!("{:#x}", p.offset), "XeSS frame generation: provider patch applied");
    }
    tracing::info!(
        build = BUILD_NAME,
        interpolated = frames,
        multiplier = frames + 1,
        "XeSS frame generation: libxess_fg multi-frame unlock applied"
    );
    Ok(BUILD_NAME)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_plan_matches_known_fragments() {
        let p = plan(2);
        assert_eq!(p[0].patched, P1_PATCHED);
        assert_eq!(p[1].patched, P2_PATCHED);
        assert_eq!(p[2].patched, [0xbb, 0x02, 0x00, 0x00, 0x00]);
        assert_eq!(p[3].patched, [0xc7, 0x87, 0x6c, 0x01, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00]);
        assert_eq!(p[4].patched, [0xb8, 0x02, 0x00, 0x00, 0x00]);
    }

    #[test]
    fn null_module_is_rejected() {
        assert!(apply(std::ptr::null_mut(), 2).is_err());
    }
}

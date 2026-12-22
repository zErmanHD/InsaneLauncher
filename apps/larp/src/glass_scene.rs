//! Ported from PengVIn `apps/pengvin/src/glass_scene.rs` (GPL-3.0-or-later).
//!
//! The title draws glass a second time, after its water, when the camera is
//! under water. The set-up of that pass (`0x204CB0`) binds the quarter-size
//! copy of the scene the title makes for it (`0x204FE0`), then tests the pass
//! type (`0x205046`) and binds its black default over the copy. The glass then
//! leaves what is behind it times one minus its alpha: black where the alpha is
//! 1 (#2158). Nothing else in the title samples that copy.
//!
//! The pass type's test is replaced by one that also reads the set-up's flag
//! (`dil`) asking for the quarter-size copy, which only this pass sets: with
//! it set the copy stays bound. On by default; `LARP_GLASS_SCENE=off` (or `0`)
//! leaves the title as it is. The title's bytes are compared first so another
//! build is left untouched.

/// Offset in the retail image (`0x205046`):
/// `mov eax, esi; or eax, 0x20; cmp eax, 0x2B`, before `je 0x20533E`.
const DEFAULT_TEST_AT: usize = 0x20_5046;
const DEFAULT_TEST: [u8; 8] = [0x89, 0xF0, 0x83, 0xC8, 0x20, 0x83, 0xF8, 0x2B];

/// `lea eax, [rsi-0xB]; and al, 0xDF; or al, dil`: zero (taking the `je` that
/// binds defaults) only when `esi` is `0xB` or `0x2B` AND the quarter-copy
/// request flag in `dil` is clear.
const KEEP: [u8; 8] = [0x8D, 0x46, 0xF5, 0x24, 0xDF, 0x40, 0x08, 0xF8];

fn matches(base: usize, size: usize, at: usize, bytes: &[u8]) -> bool {
    if at.checked_add(bytes.len()).is_none_or(|end| end > size) {
        return false;
    }
    // SAFETY: inside the mapped image (checked against its size).
    unsafe { std::slice::from_raw_parts((base + at) as *const u8, bytes.len()) == bytes }
}

/// Applies the underwater glass scene-copy fix to the title image of `size`
/// bytes at `base`, unless `LARP_GLASS_SCENE=off`. Call before the title runs.
pub fn install(base: usize, size: usize) {
    let mode = std::env::var("LARP_GLASS_SCENE").unwrap_or_default();
    match mode.trim().to_ascii_lowercase().as_str() {
        "off" | "0" => tracing::info!(
            "title patch: underwater glass scene copy left as the title has it (LARP_GLASS_SCENE=off)"
        ),
        "" | "on" | "1" => tracing::info!("title patch: {}", glass_scene(base, size)),
        other => {
            tracing::warn!("title patch: LARP_GLASS_SCENE={other} is not known (on, off); on");
            tracing::info!("title patch: {}", glass_scene(base, size));
        }
    }
}

fn glass_scene(base: usize, size: usize) -> String {
    if !matches(base, size, DEFAULT_TEST_AT, &DEFAULT_TEST) {
        return "underwater glass scene copy left out: the title's bytes are not the ones expected (another build?)".into();
    }
    // SAFETY: checked against the exact three whole instructions at 0x205046
    // (every branch lands on the first byte); `KEEP` has identical length,
    // clobbers only eax as the original did, and sets ZF for the `je` after it.
    // No title thread runs yet.
    if let Err(e) = unsafe { larp_loader::patch(base + DEFAULT_TEST_AT, &DEFAULT_TEST, &KEEP) } {
        return format!("underwater glass scene copy: title+{DEFAULT_TEST_AT:#x} not patched: {e}");
    }
    "underwater glass keeps its quarter-size scene copy (LARP_GLASS_SCENE=off leaves it out)".into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keep_patch_matches_exact_length_and_logic() {
        assert_eq!(DEFAULT_TEST.len(), KEEP.len());
        // Simulate `lea eax, [rsi-0xB]; and al, 0xDF; or al, dil` -> ZF == (al == 0).
        let defaulted = |pass: u8, flag: bool| -> bool {
            let al = pass.wrapping_sub(0x0B) & 0xDF | u8::from(flag);
            al == 0
        };
        let without_flag: Vec<u8> = (0u8..=255).filter(|&p| defaulted(p, false)).collect();
        let with_flag: Vec<u8> = (0u8..=255).filter(|&p| defaulted(p, true)).collect();
        assert_eq!(without_flag, [0x0B, 0x2B]);
        assert!(with_flag.is_empty());
    }

    #[test]
    fn other_bytes_are_left_alone() {
        let image = vec![0xccu8; 0x21_0000];
        let base = image.as_ptr() as usize;
        assert!(glass_scene(base, image.len()).contains("left out"));
        assert!(glass_scene(base, 0x20_5048).contains("left out"));
    }
}

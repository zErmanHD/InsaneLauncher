//! The title's wait for its turn in a shared ring: a thread that has filled its place repeats a
//! `lock cmpxchg` until the thread before it is done, without a `pause` and without ever giving
//! its core up. With fewer cores than busy threads it then holds the core the other needs.
//!
//! [`install`] keeps the exchange and, while it fails, pauses, and every 64th time yields.
//! `LARP_TITLE_WAIT_YIELD=0`: the title's own loop.

use larp_loader::{DetourError, call_stub};

/// `mov eax, edi; lock cmpxchg [rsi+14h], dx; jne` back to the first.
const LOOP: [u8; 10] = [0x89, 0xf8, 0x66, 0xf0, 0x0f, 0xb1, 0x56, 0x14, 0x75, 0xf6];

extern "system" fn give_way() {
    std::thread::yield_now();
}

/// The loop as a function. What the title's epilogue restores right after (`rbx`) counts; `rsi`
/// and `rdi` outlive the call; `edx` is kept in the frame.
fn stub() -> Vec<u8> {
    let mut code = vec![
        0x48, 0x83, 0xec, 0x28, // sub rsp, 28h
        0x89, 0x54, 0x24, 0x20, // mov [rsp+20h], edx
        0x31, 0xdb, // xor ebx, ebx
        // again:
        0x89, 0xf8, // mov eax, edi
        0x66, 0xf0, 0x0f, 0xb1, 0x56, 0x14, // lock cmpxchg [rsi+14h], dx
        0x74, 0x1b, // je done
        0xf3, 0x90, // pause
        0xff, 0xc3, // inc ebx
        0xf6, 0xc3, 0x3f, // test bl, 3fh
        0x75, 0xed, // jne again
        0x48, 0xb8, // mov rax, give_way
    ];
    code.extend_from_slice(&(give_way as *const () as usize as u64).to_le_bytes());
    code.extend_from_slice(&[
        0xff, 0xd0, // call rax
        0x8b, 0x54, 0x24, 0x20, // mov edx, [rsp+20h]
        0xeb, 0xdb, // jmp again
        // done:
        0x48, 0x83, 0xc4, 0x28, // add rsp, 28h
        0xc3, // ret
    ]);
    code
}

/// # Safety
/// `at` is in mapped title code no thread runs yet, with a 16-byte aligned stack, `rbx` restored
/// by the code that follows.
unsafe fn patch(at: usize) -> Result<(), DetourError> {
    // SAFETY: as this function's contract; the bytes replaced are checked.
    unsafe { call_stub(at, &LOOP, &stub()) }
}

pub fn install(hash: &str, base: usize) {
    if std::env::var("LARP_TITLE_WAIT_YIELD").is_ok_and(|v| matches!(v.trim(), "0" | "off")) {
        return;
    }
    let Some(build) = larp_game::identify(hash) else {
        return;
    };
    // SAFETY: before the title's threads start; the site's frame is as `patch` asks.
    match unsafe { patch(base + build.turn_wait) } {
        Ok(()) => tracing::info!("title waits: the ring's turn wait yields (LARP_TITLE_WAIT_YIELD=0 for the title's own)"),
        Err(e) => tracing::warn!("title waits: left as they are: {e}"),
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU16, Ordering::*};

    #[test]
    fn the_wait_ends_with_its_turn_and_takes_it() {
        unsafe extern "system" {
            fn VirtualAlloc(at: *const u8, bytes: usize, how: u32, protect: u32) -> *mut u8;
        }
        // push rsi; push rdi; push rbx; mov rsi, rcx; mov edi, r8d; <loop>; pop rbx; pop rdi; pop rsi; ret
        let mut code = vec![0x56, 0x57, 0x53, 0x48, 0x89, 0xce, 0x44, 0x89, 0xc7];
        let at = code.len();
        code.extend_from_slice(&LOOP);
        code.extend_from_slice(&[0x5b, 0x5f, 0x5e, 0xc3]);
        // SAFETY: a page of our own, filled before it is run.
        let run: extern "system" fn(*const AtomicU16, u32, u32) -> u32 = unsafe {
            let page = VirtualAlloc(std::ptr::null(), 4096, 0x3000, 0x40);
            assert!(!page.is_null());
            page.copy_from_nonoverlapping(code.as_ptr(), code.len());
            patch(page as usize + at).unwrap();
            std::mem::transmute(page)
        };
        let ring: [AtomicU16; 16] = std::array::from_fn(|_| AtomicU16::new(0));
        ring[10].store(7, SeqCst);
        assert_eq!(run(ring.as_ptr(), 8, 7) as u16, 7, "its turn already: no wait");
        assert_eq!(ring[10].load(SeqCst), 8);
        std::thread::scope(|s| {
            let waiter = s.spawn(|| run(ring.as_ptr(), 0x1234, 9) as u16);
            std::thread::sleep(std::time::Duration::from_millis(30));
            assert!(!waiter.is_finished(), "not its turn");
            ring[10].store(9, SeqCst);
            assert_eq!(waiter.join().unwrap(), 9);
        });
        assert_eq!(ring[10].load(SeqCst), 0x1234, "the value survives the yields");
    }
}

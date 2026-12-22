//! Extended Win64 hook ABI with full GPR/XMM state and post-call (`after`) callbacks.

use std::ffi::c_void;

/// Full Win64 register frame saved on the title stack (`0x190` bytes, 8-byte aligned),
/// followed immediately at `ret + 8` by the caller's 32-byte shadow space and stack arguments.
///
/// Field offsets:
/// - `0x000..0x100`: `xmm[0..16]` (`0x10` bytes per XMM register)
/// - `0x100`: `rsp` (title `RSP` on hook entry; `[rsp]` is the return slot, `[rsp + 0x28]` is arg 5)
/// - `0x108..0x148`: `r15, r14, r13, r12, rbp, rdi, rsi, rbx`
/// - `0x148..0x190`: `r11, r10, r9, r8, rdx, rcx, rax, flags, ret` (matches [`crate::Regs`])
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct RegsEx {
    pub xmm: [[u8; 16]; 16],
    pub rsp: u64,
    pub r15: u64,
    pub r14: u64,
    pub r13: u64,
    pub r12: u64,
    pub rbp: u64,
    pub rdi: u64,
    pub rsi: u64,
    pub rbx: u64,
    pub r11: u64,
    pub r10: u64,
    pub r9: u64,
    pub r8: u64,
    pub rdx: u64,
    pub rcx: u64,
    pub rax: u64,
    pub flags: u64,
    pub ret: u64,
}

pub type CallbackEx = unsafe extern "win64" fn(*mut RegsEx);

#[repr(C)]
#[derive(Clone, Copy)]
pub struct HookEx {
    pub size: u32,
    pub before: Option<CallbackEx>,
    pub after: Option<CallbackEx>,
    /// Optional aligned, process-lifetime atomic word. Zero bypasses `before` and `after`.
    pub gate: *const u64,
    /// Zero for an entry hook. Otherwise the expected destination of a direct call.
    pub call_target: usize,
    /// At a call with `before` only: `before` sets `rax` to zero to proceed, or nonzero to
    /// return immediately without invoking the target or `after`.
    pub skippable: bool,
}

pub type StageEx =
    unsafe extern "C" fn(*mut c_void, usize, *const u8, usize, *const HookEx) -> bool;

#[cfg(test)]
mod tests {
    use std::mem::offset_of;

    use super::*;
    use crate::{Hook, Install, Regs};

    #[test]
    fn regs_ex_and_hook_ex_pin_win64_abi_layout() {
        let gpr_offsets = [
            ("xmm", offset_of!(RegsEx, xmm), 0x000),
            ("rsp", offset_of!(RegsEx, rsp), 0x100),
            ("r15", offset_of!(RegsEx, r15), 0x108),
            ("r14", offset_of!(RegsEx, r14), 0x110),
            ("r13", offset_of!(RegsEx, r13), 0x118),
            ("r12", offset_of!(RegsEx, r12), 0x120),
            ("rbp", offset_of!(RegsEx, rbp), 0x128),
            ("rdi", offset_of!(RegsEx, rdi), 0x130),
            ("rsi", offset_of!(RegsEx, rsi), 0x138),
            ("rbx", offset_of!(RegsEx, rbx), 0x140),
            ("r11", offset_of!(RegsEx, r11), 0x148),
            ("r10", offset_of!(RegsEx, r10), 0x150),
            ("r9", offset_of!(RegsEx, r9), 0x158),
            ("r8", offset_of!(RegsEx, r8), 0x160),
            ("rdx", offset_of!(RegsEx, rdx), 0x168),
            ("rcx", offset_of!(RegsEx, rcx), 0x170),
            ("rax", offset_of!(RegsEx, rax), 0x178),
            ("flags", offset_of!(RegsEx, flags), 0x180),
            ("ret", offset_of!(RegsEx, ret), 0x188),
        ];
        for (name, got, want) in gpr_offsets {
            assert_eq!(got, want, "RegsEx::{name}");
        }
        assert_eq!(size_of::<RegsEx>(), 0x190);
        assert_eq!(align_of::<RegsEx>(), 8);

        let v1_tail = 0x148;
        let tail_matches = [
            (offset_of!(RegsEx, r11), v1_tail + offset_of!(Regs, r11)),
            (offset_of!(RegsEx, r10), v1_tail + offset_of!(Regs, r10)),
            (offset_of!(RegsEx, r9), v1_tail + offset_of!(Regs, r9)),
            (offset_of!(RegsEx, r8), v1_tail + offset_of!(Regs, r8)),
            (offset_of!(RegsEx, rdx), v1_tail + offset_of!(Regs, rdx)),
            (offset_of!(RegsEx, rcx), v1_tail + offset_of!(Regs, rcx)),
            (offset_of!(RegsEx, rax), v1_tail + offset_of!(Regs, rax)),
            (offset_of!(RegsEx, flags), v1_tail + offset_of!(Regs, flags)),
            (offset_of!(RegsEx, ret), v1_tail + offset_of!(Regs, ret)),
        ];
        for (ex, v1) in tail_matches {
            assert_eq!(ex, v1);
        }
        assert_eq!(v1_tail + size_of::<Regs>(), size_of::<RegsEx>());

        let hook_offsets = [
            ("size", offset_of!(HookEx, size), 0x00),
            ("before", offset_of!(HookEx, before), 0x08),
            ("after", offset_of!(HookEx, after), 0x10),
            ("gate", offset_of!(HookEx, gate), 0x18),
            ("call_target", offset_of!(HookEx, call_target), 0x20),
            ("skippable", offset_of!(HookEx, skippable), 0x28),
        ];
        for (name, got, want) in hook_offsets {
            assert_eq!(got, want, "HookEx::{name}");
        }
        assert_eq!(size_of::<HookEx>(), 0x30);
        assert_eq!(align_of::<HookEx>(), 8);
    }

    #[test]
    fn legacy_install_without_stage_ex_refuses_extended_hooks() {
        unsafe extern "C" fn stub_stage(
            _: *mut c_void,
            _: usize,
            _: *const u8,
            _: usize,
            _: *const u8,
            _: *const Hook,
        ) -> bool {
            true
        }
        unsafe extern "win64" fn noop(_: *mut RegsEx) {}

        // SAFETY: null context is never dereferenced by stub_stage or absent stage_ex.
        let mut install = unsafe { Install::new(std::ptr::null_mut(), stub_stage) };
        // SAFETY: absent stage_ex returns false without touching the target image.
        unsafe {
            assert!(!install.entry_ex(0x1000, &[0x90; 5], Some(noop), None, None));
            assert!(!install.call_ex(0x1000, 0x2000, None, Some(noop), None, false));
        }
    }
}

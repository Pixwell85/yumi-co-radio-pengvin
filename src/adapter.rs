// SPDX-License-Identifier: GPL-3.0-or-later
// The station, wheel and metadata code was written for ABI 2.5. This fills those types from the
// current host table, which is the only one offering network access to programs and HTTPS.
use crate::Services;
use pengvin_mod::{
    CallbackEx, Hook, HookEx, Install, Regs as LegacyRegs, RegsEx,
    hud::Panel,
    session::{AudioV25, HostExt, InputExt, KeyEdgeFn, NativesExt, Pad, Streams},
};
use pengvin_sdk::{
    HostApi, LogLevel, Utf8,
    hooks::{HookCallback, HooksApi, NativesApi, Regs},
};
use std::{
    ffi::{c_char, c_void},
    mem::offset_of,
    sync::OnceLock,
};

const _: () = assert!(size_of::<Regs>() == size_of::<RegsEx>());
const _: () = assert!(
    offset_of!(Regs, r11) + size_of::<LegacyRegs>() == size_of::<Regs>()
        && offset_of!(Regs, r11) == offset_of!(RegsEx, r11)
);

struct Statics {
    natives: NativesApi,
    log: unsafe extern "C" fn(usize, u8, Utf8),
}
// The legacy native calls carry no context.
static STATICS: OnceLock<Statics> = OnceLock::new();

unsafe extern "C" fn log(ctx: usize, data: *const u8, len: usize) {
    if let Some(s) = STATICS.get() {
        unsafe { (s.log)(ctx, LogLevel::Info as u8, Utf8 { data, len }) };
    }
}
unsafe extern "C" fn show(_: usize, _: *const Panel) {}
unsafe extern "C" fn resolve(data: *const u8, len: usize) -> u64 {
    STATICS
        .get()
        .map_or(0, |s| unsafe { (s.natives.resolve)(Utf8 { data, len }) })
}
unsafe extern "C" fn invoke<const N: usize>(
    hash: u64,
    args: *const u64,
    len: usize,
    out: *mut u64,
) -> bool {
    STATICS
        .get()
        .is_some_and(|s| unsafe { (s.natives.invoke)(hash, args, len, out, N) })
}
unsafe extern "C" fn exists(hash: u64) -> bool {
    STATICS.get().is_some_and(|s| (s.natives.exists)(hash))
}
extern "C" fn script_thread() -> usize {
    STATICS.get().map_or(0, |s| (s.natives.script_thread)())
}
// Services the radio never calls.
unsafe extern "C" fn no_pattern(_: usize, _: usize, _: *const u8, _: usize) -> usize {
    0
}
extern "C" fn no_block(_: u32) {}
unsafe extern "C" fn no_pad(_: *mut Pad) -> bool {
    false
}
unsafe extern "C" fn no_subscribe(_: usize, _: KeyEdgeFn, _: usize) -> u64 {
    0
}
unsafe extern "C" fn no_unsubscribe(_: usize, _: u64) -> bool {
    false
}
unsafe extern "C" fn no_file(_: usize, _: u32, _: *const c_char, _: f32) -> bool {
    false
}

/// # Safety
/// `api` must be the live host table, whose services outlast the process's use of them.
pub unsafe fn services(api: &HostApi) -> Services {
    STATICS.get_or_init(|| Statics {
        natives: api.natives,
        log: api.log,
    });
    let a = &api.audio;
    Services {
        host: unsafe {
            pengvin_mod::Host::new(
                api.title_base,
                api.title_image_size,
                api.title_timestamp,
                api.ctx,
                api.memory.read,
                log,
                show,
            )
        },
        memory: HostExt {
            write: api.memory.write,
            is_readable: api.memory.is_readable,
            call_win64: api.memory.call_win64,
            find_pattern: no_pattern,
            title_tls_block: api.memory.title_tls_block,
            win32_tid: api.memory.win32_tid,
        },
        natives: unsafe { NativesExt::new(exists, invoke::<16>, script_thread) },
        input: unsafe {
            InputExt::new(
                0,
                no_block,
                no_pad,
                api.input.window_focused,
                no_subscribe,
                no_unsubscribe,
            )
        },
        resolve,
        invoke: invoke::<4>,
        streams: unsafe {
            Streams::new(
                a.ctx,
                a.stream_open,
                a.stream_write,
                a.stream_queued,
                a.stream_set_volume,
                a.stream_close,
            )
        },
        audio: AudioV25 {
            ctx: a.ctx,
            stream_pause: a.stream_set_paused,
            stream_flush: a.stream_flush,
            clip_play_file_slot: no_file,
            clip_play_pcm_slot: a.clip_play_pcm,
            clip_volume_slot: a.clip_set_volume,
            clip_stop_slot: a.clip_stop,
            clip_is_playing_slot: a.clip_is_playing,
            spatial_set_listener: a.spatial_set_listener,
            spatial_play_at: a.spatial_play_at,
            spatial_move_voice: a.spatial_move_voice,
            spatial_set_volume: a.spatial_set_volume,
            spatial_set_filter: a.spatial_set_filter,
            spatial_stop_voice: a.spatial_stop_voice,
            spatial_is_playing: a.spatial_is_playing,
        },
    }
}

enum Bridge {
    Tail(pengvin_mod::Before),
    Full {
        before: Option<CallbackEx>,
        after: Option<CallbackEx>,
    },
}
unsafe extern "C" fn before(user: usize, regs: *mut Regs) {
    match unsafe { &*(user as *const Bridge) } {
        Bridge::Tail(call) => unsafe {
            call(regs.byte_add(offset_of!(Regs, r11)).cast::<LegacyRegs>())
        },
        Bridge::Full {
            before: Some(call), ..
        } => unsafe { call(regs.cast()) },
        Bridge::Full { .. } => {}
    }
}
unsafe extern "C" fn after(user: usize, regs: *mut Regs) {
    if let Bridge::Full {
        after: Some(call), ..
    } = unsafe { &*(user as *const Bridge) }
    {
        unsafe { call(regs.cast()) }
    }
}
// Only entry hooks are staged by this mod; patches and call sites are refused.
unsafe fn entry(
    context: *mut c_void,
    address: usize,
    expected: *const u8,
    len: usize,
    bridge: Bridge,
    gate: *const u64,
) -> bool {
    let hooks = unsafe { &*context.cast::<HooksApi>() };
    let (b, a) = match &bridge {
        Bridge::Tail(_) => (Some(before as HookCallback), None),
        Bridge::Full {
            before: b,
            after: a,
        } => (
            b.map(|_| before as HookCallback),
            a.map(|_| after as HookCallback),
        ),
    };
    // Hooks live as long as the process, and so does what they call.
    let user = std::ptr::from_ref(Box::leak(Box::new(bridge))) as usize;
    unsafe { (hooks.stage_entry)(hooks.ctx, address, expected, len, b, a, user, gate) }
}
unsafe extern "C" fn stage(
    context: *mut c_void,
    address: usize,
    expected: *const u8,
    len: usize,
    _: *const u8,
    hook: *const Hook,
) -> bool {
    let Some(hook) = (unsafe { hook.as_ref() }) else {
        return false;
    };
    hook.call_target == 0
        && unsafe {
            entry(
                context,
                address,
                expected,
                len,
                Bridge::Tail(hook.before),
                hook.gate,
            )
        }
}
unsafe extern "C" fn stage_ex(
    context: *mut c_void,
    address: usize,
    expected: *const u8,
    len: usize,
    hook: *const HookEx,
) -> bool {
    let Some(hook) = (unsafe { hook.as_ref() }) else {
        return false;
    };
    let bridge = Bridge::Full {
        before: hook.before,
        after: hook.after,
    };
    hook.call_target == 0
        && unsafe { entry(context, address, expected, len, bridge, hook.gate) }
}
/// Valid while `hooks` is borrowed.
pub fn install(hooks: &HooksApi) -> Install {
    unsafe {
        Install::with_ex(
            std::ptr::from_ref(hooks).cast_mut().cast(),
            stage,
            stage_ex,
        )
    }
}

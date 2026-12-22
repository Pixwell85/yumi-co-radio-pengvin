// SPDX-License-Identifier: GPL-3.0-or-later
use crate::Services;
use std::{ffi::c_void, sync::Mutex};

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Output {
    context: *mut c_void,
    write: unsafe extern "C" fn(*mut c_void, *const f32, usize) -> usize,
    flush: unsafe extern "C" fn(*mut c_void),
}
// The C backend borrows this box until its joined destruction completes.
pub struct Audio {
    services: &'static Services,
    handle: u32,
    lock: Mutex<()>,
}
impl Audio {
    pub fn open(services: &'static Services) -> Option<Box<Self>> {
        Some(Box::new(Self {
            services,
            handle: services.streams.open(48000, 2, 1.)?,
            lock: Mutex::new(()),
        }))
    }
    pub fn output(&self) -> Output {
        Output {
            context: (self as *const Self).cast_mut().cast(),
            write,
            flush,
        }
    }
}
impl Drop for Audio {
    fn drop(&mut self) {
        self.services.streams.close(self.handle);
    }
}
unsafe extern "C" fn write(context: *mut c_void, data: *const f32, len: usize) -> usize {
    if context.is_null() || data.is_null() || len > 16384 || !len.is_multiple_of(2) {
        return 0;
    }
    let audio = unsafe { &*context.cast::<Audio>() };
    let _lock = audio.lock.lock().unwrap_or_else(|e| e.into_inner());
    // Bound latency after device stalls; never replay an old vehicle's audio.
    if audio.services.streams.queued(audio.handle) > 1920 {
        unsafe {
            (audio.services.audio.stream_flush)(audio.services.audio.ctx, audio.handle);
        }
    }
    audio.services.streams.write(audio.handle, unsafe {
        std::slice::from_raw_parts(data, len)
    })
}
unsafe extern "C" fn flush(context: *mut c_void) {
    if context.is_null() {
        return;
    }
    let audio = unsafe { &*context.cast::<Audio>() };
    let _lock = audio.lock.lock().unwrap_or_else(|e| e.into_inner());
    unsafe {
        (audio.services.audio.stream_flush)(audio.services.audio.ctx, audio.handle);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pengvin_mod::session::Streams;
    use std::sync::atomic::{AtomicUsize, Ordering};
    #[derive(Default)]
    struct Probe {
        opened: AtomicUsize,
        written: AtomicUsize,
        queued: AtomicUsize,
        flushed: AtomicUsize,
        closed: AtomicUsize,
    }
    unsafe fn probe(context: usize) -> &'static Probe {
        unsafe { &*(context as *const Probe) }
    }
    unsafe extern "C" fn open(ctx: usize, rate: u32, channels: u16, gain: f32) -> u32 {
        assert_eq!((rate, channels, gain), (48000, 2, 1.));
        unsafe { probe(ctx) }.opened.fetch_add(1, Ordering::Relaxed);
        7
    }
    unsafe extern "C" fn write_pcm(ctx: usize, handle: u32, data: *const f32, len: usize) -> usize {
        assert_eq!(handle, 7);
        assert_eq!(
            unsafe { std::slice::from_raw_parts(data, len) },
            &[0.25, -0.25]
        );
        unsafe { probe(ctx) }
            .written
            .fetch_add(len, Ordering::Relaxed);
        len
    }
    unsafe extern "C" fn queued(ctx: usize, _: u32) -> usize {
        unsafe { probe(ctx) }.queued.load(Ordering::Relaxed)
    }
    unsafe extern "C" fn volume(_: usize, _: u32, _: f32) {}
    unsafe extern "C" fn close(ctx: usize, handle: u32) {
        assert_eq!(handle, 7);
        unsafe { probe(ctx) }.closed.fetch_add(1, Ordering::Relaxed);
    }
    unsafe extern "C" fn flush_pcm(ctx: usize, handle: u32) -> bool {
        assert_eq!(handle, 7);
        let p = unsafe { probe(ctx) };
        p.flushed.fetch_add(1, Ordering::Relaxed);
        p.queued.store(0, Ordering::Relaxed);
        true
    }
    #[test]
    fn pcm_uses_host_stream_and_flushes_stale_audio_before_closing() {
        let probe = Box::leak(Box::<Probe>::default());
        let ctx = probe as *const Probe as usize;
        let mut services = crate::tests::registry_services();
        services.streams = unsafe { Streams::new(ctx, open, write_pcm, queued, volume, close) };
        services.audio.ctx = ctx;
        services.audio.stream_flush = flush_pcm;
        let services = Box::leak(Box::new(services));
        let audio = Audio::open(services).unwrap();
        let output = audio.output();
        let samples = [0.25, -0.25];
        unsafe {
            assert_eq!(
                (output.write)(output.context, samples.as_ptr(), samples.len()),
                2
            );
        }
        probe.queued.store(1921, Ordering::Relaxed);
        unsafe {
            assert_eq!(
                (output.write)(output.context, samples.as_ptr(), samples.len()),
                2
            );
        }
        assert_eq!(probe.flushed.load(Ordering::Relaxed), 1);
        unsafe {
            (output.flush)(output.context);
        }
        drop(audio);
        assert_eq!(probe.opened.load(Ordering::Relaxed), 1);
        assert_eq!(probe.written.load(Ordering::Relaxed), 4);
        assert_eq!(probe.flushed.load(Ordering::Relaxed), 2);
        assert_eq!(probe.closed.load(Ordering::Relaxed), 1);
    }
}

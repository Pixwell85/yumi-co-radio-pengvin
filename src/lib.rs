// SPDX-License-Identifier: GPL-3.0-or-later
// Yumi Co. Radio live in the title's radio, from PengVIn's Spotify Radio (Dot).
mod adapter;
mod audio;
mod backend;
mod input;
mod metadata;
mod receiver;
mod runtime;
mod station_label;
mod title;
mod wheel;
use backend::*;
use pengvin_mod::{
    Host, Install,
    session::{AudioV25, HostExt, InputExt, NativesExt, Streams},
};
use runtime::{HostNet, Net, Runtime};
use std::{
    sync::{Arc, Condvar, Mutex, OnceLock, RwLock, atomic::Ordering},
    thread::JoinHandle,
};
// Only process-valid services are copied.
pub struct Services {
    host: Host,
    memory: HostExt,
    natives: NativesExt,
    input: InputExt,
    resolve: unsafe extern "C" fn(*const u8, usize) -> u64,
    invoke: unsafe extern "C" fn(u64, *const u64, usize, *mut u64) -> bool,
    streams: Streams,
    audio: AudioV25,
}
static SERVICES: OnceLock<Services> = OnceLock::new();
static NET: OnceLock<Arc<dyn Net>> = OnceLock::new();
static CONTROLLER: Mutex<Option<Controller>> = Mutex::new(None);
static INPUT: Mutex<Option<input::Input>> = Mutex::new(None);
pub static LIFETIME: RwLock<()> = RwLock::new(());
struct Controller {
    title: title::Title,
    // Stopped before the runtime whose pause it sets.
    monitor: Option<Monitor>,
    runtime: Option<Runtime>,
    stopped: bool,
}
impl Controller {
    fn idle(&self) {
        metadata::set_on_foot(false);
        metadata::publish(None, 0);
        wheel::publish(None, None, 0);
        if let Some(runtime) = &self.runtime {
            runtime.publish(&State::new());
        }
        if let Some(i) = INPUT.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            i.drain(now(), false);
        }
    }
    fn disable(&mut self, s: &Services, message: &str) {
        s.host.log(message);
        self.stopped = true;
        title::HOOK_GATE.store(0, Ordering::Release);
        self.monitor.take();
        self.runtime.take();
        self.title.restore(s);
    }
    fn start(&mut self, s: &'static Services) -> Result<(), String> {
        let audio = audio::Audio::open(s).ok_or("PengVIn audio stream unavailable")?;
        let net = NET.get().ok_or("no network services")?.clone();
        let runtime =
            Runtime::start(net, Arc::new(audio)).map_err(|e| format!("cannot start: {e}"))?;
        self.monitor = Some(
            Monitor::start(s, runtime.pauser())
                .map_err(|e| format!("pause monitor failed: {e}"))?,
        );
        self.runtime = Some(runtime);
        Ok(())
    }
}
struct Monitor {
    stop: Arc<(Mutex<bool>, Condvar)>,
    thread: Option<JoinHandle<()>>,
}
impl Monitor {
    fn start(s: &'static Services, pause: impl Fn(bool) + Send + 'static) -> std::io::Result<Self> {
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let worker = stop.clone();
        let thread = std::thread::Builder::new()
            .name("yumi-pause".into())
            .spawn(move || {
                let (lock, wake) = &*worker;
                let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
                while !*stopped {
                    drop(stopped);
                    // No title calls on this thread: only guarded reads. Unavailable state mutes.
                    pause(s.paused() != Some(false));
                    stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
                    if !*stopped {
                        stopped = wake
                            .wait_timeout(stopped, std::time::Duration::from_millis(20))
                            .unwrap_or_else(|e| e.into_inner())
                            .0;
                    }
                }
            })?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
}
impl Drop for Monitor {
    fn drop(&mut self) {
        let (lock, wake) = &*self.stop;
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
        wake.notify_all();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
/// Checks the title, stages the hooks and readies the callbacks. No audio starts here.
fn activate(s: Services, install: &mut Install) -> Result<(), String> {
    if SERVICES.get().is_some() {
        return Err("Yumi Co. Radio: already loaded".into());
    }
    let title = title::Title::validate(&s).ok_or(
        "Yumi Co. Radio: unsupported title version or missing native; the mod stays off",
    )?;
    if !title.stage(&s, install) {
        return Err("Yumi Co. Radio: hooks refused (is Spotify Radio enabled too?)".into());
    }
    SERVICES
        .set(s)
        .map_err(|_| "Yumi Co. Radio: already loaded".to_owned())?;
    *CONTROLLER.lock().unwrap_or_else(|e| e.into_inner()) = Some(Controller {
        title,
        monitor: None,
        runtime: None,
        stopped: false,
    });
    *INPUT.lock().unwrap_or_else(|e| e.into_inner()) = Some(input::Input::default());
    Ok(())
}
struct Mod {
    held: Mutex<[bool; 256]>,
}
const _: () = assert!(
    size_of::<pengvin_mod::hud::Overlay>() == size_of::<pengvin_sdk::overlay::Overlay>()
);
impl pengvin_sdk::NativeMod for Mod {
    const HAS_OVERLAY: bool = true;
    const HAS_KEY_LISTENER: bool = true;
    const HAS_GAMEPAD_LISTENER: bool = true;

    fn init(host: pengvin_sdk::Host) -> Result<Self, String> {
        let api = host.raw();
        activate(
            unsafe { adapter::services(api) },
            &mut adapter::install(&api.hooks),
        )?;
        let _ = NET.set(Arc::new(HostNet(host)));
        Ok(Self {
            held: Mutex::new([false; 256]),
        })
    }
    fn register(&self, host: pengvin_sdk::Host) -> Result<(), String> {
        let config = host.config();
        // The saved level is read here: the callback only reports later changes.
        match config.register_int(
            "volume_percent",
            "Station volume (%)",
            "Level of Yumi Co. Radio next to the game's radio volume. 100 matches the other stations.",
            100,
            0,
            runtime::LOUDEST.into(),
            10,
            Some(level_changed),
            0,
        ) {
            Some(id) => runtime::set_level(config.get_int(id)),
            None => host.log(
                pengvin_sdk::LogLevel::Error,
                "Yumi Co. Radio: no volume setting; the station plays at 100%",
            ),
        }
        Ok(())
    }
    fn tick(&self, _: u32, _: f64, player: bool) {
        // Keys let go in another window are never reported here.
        if SERVICES.get().is_some_and(|s| !s.input.in_view()) {
            self.held.lock().unwrap_or_else(|e| e.into_inner()).fill(false);
        }
        run_tick(player);
    }
    fn overlay(&self, surface: &pengvin_sdk::overlay::Overlay) {
        // SAFETY: one layout, checked above; the legacy type is this one under its old name.
        wheel::draw(unsafe { &*std::ptr::from_ref(surface).cast() });
    }
    fn on_key(&self, vk: u8, down: bool, _: u16, _: u8) -> bool {
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        held[usize::from(vk)] = down && SERVICES.get().is_some_and(|s| s.input.in_view());
        let list: Vec<u8> = (0..=255).filter(|k| held[usize::from(*k)]).collect();
        keys(&list);
        false
    }
    fn on_gamepad(&self, slot: u32, connected: bool, pad: &mut pengvin_sdk::input::Pad) -> u32 {
        if slot == 0
            && connected
            && let Some(s) = SERVICES.get()
            && let Some(input) = INPUT.lock().unwrap_or_else(|e| e.into_inner()).as_mut()
        {
            input.pad(if s.input.in_view() { pad.buttons } else { 0 });
        }
        0
    }
    fn shutdown(&self) {
        shutdown();
    }
}
pengvin_sdk::declare_mod!(Mod);

unsafe extern "C" fn level_changed(_: usize, _: pengvin_sdk::config::ConfigId, percent: i64) {
    runtime::set_level(percent);
}

fn keys(held: &[u8]) {
    let Some(s) = SERVICES.get() else { return };
    if let Some(input) = INPUT.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        if s.input.in_view() {
            input.keys(held, now());
        } else {
            input.drain(now(), false);
            input.keys(&[], now());
        }
    }
}
fn run_tick(player: bool) {
    let Some(s) = SERVICES.get() else { return };
    let mut guard = CONTROLLER.lock().unwrap_or_else(|e| e.into_inner());
    let Some(c) = guard.as_mut() else { return };
    if c.stopped {
        return;
    }
    if !player || s.natives.script_thread() == 0 {
        c.idle();
        return;
    }
    match c.title.register(s) {
        Ok(false) => {
            c.idle();
            return;
        }
        Err(error) => {
            c.disable(s, &format!("Yumi Co. Radio: {error}"));
            return;
        }
        Ok(true) => {}
    }
    let (commands, power) = INPUT
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_mut()
        .map(|i| {
            (
                i.drain(now(), s.input.in_view() && s.paused() == Some(false)),
                i.power,
            )
        })
        .unwrap_or_default();
    // 6 and 7: the headphones' and the portable radio's chords.
    let shortcut = commands.last().map_or(0, |v| v - 5);
    let state = c
        .title
        .sample(s, shortcut, power)
        .unwrap_or_else(State::new);
    if c.runtime.is_none()
        && state.flags & VALID != 0
        && let Err(why) = c.start(s)
    {
        c.disable(s, &format!("Yumi Co. Radio: {why}"));
        return;
    }
    let Some(runtime) = &c.runtime else { return };
    runtime.publish(&state);
    let info = runtime.info();
    wheel::publish(Some(runtime), Some(&info), state.flags);
    metadata::publish(Some(info), state.flags);
}
fn shutdown() {
    title::HOOK_GATE.store(0, Ordering::Release);
    let _hooks = LIFETIME.write().unwrap_or_else(|e| e.into_inner());
    let controller = CONTROLLER.lock().unwrap_or_else(|e| e.into_inner()).take();
    // A tick already holding CONTROLLER may have enabled the gate while
    // shutdown waited. With the controller removed no tick can re-enable it.
    title::HOOK_GATE.store(0, Ordering::Release);
    *INPUT.lock().unwrap_or_else(|e| e.into_inner()) = None;
    if let Some(mut c) = controller {
        c.monitor.take();
        c.runtime.take();
        if let Some(s) = SERVICES.get() {
            c.title.restore(s);
        }
    }
}
#[cfg(test)]
mod tests;

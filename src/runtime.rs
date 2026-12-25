// SPDX-License-Identifier: GPL-3.0-or-later
// The live stream: ffmpeg decodes it to a pipe, `feed` fills a buffer from the pipe, `mix` plays
// the buffer through the game's receiver, and `describe` follows the station's current track.
use crate::{
    audio::Audio,
    backend::{Info, PAUSED, POWERED, SELECTED, State, VALID, now},
};
use std::{
    collections::VecDeque,
    ffi::c_void,
    fs::File,
    io::{self, Read},
    os::fd::AsRawFd,
    sync::{
        Arc, Condvar, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

pub const STREAM: &str = "https://yumicoradio.net/stream_128";
pub const NOW_PLAYING: &str = "https://yumicoradio.net/api/nowplaying/1";
const AGENT: &str = "YumiCoRadio-PengVIn/0.2";
const RATE: usize = 48_000;
const BLOCK: usize = RATE / 100;
/// Buffered before sound starts, and after a gap.
const PRIME: usize = RATE;
/// Past `MOST` the oldest sound goes, down to `KEEP`: the station stays live.
const MOST: usize = RATE * 12;
const KEEP: usize = RATE * 3;
/// Frames held in the game's own queue.
const AHEAD: usize = BLOCK * 6;
/// How long the stream stays open once nothing listens to it.
const LINGER: Duration = Duration::from_secs(30);
const TRACK_EVERY: Duration = Duration::from_secs(10);
const COVER_MOST: u64 = 4 << 20;
/// The most `setRadioVolume` in shared/SpatialProcessor.h lets through.
pub const LOUDEST: u32 = 300;
/// The player's own level for the station, in percent of the game's radio volume.
static LEVEL: AtomicU32 = AtomicU32::new(100);
pub fn set_level(percent: i64) {
    LEVEL.store(percent.clamp(0, LOUDEST.into()) as u32, Ordering::Relaxed);
}

unsafe extern "C" {
    fn yumi_mixer_create() -> *mut c_void;
    fn yumi_mixer_destroy(mixer: *mut c_void);
    fn yumi_mixer_reset(mixer: *mut c_void);
    fn yumi_mixer_render(
        mixer: *mut c_void,
        state: *const State,
        input: *const i16,
        output: *mut f32,
        frames: u32,
    ) -> i32;
}
struct Mixer(*mut c_void);
impl Drop for Mixer {
    fn drop(&mut self) {
        unsafe { yumi_mixer_destroy(self.0) };
    }
}

/// What the game keeps from a mod's own code: programs and requests with the network.
pub trait Net: Send + Sync + 'static {
    /// A decoder's PCM and errors.
    fn decoder(&self, argv: &[&str]) -> io::Result<(File, File)>;
    /// The body of a 200 answer. Returns early once `stop` is set.
    fn fetch(&self, url: &str, most: u64, stop: &AtomicBool) -> Option<Vec<u8>>;
    fn log(&self, line: &str);
}

pub trait Output: Send + 'static {
    fn queued(&self) -> usize;
    fn write(&self, samples: &[f32]);
    fn flush(&self);
}
impl Output for Arc<Audio> {
    fn queued(&self) -> usize {
        Audio::queued(self)
    }
    fn write(&self, samples: &[f32]) {
        Audio::write(self, samples);
    }
    fn flush(&self) {
        Audio::flush(self);
    }
}

#[derive(Default)]
struct Buffer {
    samples: VecDeque<i16>,
    primed: bool,
}
impl Buffer {
    fn push(&mut self, samples: impl Iterator<Item = i16>) {
        self.samples.extend(samples);
        if self.samples.len() > MOST * 2 {
            self.samples.drain(..self.samples.len() - KEEP * 2);
        }
    }
    fn pop(&mut self, out: &mut [i16]) -> bool {
        if !self.primed && self.samples.len() < PRIME * 2 {
            return false;
        }
        self.primed = self.samples.len() >= out.len();
        if !self.primed {
            return false;
        }
        let taken = out.len();
        for (slot, sample) in out.iter_mut().zip(self.samples.drain(..taken)) {
            *slot = sample;
        }
        true
    }
}

#[derive(Default)]
struct Track {
    title: String,
    artist: String,
    cover: Vec<u8>,
    revision: u64,
}

struct Shared {
    state: Mutex<State>,
    paused: AtomicBool,
    stop: AtomicBool,
    /// Someone listens, or did within `LINGER`.
    wanted: AtomicBool,
    playing: AtomicBool,
    gaps: AtomicU64,
    buffer: Mutex<Buffer>,
    track: Mutex<Track>,
    idle: Mutex<()>,
    wake: Condvar,
}
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}
impl Shared {
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }
    fn wanted(&self) -> bool {
        self.wanted.load(Ordering::Acquire) && !self.stopped()
    }
    fn wait(&self, most: Duration) {
        let guard = lock(&self.idle);
        if !self.stopped() {
            let _ = self.wake.wait_timeout(guard, most);
        }
    }
}

/// Game state no newer than the game's own ticks may be: a stall must not leave sound on.
fn fresh(s: &State, now: u64) -> bool {
    let most = if s.flags & (crate::backend::INTERIOR | crate::backend::HEADPHONES) != 0 {
        2_500_000_000
    } else {
        400_000_000
    };
    s.flags & VALID != 0 && s.timestamp_ns <= now && now - s.timestamp_ns <= most
}
fn finite(s: &State) -> bool {
    [s.source, s.listener, s.camera, s.camera_right]
        .iter()
        .all(|p| p.x.is_finite() && p.y.is_finite() && p.z.is_finite())
        && (0. ..=1.).contains(&s.receiver_volume)
        && (0. ..=1.).contains(&s.radio_volume)
}

pub struct Runtime {
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
}
impl Runtime {
    pub fn start(net: Arc<dyn Net>, output: impl Output) -> io::Result<Self> {
        let shared = Arc::new(Shared {
            state: Mutex::new(State::new()),
            paused: AtomicBool::new(true),
            stop: AtomicBool::new(false),
            wanted: AtomicBool::new(false),
            playing: AtomicBool::new(false),
            gaps: AtomicU64::new(0),
            buffer: Mutex::default(),
            track: Mutex::default(),
            idle: Mutex::new(()),
            wake: Condvar::new(),
        });
        let mut runtime = Self {
            shared: shared.clone(),
            threads: Vec::new(),
        };
        let (s, n) = (shared.clone(), net.clone());
        runtime.spawn("yumi-feed", move || feed(&s, &*n))?;
        let s = shared.clone();
        runtime.spawn("yumi-track", move || describe(&s, &*net))?;
        runtime.spawn("yumi-mix", move || mix(&shared, &output))?;
        Ok(runtime)
    }
    fn spawn(&mut self, name: &str, run: impl FnOnce() + Send + 'static) -> io::Result<()> {
        self.threads
            .push(std::thread::Builder::new().name(name.into()).spawn(run)?);
        Ok(())
    }
    pub fn publish(&self, state: &State) {
        if finite(state) {
            *lock(&self.shared.state) = *state;
        }
    }
    pub fn pauser(&self) -> impl Fn(bool) + Send + 'static {
        let shared = self.shared.clone();
        move |paused| shared.paused.store(paused, Ordering::Release)
    }
    pub fn info(&self) -> Info {
        let mut info = Info::default();
        let track = lock(&self.shared.track);
        copy(&mut info.title, &track.title);
        copy(&mut info.artist, &track.artist);
        info.artwork_revision = track.revision;
        info.underruns = self.shared.gaps.load(Ordering::Relaxed);
        info.playing = u32::from(self.shared.playing.load(Ordering::Relaxed));
        info
    }
    pub fn cover(&self, revision: u64) -> Vec<u8> {
        let track = lock(&self.shared.track);
        if track.revision == revision {
            track.cover.clone()
        } else {
            Vec::new()
        }
    }
}
impl Drop for Runtime {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        drop(lock(&self.shared.idle));
        self.shared.wake.notify_all();
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

fn copy(out: &mut [u8], text: &str) {
    let mut end = text.len().min(out.len() - 1);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    out[..end].copy_from_slice(&text.as_bytes()[..end]);
}

fn mix(shared: &Shared, output: &impl Output) {
    let mixer = Mixer(unsafe { yumi_mixer_create() });
    if mixer.0.is_null() {
        return;
    }
    let mut heard: Option<Instant> = None;
    let mut silent = true;
    let mut pcm = [0i16; BLOCK * 2];
    let mut out = [0f32; BLOCK * 2];
    while !shared.stopped() {
        let mut state = *lock(&shared.state);
        if shared.paused.load(Ordering::Acquire) {
            state.flags |= PAUSED;
        }
        state.radio_volume *= LEVEL.load(Ordering::Relaxed) as f32 / 100.;
        let live = fresh(&state, now()) && state.flags & POWERED != 0;
        if live && state.flags & SELECTED != 0 {
            heard = Some(Instant::now());
        }
        let wanted = heard.is_some_and(|at| at.elapsed() < LINGER);
        if shared.wanted.swap(wanted, Ordering::AcqRel) != wanted {
            shared.wake.notify_all();
        }
        let mut played = false;
        let mut taken = false;
        if live && state.flags & PAUSED == 0 && state.radio_volume > 0. {
            while output.queued() < AHEAD {
                let filled = wanted && {
                    let mut buffer = lock(&shared.buffer);
                    let was = buffer.primed;
                    let filled = buffer.pop(&mut pcm);
                    taken = true;
                    if was && !filled {
                        shared.gaps.fetch_add(1, Ordering::Relaxed);
                    }
                    filled
                };
                shared.playing.store(filled, Ordering::Relaxed);
                let input = if filled { pcm.as_ptr() } else { std::ptr::null() };
                let sound = unsafe {
                    yumi_mixer_render(mixer.0, &state, input, out.as_mut_ptr(), BLOCK as u32)
                } != 0;
                if !sound {
                    break;
                }
                output.write(&out);
                played = true;
            }
            played |= output.queued() >= AHEAD;
        } else if !silent {
            output.flush();
            unsafe { yumi_mixer_reset(mixer.0) };
        }
        silent = !played;
        if played {
            std::thread::sleep(Duration::from_millis(5));
        } else {
            // Unheard, the station goes on: what it plays meanwhile is not kept.
            if wanted && !taken {
                lock(&shared.buffer).pop(&mut pcm);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    output.flush();
}

fn feed(shared: &Shared, net: &dyn Net) {
    let argv = [
        "ffmpeg", "-nostdin", "-hide_banner", "-loglevel", "error", "-user_agent", AGENT,
        "-rw_timeout", "10000000",
        // ffmpeg accepts any certificate unless told otherwise.
        "-tls_verify", "1",
        // Titles come from the station's API; ICY blocks inside the stream would break the MP3 frames.
        "-icy", "0", "-protocol_whitelist", "https,tls,tcp", "-format_whitelist", "mp3",
        "-codec_whitelist", "mp3float,mp3", "-f", "mp3", "-i", STREAM, "-vn", "-f", "s16le", "-ac", "2", "-ar", "48000",
        "pipe:1",
    ];
    let mut backoff = 1;
    while !shared.stopped() {
        if !shared.wanted() {
            shared.wait(Duration::from_millis(500));
            continue;
        }
        let received = match net.decoder(&argv) {
            Ok((output, errors)) => {
                net.log("Yumi Co. Radio: stream opened");
                let received = pump(shared, net, output, errors);
                *lock(&shared.buffer) = Buffer::default();
                received
            }
            Err(e) => {
                net.log(&format!("Yumi Co. Radio: ffmpeg could not start: {e}"));
                0
            }
        };
        if !shared.wanted() {
            net.log("Yumi Co. Radio: stream closed");
            backoff = 1;
            continue;
        }
        if received > PRIME * 4 {
            backoff = 1;
        }
        net.log(&format!(
            "Yumi Co. Radio: stream lost; trying again in {backoff} s"
        ));
        let until = Instant::now() + Duration::from_secs(backoff);
        while shared.wanted() && Instant::now() < until {
            shared.wait(Duration::from_millis(250));
        }
        backoff = (backoff * 2).min(30);
    }
}

/// Bytes read until the stream ends or is no longer wanted. Closing the pipe ends ffmpeg.
fn pump(shared: &Shared, net: &dyn Net, mut output: File, mut errors: File) -> usize {
    let mut chunk = [0u8; 16 * 1024];
    let mut kept: Vec<u8> = Vec::new();
    let mut total = 0;
    let mut quiet = Instant::now();
    let mut listen = errors.as_raw_fd();
    while shared.wanted() && quiet.elapsed() < Duration::from_secs(15) {
        let mut fds = [output.as_raw_fd(), listen].map(|fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        });
        // SAFETY: two live descriptors (or -1, which poll skips).
        if unsafe { libc::poll(fds.as_mut_ptr(), 2, 200) } <= 0 {
            continue;
        }
        if fds[1].revents != 0 {
            match errors.read(&mut chunk) {
                Ok(n) if n > 0 => {
                    let text = String::from_utf8_lossy(&chunk[..n.min(400)]).into_owned();
                    net.log(&format!("Yumi Co. Radio: ffmpeg: {}", text.trim()));
                }
                _ => listen = -1,
            }
        }
        if fds[0].revents == 0 {
            continue;
        }
        let n = match output.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        quiet = Instant::now();
        total += n;
        kept.extend_from_slice(&chunk[..n]);
        // Whole stereo frames only.
        let whole = kept.len() - kept.len() % 4;
        lock(&shared.buffer).push(
            kept[..whole]
                .chunks_exact(2)
                .map(|b| i16::from_le_bytes([b[0], b[1]])),
        );
        kept.drain(..whole);
    }
    total
}

/// `~` starts the game's own text markup, and control characters have no place in one line.
fn clean(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control())
        .map(|c| if c == '~' { '-' } else { c })
        .collect::<String>()
        .trim()
        .to_owned()
}
fn parse(body: &[u8]) -> Option<(String, String, String)> {
    let json: serde_json::Value = serde_json::from_slice(body).ok()?;
    let song = json.get("now_playing")?.get("song")?;
    let field = |name: &str| song.get(name).and_then(|v| v.as_str()).unwrap_or("");
    Some((
        clean(field("title")),
        clean(field("artist")),
        field("art").to_owned(),
    ))
}
fn image(b: &[u8]) -> bool {
    b.starts_with(b"\x89PNG\r\n\x1a\n")
        || b.starts_with(&[0xff, 0xd8, 0xff])
        || (b.starts_with(b"RIFF") && b.get(8..12) == Some(b"WEBP"))
}
/// Downloads tried for one track's cover before it goes without.
const COVER_TRIES: u32 = 3;
#[derive(Default)]
struct Follower {
    last: Option<(String, String, String)>,
    tries: u32,
}
impl Follower {
    fn step(&mut self, track: &Mutex<Track>, net: &dyn Net, stop: &AtomicBool) {
        let Some(now) = net.fetch(NOW_PLAYING, 1 << 20, stop).and_then(|b| parse(&b)) else {
            return;
        };
        if self.last.as_ref() != Some(&now) {
            let mut t = lock(track);
            t.title = now.0.clone();
            t.artist = now.1.clone();
            t.cover.clear();
            t.revision += 1;
            self.tries = if now.2.starts_with("https://yumicoradio.net/") { COVER_TRIES } else { 0 };
            self.last = Some(now.clone());
        }
        if self.tries == 0 {
            return;
        }
        self.tries -= 1;
        if let Some(bytes) = net.fetch(&now.2, COVER_MOST, stop)
            && image(&bytes)
        {
            let mut t = lock(track);
            t.cover = bytes;
            t.revision += 1;
            self.tries = 0;
        }
    }
}
fn describe(shared: &Shared, net: &dyn Net) {
    let mut follower = Follower::default();
    while !shared.stopped() {
        if !shared.wanted() {
            shared.wait(Duration::from_millis(500));
            continue;
        }
        follower.step(&shared.track, net, &shared.stop);
        let until = Instant::now() + TRACK_EVERY;
        while shared.wanted() && Instant::now() < until {
            shared.wait(Duration::from_millis(500));
        }
    }
}

/// The game host's network, for a mod whose `mod.toml` says `network = true`.
pub struct HostNet(pub pengvin_sdk::Host);
type Answer = (Mutex<Option<Option<Vec<u8>>>>, Condvar);
unsafe extern "C" fn answered(user: usize, _: i64, answer: *const pengvin_sdk::net::HttpAnswer) {
    // SAFETY: `fetch` cancels, which waits for this call, before it lets go of the slot.
    let (slot, wake) = unsafe { &*(user as *const Answer) };
    let a = unsafe { &*answer };
    let whole = a.error == 0
        && a.status == 200
        && a.flags & pengvin_sdk::net::HTTP_TRUNCATED == 0
        && !a.body.is_null();
    *lock(slot) = Some(
        whole.then(|| unsafe { std::slice::from_raw_parts(a.body, a.len as usize) }.to_vec()),
    );
    wake.notify_all();
}
impl Net for HostNet {
    fn decoder(&self, argv: &[&str]) -> io::Result<(File, File)> {
        let started = self.0.programs().start(argv, None, 0, true)?;
        Ok((started.output, started.errors))
    }
    fn fetch(&self, url: &str, most: u64, stop: &AtomicBool) -> Option<Vec<u8>> {
        let http = self.0.raw().http;
        let answer: Box<Answer> = Box::default();
        let headers = format!("User-Agent: {AGENT}\r\n");
        let request = pengvin_sdk::net::HttpGet {
            size: size_of::<pengvin_sdk::net::HttpGet>() as u32,
            timeout_ms: 10_000,
            connect_timeout_ms: 5_000,
            reserved: 0,
            url: url.into(),
            headers: headers.as_str().into(),
            body_cap: most,
            done: Some(answered),
            user: std::ptr::from_ref(&*answer) as usize,
        };
        // SAFETY: the host copies the request; `answer` outlives the cancel below.
        let handle = unsafe { (http.get)(http.ctx, &request) };
        if handle <= 0 {
            return None;
        }
        let until = Instant::now() + Duration::from_secs(12);
        let mut slot = lock(&answer.0);
        while slot.is_none() && !stop.load(Ordering::Acquire) && Instant::now() < until {
            slot = answer
                .1
                .wait_timeout(slot, Duration::from_millis(100))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        drop(slot);
        unsafe { (http.cancel)(http.ctx, handle) };
        lock(&answer.0).take().flatten()
    }
    fn log(&self, line: &str) {
        self.0.log(pengvin_sdk::LogLevel::Info, line);
    }
}

#[cfg(test)]
#[path = "runtime_tests.rs"]
mod tests;

use super::*;
use crate::backend::{HEADPHONES, INTERIOR};
use std::process::{Command, Stdio};

#[derive(Clone, Default)]
struct Speaker(Arc<Mutex<(Vec<f32>, Option<Instant>, usize)>>);
impl Output for Speaker {
    // Plays in real time, as the game's stream does.
    fn queued(&self) -> usize {
        let s = lock(&self.0);
        let played = s
            .1
            .map_or(0, |at| (at.elapsed().as_secs_f64() * RATE as f64) as usize);
        s.2.saturating_sub(played)
    }
    fn write(&self, samples: &[f32]) {
        let queued = self.queued();
        let mut s = lock(&self.0);
        s.0.extend_from_slice(samples);
        s.1 = Some(Instant::now());
        s.2 = queued + samples.len() / 2;
    }
    fn flush(&self) {
        lock(&self.0).2 = 0;
    }
}
/// The machine's own network, with a tone or the station as the stream.
struct Direct {
    live: bool,
}
impl Net for Direct {
    fn decoder(&self, argv: &[&str]) -> io::Result<(File, File)> {
        let tone = [
            "ffmpeg", "-nostdin", "-loglevel", "error", "-re", "-f", "lavfi", "-i",
            "sine=frequency=440:sample_rate=48000", "-f", "s16le", "-ac", "2", "pipe:1",
        ];
        let argv = if self.live { argv } else { &tone[..] };
        let mut child = Command::new(argv[0])
            .args(&argv[1..])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let out = std::os::fd::OwnedFd::from(child.stdout.take().unwrap());
        let err = std::os::fd::OwnedFd::from(child.stderr.take().unwrap());
        std::thread::spawn(move || child.wait());
        Ok((out.into(), err.into()))
    }
    fn fetch(&self, url: &str, _: u64, _: &AtomicBool) -> Option<Vec<u8>> {
        if !self.live {
            return (url == NOW_PLAYING).then(|| {
                br#"{"now_playing":{"song":{"title":"~r~Love","artist":"\u5927","art":"file:///etc/passwd"}}}"#
                    .to_vec()
            });
        }
        let out = Command::new("curl").args(["-sfL", "-m10", url]).output().ok()?;
        out.status.success().then_some(out.stdout)
    }
    fn log(&self, line: &str) {
        println!("{line}");
    }
}
fn listening(flags: u32) -> State {
    State {
        flags: VALID | flags,
        ..State::new()
    }
}
fn hold(runtime: &Runtime, flags: u32, seconds: f64) {
    let until = Instant::now() + Duration::from_secs_f64(seconds);
    while Instant::now() < until {
        runtime.publish(&listening(flags));
        std::thread::sleep(Duration::from_millis(16));
    }
}
fn rms(s: &[f32]) -> f32 {
    (s.iter().map(|v| v * v).sum::<f32>() / s.len().max(1) as f32).sqrt()
}
const ON: u32 = SELECTED | POWERED | INTERIOR;

#[test]
fn plays_only_while_tuned_and_follows_pause() {
    let speaker = Speaker::default();
    let runtime = Runtime::start(Arc::new(Direct { live: false }), speaker.clone()).unwrap();
    runtime.pauser()(false);
    hold(&runtime, POWERED | INTERIOR, 0.5);
    assert!(lock(&speaker.0).0.is_empty(), "another station is on");
    hold(&runtime, ON, 3.);
    let heard = std::mem::take(&mut lock(&speaker.0).0);
    let tail = &heard[heard.len() - RATE / 2..];
    assert!((0.02..0.1).contains(&rms(tail)), "level {}", rms(tail));
    assert_eq!(runtime.info().underruns, 0);
    assert!(runtime.info().title.starts_with(b"-r-Love\0"));
    assert_eq!(runtime.info().artwork_revision, 1, "a file path is no cover");
    let normal = rms(tail);
    set_level(300);
    hold(&runtime, ON, 1.5);
    let heard = std::mem::take(&mut lock(&speaker.0).0);
    let ratio = rms(&heard[heard.len() - RATE / 2..]) / normal;
    assert!((2.7..3.3).contains(&ratio), "300% is {ratio} times 100%");
    set_level(0);
    hold(&runtime, ON, 0.2);
    lock(&speaker.0).0.clear();
    hold(&runtime, ON, 0.3);
    assert!(lock(&speaker.0).0.is_empty(), "0% is silent");
    set_level(100);
    runtime.pauser()(true);
    hold(&runtime, ON, 0.2);
    lock(&speaker.0).0.clear();
    hold(&runtime, ON, 0.5);
    assert!(lock(&speaker.0).0.is_empty(), "paused");
    runtime.pauser()(false);
    hold(&runtime, SELECTED | POWERED | HEADPHONES, 0.5);
    assert!(rms(&lock(&speaker.0).0) > 0.01, "resumes at once");
    let at = Instant::now();
    drop(runtime);
    assert!(at.elapsed() < Duration::from_secs(1));
}

#[test]
fn buffer_primes_drops_the_oldest_and_primes_again_after_a_gap() {
    let mut b = Buffer::default();
    let mut out = [0i16; BLOCK * 2];
    b.push(std::iter::repeat_n(1, PRIME * 2 - 2));
    assert!(!b.pop(&mut out));
    b.push([1, 1].into_iter());
    assert!(b.pop(&mut out));
    b.push((0..MOST * 2).map(|i| if i >= (MOST - KEEP) * 2 { 2 } else { 1 }));
    assert_eq!(b.samples.len(), KEEP * 2);
    assert!(b.pop(&mut out) && out.iter().all(|v| *v == 2));
    while b.pop(&mut out) {}
    b.push(std::iter::repeat_n(3, BLOCK * 4));
    assert!(!b.pop(&mut out));
}

#[test]
#[ignore = "network: plays the real station for 12 s"]
fn the_station_itself() {
    let speaker = Speaker::default();
    let runtime = Runtime::start(Arc::new(Direct { live: true }), speaker.clone()).unwrap();
    runtime.pauser()(false);
    hold(&runtime, ON, 12.);
    let info = runtime.info();
    let heard = lock(&speaker.0).0.clone();
    let text = |b: &[u8]| String::from_utf8_lossy(b).trim_end_matches('\0').to_owned();
    println!(
        "{} - {}; cover {} bytes; {:.1} s written, level {:.3}, gaps {}",
        text(&info.artist), text(&info.title), runtime.cover(info.artwork_revision).len(),
        heard.len() as f32 / 2. / RATE as f32, rms(&heard[heard.len() / 2..]), info.underruns,
    );
    assert!(rms(&heard[heard.len() / 2..]) > 0.005);
    assert!(info.title[0] != 0 && !runtime.cover(info.artwork_revision).is_empty());
    assert_eq!(info.underruns, 0);
}

/// Refuses the first `fail` cover downloads.
struct Flaky {
    fail: usize,
    covers: std::sync::atomic::AtomicUsize,
}
impl Net for Flaky {
    fn decoder(&self, _: &[&str]) -> io::Result<(File, File)> {
        Err(io::ErrorKind::Unsupported.into())
    }
    fn fetch(&self, url: &str, _: u64, _: &AtomicBool) -> Option<Vec<u8>> {
        if url == NOW_PLAYING {
            return Some(
                br#"{"now_playing":{"song":{"title":"a","artist":"b","art":"https://yumicoradio.net/c.jpg"}}}"#
                    .to_vec(),
            );
        }
        (self.covers.fetch_add(1, Ordering::Relaxed) >= self.fail).then(|| vec![0xff, 0xd8, 0xff])
    }
    fn log(&self, _: &str) {}
}
#[test]
fn a_failed_cover_is_tried_again_a_few_times_only() {
    for (fail, asked, revision) in [(0, 1, 2), (1, 2, 2), (9, COVER_TRIES as usize, 1)] {
        let net = Flaky { fail, covers: Default::default() };
        let (track, mut follower) = (Mutex::<Track>::default(), Follower::default());
        for _ in 0..6 {
            follower.step(&track, &net, &AtomicBool::new(false));
        }
        assert_eq!(net.covers.load(Ordering::Relaxed), asked);
        assert_eq!(lock(&track).revision, revision);
        assert_eq!(lock(&track).cover.is_empty(), revision == 1);
    }
}

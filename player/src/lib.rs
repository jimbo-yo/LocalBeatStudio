//! LocalBeat Studio's music player engine (no UI): plays a queue of files, FLAC
//! first but also MP3, AAC/ALAC (.m4a), Ogg Vorbis, WAV and AIFF, without
//! gaps between songs, with seeking, pause and volume.
//!
//! ```no_run
//! let p = localbeat_player::Player::new();
//! p.load(vec!["song.flac".into()], 0);
//! let s = p.status(); // state, position, format...
//! ```

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Sender, channel};
use std::sync::Arc;
use std::thread::JoinHandle;

mod decode;
mod engine;
mod output;
mod render;
mod resample;
pub mod visual;

pub use decode::Format;
use engine::{Cmd, Common, Engine};
use output::{Backend, CpalBackend};
use render::Shared;

/// A continuous real-time stereo PCM audio source (e.g., background music generator).
pub trait LiveSource: Send + 'static {
    fn sample_rate(&self) -> u32;
    /// Fills `out` with interleaved stereo `f32` samples (`out.len()` is even).
    /// Returns `false` when the stream has ended.
    fn render(&mut self, out: &mut [f32]) -> bool;
    /// Short title shown in the player bar and desktop media controls.
    fn label(&self) -> String;
    /// Optional live subtitle (e.g. `"Calm · D minor · 82 BPM"`).
    fn subtitle(&self) -> String {
        String::new()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum State {
    #[default]
    Stopped,
    Playing,
    Paused,
}

/// What follows the end of a song.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Repeat {
    /// The next song; stop after the last.
    #[default]
    Off,
    /// The next song; after the last, the first again.
    All,
    /// The same song again.
    One,
}

/// A snapshot for the UI.
#[derive(Debug, Clone, Default)]
pub struct Status {
    pub state: State,
    /// The song being heard (index into the queue).
    pub index: Option<usize>,
    pub path: Option<PathBuf>,
    /// Seconds into the song.
    pub position: f64,
    pub duration: Option<f64>,
    pub format: Option<Format>,
    pub queue_len: usize,
    pub volume: f32,
    /// The last problem (a song that wouldn't play, no sound device).
    pub error: Option<String>,
    /// Active continuous live stream metadata `(title, subtitle)`.
    pub live: Option<(String, String)>,
}

pub struct Player {
    tx: Sender<Cmd>,
    shared: Arc<Shared>,
    common: Arc<Common>,
    thread: Option<JoinHandle<()>>,
}

impl Default for Player {
    fn default() -> Self {
        Self::new()
    }
}

impl Player {
    /// A player on the system's default sound output.
    pub fn new() -> Self {
        Self::with_backend(Box::new(CpalBackend))
    }

    fn with_backend(backend: Box<dyn Backend>) -> Self {
        let (tx, rx) = channel();
        let shared = Shared::new();
        let common = Arc::new(Common::default());
        let (sh, co) = (shared.clone(), common.clone());
        // Built on its own thread: the output stream it opens stays there.
        let thread = std::thread::Builder::new()
            .name("player".into())
            .spawn(move || Engine::new(backend, sh, co).run(rx))
            .expect("player thread");
        Player { tx, shared, common, thread: Some(thread) }
    }

    fn send(&self, c: Cmd) {
        let _ = self.tx.send(c);
    }

    /// Replaces the queue and plays from `start`.
    pub fn load(&self, queue: Vec<PathBuf>, start: usize) {
        self.send(Cmd::Load(queue, start));
    }
    /// Starts playing a continuous live audio stream without disturbing the saved queue.
    pub fn play_live(&self, source: Box<dyn LiveSource>) {
        self.send(Cmd::PlayLive(source));
    }
    /// Sets the queue with song `index` at `at` seconds ready to play
    /// (paused, nothing opened): Play starts there. For restoring a session.
    pub fn cue(&self, queue: Vec<PathBuf>, index: usize, at: f64) {
        self.send(Cmd::Cue(queue, index, at));
    }
    /// Adds songs to the end of the queue.
    pub fn append(&self, songs: Vec<PathBuf>) {
        self.send(Cmd::Append(songs));
    }
    /// Puts songs right after the current one.
    pub fn insert_next(&self, songs: Vec<PathBuf>) {
        self.send(Cmd::InsertNext(songs));
    }
    /// Plays song `i` of the queue.
    pub fn jump(&self, i: usize) {
        self.send(Cmd::Jump(i));
    }
    pub fn play(&self) {
        self.send(Cmd::Play);
    }
    pub fn pause(&self) {
        self.send(Cmd::Pause);
    }
    pub fn toggle(&self) {
        self.send(Cmd::Toggle);
    }
    pub fn stop(&self) {
        self.send(Cmd::Stop);
    }
    pub fn next(&self) {
        self.send(Cmd::Next);
    }
    /// Back to the start of the song, or the previous song if within 3 s.
    pub fn prev(&self) {
        self.send(Cmd::Prev);
    }
    pub fn seek(&self, secs: f64) {
        self.send(Cmd::Seek(secs));
    }
    /// Off, the whole queue again, or the same song again.
    pub fn set_repeat(&self, r: Repeat) {
        self.send(Cmd::Repeat(r));
    }
    /// The queue becomes the songs at these positions, in this order (left
    /// out = taken out): reorder, remove, shuffle what's left. The song
    /// heard carries on; if it was taken out, what followed it plays.
    pub fn rearrange(&self, order: Vec<usize>) {
        self.send(Cmd::Rearrange(order));
    }
    /// 0..1, applied as is (the UI picks the curve).
    pub fn set_volume(&self, v: f32) {
        self.shared.volume.store(v.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    /// The newest `out.len()` frames sent to the sound card (mono, before
    /// the volume), for a visualiser. Returns the frames played so far
    /// (unchanged since the last call = nothing new, e.g. paused) and the
    /// output rate.
    pub fn scope(&self, out: &mut [f32]) -> (u64, u32) {
        self.shared.scope.read_mono(out)
    }

    pub fn volume(&self) -> f32 {
        f32::from_bits(self.shared.volume.load(Ordering::Relaxed))
    }

    pub fn queue(&self) -> Vec<PathBuf> {
        self.common.info.lock().unwrap().queue.clone()
    }

    pub fn status(&self) -> Status {
        let info = self.common.info.lock().unwrap().clone();
        let volume = f32::from_bits(self.shared.volume.load(Ordering::Relaxed));
        let mut s = Status {
            state: info.state,
            queue_len: info.queue.len(),
            volume,
            error: info.error,
            live: info.live.clone(),
            ..Default::default()
        };
        if info.live.is_some() {
            if info.state != State::Stopped {
                s.format = info.live_format;
            }
            return s;
        }
        if info.state != State::Playing {
            s.index = info.stopped_index.filter(|&i| i < info.queue.len());
            s.position = info.resume_at;
        } else {
            let segs = self.common.segments.lock().unwrap();
            let c = self.shared.consumed.load(Ordering::Acquire);
            if let Some(seg) = segs.iter().rev().find(|x| x.start <= c).or(segs.front()) {
                let pos = seg.base + c.saturating_sub(seg.start) as f64 / seg.rate as f64;
                s.index = Some(seg.index);
                s.position = seg.duration.map_or(pos, |d| pos.min(d));
                s.duration = seg.duration;
                s.format = Some(seg.format.clone());
            }
        }
        s.path = s.index.and_then(|i| info.queue.get(i).cloned());
        s
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.send(Cmd::Quit);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::tests::{tmp, write_wav};
    use crate::output::fake::FakeBackend;
    use std::time::{Duration, Instant};

    fn wait(p: &Player, what: &str, f: impl Fn(&Status) -> bool) -> Status {
        let t = Instant::now();
        loop {
            let s = p.status();
            if f(&s) {
                return s;
            }
            assert!(t.elapsed() < Duration::from_secs(10), "timed out waiting for {what}: {s:?}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Sample values (as 16-bit integers) of what was played, left channel.
    fn left(played: &[f32]) -> Vec<i32> {
        played.chunks(2).map(|f| (f[0] * 32768.0).round() as i32).collect()
    }

    #[test]
    fn plays_a_queue_without_gaps() {
        let (a, b) = (tmp("gap-a.wav"), tmp("gap-b.wav"));
        write_wav(&a, 8000, 2, 3000, |n| (n + 1) as i16);
        write_wav(&b, 8000, 2, 2000, |n| -((n + 1) as i16));
        let fake = FakeBackend::default();
        let p = Player::with_backend(Box::new(fake.clone()));
        p.load(vec![a.clone(), b.clone()], 0);
        wait(&p, "playing", |s| s.state == State::Playing);
        let s = wait(&p, "second song", |s| s.index == Some(1));
        assert_eq!(s.path.as_deref(), Some(b.as_path()));
        wait(&p, "the end", |s| s.state == State::Stopped);
        let got = left(&fake.played.lock().unwrap());
        let want: Vec<i32> = (1..=3000).chain((1..=2000).map(|n: i32| -n)).collect();
        assert_eq!(got, want, "every frame of both songs, back to back");
        assert_eq!(fake.opened.lock().unwrap().len(), 1, "one stream for both");
    }

    #[test]
    fn rearranging_keeps_the_song_heard_and_plays_the_new_order() {
        let paths: Vec<_> = (0..4).map(|k| tmp(&format!("re-{k}.wav"))).collect();
        for (k, p) in paths.iter().enumerate() {
            // Song k is k+1 seconds long at value 1000*(k+1).
            write_wav(p, 8000, 2, 8000 * (k + 1), move |_| 1000 * (k as i16 + 1));
        }
        let fake = FakeBackend::default();
        let p = Player::with_backend(Box::new(fake.clone()));
        p.load(paths.clone(), 0);
        wait(&p, "playing", |s| s.state == State::Playing && s.position > 0.0);
        // Take song 1 out and swap 2 and 3: the queue is 0, 3, 2.
        p.rearrange(vec![0, 3, 2]);
        let s = wait(&p, "the new queue", |_| p.queue() == vec![paths[0].clone(), paths[3].clone(), paths[2].clone()]);
        assert_eq!(s.index, Some(0), "still on the first song");
        wait(&p, "the end", |s| s.state == State::Stopped);
        let mut heard: Vec<i32> = left(&fake.played.lock().unwrap());
        heard.dedup();
        assert_eq!(heard, vec![1000, 4000, 3000], "song 1 was skipped, 3 came before 2");
    }

    #[test]
    fn repeat_one_plays_the_song_again() {
        let a = tmp("one-a.wav");
        let b = tmp("one-b.wav");
        write_wav(&a, 8000, 2, 400, |_| 10);
        write_wav(&b, 8000, 2, 400, |_| 20);
        let fake = FakeBackend::default();
        let p = Player::with_backend(Box::new(fake.clone()));
        p.set_repeat(Repeat::One);
        p.load(vec![a, b], 0);
        let t = Instant::now();
        while fake.played.lock().unwrap().len() < 2 * 1200 && t.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(2));
        }
        p.stop();
        let got = left(&fake.played.lock().unwrap());
        assert!(got.len() >= 1200 && got[..1200].iter().all(|&v| v == 10), "three times song a, never b");
    }

    #[test]
    fn seek_and_position() {
        let a = tmp("seek-a.wav");
        write_wav(&a, 8000, 2, 80_000, |n| (n % 20_000) as i16);
        let fake = FakeBackend::default();
        let p = Player::with_backend(Box::new(fake.clone()));
        p.load(vec![a], 0);
        wait(&p, "playing", |s| s.state == State::Playing && s.position > 0.0);
        p.pause();
        wait(&p, "paused", |s| s.state == State::Paused);
        fake.played.lock().unwrap().clear();
        p.seek(5.0);
        p.play();
        // Playing, not just paused at the seek target (status reports that
        // too, before the engine has taken the Play).
        let s = wait(&p, "position after seek", |s| s.state == State::Playing && s.position >= 5.0);
        assert!(s.position < 6.0, "{}", s.position);
        assert_eq!(s.duration, Some(10.0));
        // The first frame heard after the seek is frame 40000 (= 0 here).
        let t = Instant::now();
        while fake.played.lock().unwrap().is_empty() && t.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(left(&fake.played.lock().unwrap())[..3], [0, 1, 2]);
    }

    #[test]
    fn bad_files_are_skipped_and_reported() {
        let (bad, good) = (tmp("bad.flac"), tmp("good.wav"));
        std::fs::write(&bad, b"not audio").unwrap();
        write_wav(&good, 8000, 2, 400, |n| n as i16);
        let fake = FakeBackend::default();
        let p = Player::with_backend(Box::new(fake.clone()));
        p.load(vec![bad, good], 0);
        let s = wait(&p, "the good one", |s| s.index == Some(1));
        assert!(s.error.unwrap().contains("bad.flac"));
        wait(&p, "the end", |s| s.state == State::Stopped);
    }

    #[test]
    fn another_rate_reopens_after_the_first_song() {
        let (a, b) = (tmp("rate-a.wav"), tmp("rate-b.wav"));
        write_wav(&a, 8000, 2, 800, |_| 100);
        write_wav(&b, 16000, 2, 1600, |_| 200);
        let fake = FakeBackend::default();
        let p = Player::with_backend(Box::new(fake.clone()));
        p.load(vec![a, b], 0);
        wait(&p, "playing", |s| s.state == State::Playing);
        wait(&p, "the end", |s| s.state == State::Stopped);
        assert_eq!(*fake.opened.lock().unwrap(), vec![8000, 16000]);
        let got = left(&fake.played.lock().unwrap());
        assert_eq!(got.len(), 2400);
        assert!(got[..800].iter().all(|&v| v == 100) && got[800..].iter().all(|&v| v == 200));
    }

    #[test]
    fn resamples_when_the_device_cant_follow() {
        let a = tmp("rs-a.wav");
        write_wav(&a, 8000, 2, 8000, |_| 1000);
        let fake = FakeBackend { only_rate: Some(16000), ..Default::default() };
        let p = Player::with_backend(Box::new(fake.clone()));
        p.load(vec![a], 0);
        wait(&p, "playing", |s| s.state == State::Playing);
        wait(&p, "the end", |s| s.state == State::Stopped);
        let n = fake.played.lock().unwrap().len() / 2;
        assert!((n as i64 - 16000).abs() <= 2, "{n}");
    }

    #[test]
    fn pause_releases_the_device_and_resumes_on_the_same_frame() {
        let a = tmp("pause-a.wav");
        write_wav(&a, 8000, 2, 80_000, |n| (n % 30_000) as i16);
        let fake = FakeBackend::default();
        let p = Player::with_backend(Box::new(fake.clone()));
        p.load(vec![a], 0);
        wait(&p, "playing", |s| s.state == State::Playing && s.position > 0.05);
        p.pause();
        let s = wait(&p, "paused", |s| s.state == State::Paused);
        assert_eq!(s.index, Some(0));
        let heard = left(&fake.played.lock().unwrap());
        let last = *heard.last().unwrap();
        assert!((s.position * 8000.0).round() as i32 == heard.len() as i32, "position {} vs {} frames heard", s.position, heard.len());
        fake.played.lock().unwrap().clear();
        p.play();
        wait(&p, "playing again", |s| s.state == State::Playing);
        let t = Instant::now();
        while fake.played.lock().unwrap().is_empty() && t.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(left(&fake.played.lock().unwrap())[0], last + 1, "carries on where it stopped");
        assert_eq!(fake.opened.lock().unwrap().len(), 2, "the device was released and reopened");
    }

    #[test]
    fn repeat_wraps_to_the_top() {
        let (a, b) = (tmp("rep-a.wav"), tmp("rep-b.wav"));
        write_wav(&a, 8000, 2, 400, |_| 5);
        write_wav(&b, 8000, 2, 400, |_| 6);
        let fake = FakeBackend::default();
        let p = Player::with_backend(Box::new(fake.clone()));
        p.set_repeat(Repeat::All);
        p.load(vec![a, b], 0);
        let t = Instant::now();
        while fake.played.lock().unwrap().len() < 2 * 2000 && t.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(2));
        }
        let got = left(&fake.played.lock().unwrap());
        assert!(got.len() >= 2000, "kept playing: {}", got.len());
        assert_eq!(&got[..1600], &[vec![5; 400], vec![6; 400], vec![5; 400], vec![6; 400]].concat()[..]);
        assert_eq!(p.status().state, State::Playing);
        p.set_repeat(Repeat::Off);
    }

    #[test]
    fn cue_waits_then_plays_from_the_spot() {
        let a = tmp("cue-a.wav");
        let b = tmp("cue-b.wav");
        write_wav(&a, 8000, 2, 8000, |_| 1);
        write_wav(&b, 8000, 2, 80_000, |n| (n % 20_000) as i16);
        let fake = FakeBackend::default();
        let p = Player::with_backend(Box::new(fake.clone()));
        p.cue(vec![a, b.clone()], 1, 2.0);
        let s = wait(&p, "cued", |s| s.index == Some(1));
        assert_eq!(s.state, State::Stopped);
        assert_eq!(s.position, 2.0);
        assert!(fake.opened.lock().unwrap().is_empty(), "no sound device until Play");
        p.play();
        wait(&p, "playing b", |s| s.state == State::Playing && s.index == Some(1));
        let t = Instant::now();
        while fake.played.lock().unwrap().is_empty() && t.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(left(&fake.played.lock().unwrap())[0], 16000);
    }

    #[test]
    fn next_prev_and_insert_next() {
        let (a, b, c) = (tmp("n-a.wav"), tmp("n-b.wav"), tmp("n-c.wav"));
        for f in [&a, &b, &c] {
            write_wav(f, 8000, 2, 80_000, |_| 1);
        }
        let p = Player::with_backend(Box::new(FakeBackend::default()));
        p.load(vec![a.clone(), b.clone()], 0);
        wait(&p, "a", |s| s.index == Some(0) && s.state == State::Playing);
        p.insert_next(vec![c.clone()]);
        p.next();
        let s = wait(&p, "c next", |s| s.index == Some(1));
        assert_eq!(s.path.as_deref(), Some(c.as_path()));
        assert_eq!(p.queue(), vec![a, c, b]);
        p.prev();
        wait(&p, "back to a", |s| s.index == Some(0));
        p.stop();
        let s = wait(&p, "stopped", |s| s.state == State::Stopped);
        assert_eq!(s.index, Some(0));
    }

    #[test]
    fn plays_live_stream_and_preserves_queue() {
        struct RampLive {
            next: i32,
        }
        impl LiveSource for RampLive {
            fn sample_rate(&self) -> u32 {
                8000
            }
            fn render(&mut self, out: &mut [f32]) -> bool {
                for frame in out.chunks_exact_mut(2) {
                    let v = (self.next as f32) / 32768.0;
                    frame[0] = v;
                    frame[1] = v;
                    self.next += 1;
                }
                true
            }
            fn label(&self) -> String {
                "Background · Classical".into()
            }
            fn subtitle(&self) -> String {
                "Calm · D minor · 80 BPM".into()
            }
        }

        let a = tmp("live-q-a.wav");
        let b = tmp("live-q-b.wav");
        write_wav(&a, 8000, 2, 8000, |_| 111);
        write_wav(&b, 8000, 2, 8000, |_| 222);

        let fake = FakeBackend::default();
        let p = Player::with_backend(Box::new(fake.clone()));
        p.cue(vec![a.clone(), b.clone()], 1, 0.5);
        wait(&p, "cued", |s| s.index == Some(1));

        p.play_live(Box::new(RampLive { next: 1 }));
        let s = wait(&p, "live playing", |s| s.state == State::Playing && s.live.is_some());
        assert_eq!(s.live.as_ref().map(|x| x.0.as_str()), Some("Background · Classical"));
        assert_eq!(s.index, None);
        assert_eq!(s.duration, None);

        let t = Instant::now();
        while fake.played.lock().unwrap().len() < 200 && t.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(left(&fake.played.lock().unwrap())[..4], [1, 2, 3, 4]);

        p.pause();
        let s = wait(&p, "live paused", |s| s.state == State::Paused);
        assert!(s.live.is_some());
        let opens_before_resume = fake.opened.lock().unwrap().len();
        fake.played.lock().unwrap().clear();

        p.play();
        wait(&p, "live resumed", |s| s.state == State::Playing && s.live.is_some());
        let t = Instant::now();
        while fake.played.lock().unwrap().is_empty() && t.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(fake.opened.lock().unwrap().len(), opens_before_resume + 1);

        p.stop();
        let s = wait(&p, "live stopped", |s| s.state == State::Stopped);
        assert_eq!(s.live, None);
        assert_eq!(p.queue(), vec![a, b]);
        assert_eq!(s.index, Some(1), "cued library index preserved");
        assert!((s.position - 0.5).abs() < 1e-6, "cued library position preserved");
    }
}

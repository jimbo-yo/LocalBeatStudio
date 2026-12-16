//! The engine thread: owns the queue, the decoder and the output stream,
//! keeps the ring buffer topped up, and moves from song to song without a
//! gap (when the next song has the same sample rate; otherwise the output
//! is reopened at the new rate once the last song has finished playing).
//!
//! The playback clock is the callback's `consumed` frame counter; each song
//! (or seek) starts a [`Segment`] at the frame count where its audio begins
//! in the stream, so the position is exact even with ~0.75 s buffered.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::decode::{Format, Source};
use crate::output::Backend;
use crate::render::{Renderer, Shared};
use crate::resample::Linear;
use crate::{LiveSource, Repeat, State};

pub enum Cmd {
    Load(Vec<PathBuf>, usize),
    PlayLive(Box<dyn LiveSource>),
    /// Set the queue and the song/position to start from, without playing.
    Cue(Vec<PathBuf>, usize, f64),
    Append(Vec<PathBuf>),
    InsertNext(Vec<PathBuf>),
    Jump(usize),
    Play,
    Pause,
    Toggle,
    Stop,
    Next,
    Prev,
    Seek(f64),
    /// What follows the end of a song: the next one, or the same again.
    Repeat(Repeat),
    /// The queue in a new order: the songs at these (old) positions. Left
    /// out = taken out. The song heard carries on where it is.
    Rearrange(Vec<usize>),
    Quit,
}

/// Where a song's audio starts in the output stream.
#[derive(Clone, Debug)]
pub struct Segment {
    /// Output frame count at which it starts.
    pub start: u64,
    pub index: usize,
    /// Song position (s) at `start` (after a seek: where it landed).
    pub base: f64,
    /// Output rate while it plays.
    pub rate: u32,
    pub duration: Option<f64>,
    pub format: Format,
}

/// What the engine shares with [`crate::Player`] besides the callback state.
#[derive(Default)]
pub struct Common {
    pub segments: Mutex<VecDeque<Segment>>,
    pub info: Mutex<Info>,
}

#[derive(Default, Clone)]
pub struct Info {
    pub state: State,
    pub queue: Vec<PathBuf>,
    /// The last problem (a file that wouldn't play, no sound device).
    pub error: Option<String>,
    /// The song to resume from after Stop / the end of the queue.
    pub stopped_index: Option<usize>,
    /// Where in it Play starts (a cued position; 0 otherwise).
    pub resume_at: f64,
    /// Active continuous live stream metadata `(title, subtitle)`.
    pub live: Option<(String, String)>,
    pub live_format: Option<Format>,
}

struct Out {
    _handle: Box<dyn std::any::Any>,
    producer: rtrb::Producer<f32>,
    /// Rate the stream runs at, and the rate it was asked for (a device
    /// that can't do a rate isn't reopened for every song at that rate).
    rate: u32,
    requested: u32,
}

pub struct Engine {
    backend: Box<dyn Backend>,
    shared: Arc<Shared>,
    common: Arc<Common>,
    out: Option<Out>,
    queue: Vec<PathBuf>,
    /// The song being decoded (can be ahead of the one heard).
    dec_index: usize,
    src: Option<Source>,
    resampler: Option<Linear>,
    /// Decoded audio not yet in the ring, and how much of it is.
    pending: Vec<f32>,
    pending_pos: usize,
    decoded: Vec<f32>,
    /// Frames pushed into the ring so far (same clock as `consumed`).
    written: u64,
    state: State,
    /// The queue has been decoded to the end: stop once it's heard.
    draining: bool,
    /// The next song needs another output rate: switch when the ring is empty.
    reopen_pending: Option<f64>,
    repeat: Repeat,
    live: Option<Box<dyn LiveSource>>,
    live_rate: u32,
    last_live_sync: Instant,
}

impl Engine {
    pub fn new(backend: Box<dyn Backend>, shared: Arc<Shared>, common: Arc<Common>) -> Self {
        Engine {
            backend,
            shared,
            common,
            out: None,
            queue: Vec::new(),
            dec_index: 0,
            src: None,
            resampler: None,
            pending: Vec::new(),
            pending_pos: 0,
            decoded: Vec::new(),
            written: 0,
            state: State::Stopped,
            draining: false,
            reopen_pending: None,
            repeat: Repeat::Off,
            live: None,
            live_rate: 0,
            last_live_sync: Instant::now(),
        }
    }

    pub fn run(mut self, rx: Receiver<Cmd>) {
        loop {
            match rx.recv_timeout(Duration::from_millis(5)) {
                Ok(Cmd::Quit) | Err(RecvTimeoutError::Disconnected) => break,
                Ok(cmd) => {
                    self.handle(cmd);
                    while let Ok(cmd) = rx.try_recv() {
                        if matches!(cmd, Cmd::Quit) {
                            return;
                        }
                        self.handle(cmd);
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
            self.fill();
            self.tick();
        }
    }

    fn consumed(&self) -> u64 {
        self.shared.consumed.load(Ordering::Acquire)
    }

    /// The song being heard and its position.
    fn current(&self) -> Option<(usize, f64)> {
        let segs = self.common.segments.lock().unwrap();
        let c = self.consumed();
        let s = segs.iter().rev().find(|s| s.start <= c).or(segs.front())?;
        Some((s.index, s.base + c.saturating_sub(s.start) as f64 / s.rate as f64))
    }

    fn set_error(&self, e: String) {
        self.common.info.lock().unwrap().error = Some(e);
    }

    fn publish(&self) {
        let mut info = self.common.info.lock().unwrap();
        info.state = self.state;
        info.queue = self.queue.clone();
    }

    fn handle(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Load(queue, start) => {
                self.live = None;
                {
                    let mut info = self.common.info.lock().unwrap();
                    info.live = None;
                    info.live_format = None;
                    info.error = None;
                }
                self.queue = queue;
                self.play_from(start, 0.0);
            }
            Cmd::PlayLive(source) => self.start_live(source),
            Cmd::Append(v) => {
                let at = self.queue.len();
                self.queue.extend(v);
                if self.state != State::Stopped && self.src.is_none() && self.draining {
                    // The queue had run out but the last song is still playing:
                    // carry on into the new ones.
                    self.draining = false;
                    self.begin(at, 0.0, true);
                }
            }
            Cmd::InsertNext(v) => {
                let at = if self.queue.is_empty() { 0 } else { (self.dec_index + 1).min(self.queue.len()) };
                let n = v.len();
                self.queue.splice(at..at, v);
                if self.state != State::Stopped && self.src.is_none() && self.draining {
                    self.draining = false;
                    self.begin(at, 0.0, true);
                } else if self.dec_index >= at && self.src.is_some() {
                    self.dec_index += n;
                }
            }
            Cmd::Cue(queue, i, at) => {
                self.stop();
                self.queue = queue;
                let mut info = self.common.info.lock().unwrap();
                info.stopped_index = Some(i);
                info.resume_at = at.max(0.0);
                info.error = None;
            }
            Cmd::Jump(i) => self.play_from(i, 0.0),
            Cmd::Play => match self.state {
                State::Stopped => {
                    self.live = None;
                    let (i, at) = {
                        let mut info = self.common.info.lock().unwrap();
                        info.live = None;
                        info.live_format = None;
                        (info.stopped_index.unwrap_or(0), std::mem::take(&mut info.resume_at))
                    };
                    self.play_from(i, at);
                }
                _ => self.set_paused(false),
            },
            Cmd::Pause => {
                if self.state == State::Playing {
                    self.set_paused(true);
                }
            }
            Cmd::Toggle => match self.state {
                State::Playing => self.set_paused(true),
                State::Paused => self.set_paused(false),
                State::Stopped => self.handle(Cmd::Play),
            },
            Cmd::Stop => self.stop(),
            Cmd::Next => {
                if self.live.is_some() {
                    return;
                }
                if let Some((i, _)) = self.here() {
                    if i + 1 < self.queue.len() {
                        self.play_from(i + 1, 0.0);
                    } else {
                        self.stop();
                    }
                }
            }
            Cmd::Prev => {
                if self.live.is_some() {
                    return;
                }
                if let Some((i, pos)) = self.here() {
                    let to = if pos > 3.0 || i == 0 { i } else { i - 1 };
                    self.play_from(to, 0.0);
                }
            }
            Cmd::Seek(secs) if self.live.is_some() => {
                let _ = secs;
            }
            Cmd::Seek(secs) if self.state != State::Playing => {
                self.common.info.lock().unwrap().resume_at = secs.max(0.0);
            }
            Cmd::Seek(secs) => {
                if let Some((i, _)) = self.current() {
                    if i == self.dec_index && self.src.is_some() && self.reopen_pending.is_none() {
                        self.flush();
                        let src = self.src.as_mut().unwrap();
                        match src.seek(secs) {
                            Ok(base) => {
                                if let Some(r) = &mut self.resampler {
                                    *r = Linear::new(src.info.sample_rate, self.out.as_ref().map_or(src.info.sample_rate, |o| o.rate));
                                }
                                self.push_segment(base);
                            }
                            Err(e) => {
                                self.set_error(format!("{e:#}"));
                                self.play_from(i, 0.0);
                            }
                        }
                    } else {
                        self.play_from(i, secs);
                    }
                }
            }
            Cmd::Repeat(r) => self.repeat = r,
            Cmd::Rearrange(order) => self.rearrange(order),
            Cmd::Quit => {}
        }
        self.publish();
    }

    /// Pausing remembers the exact spot and releases the sound device (a
    /// desktop shows an app with an open stream as playing, even silent);
    /// resuming reopens it there.
    fn set_paused(&mut self, p: bool) {
        if p {
            if self.state != State::Playing {
                return;
            }
            if self.live.is_some() {
                self.out = None;
                self.flush();
                self.shared.paused.store(false, Ordering::Relaxed);
                self.state = State::Paused;
                return;
            }
            // Device first: closing it stops the callback (cpal waits for
            // it), so the clock read next is exactly where the sound
            // stopped; read before, a last callback would be heard twice.
            // The ring goes with the device, so there's nothing to flush.
            self.out = None;
            let at = self.current();
            self.flush();
            self.src = None;
            self.draining = false;
            self.reopen_pending = None;
            self.shared.paused.store(false, Ordering::Relaxed);
            self.state = State::Paused;
            let mut info = self.common.info.lock().unwrap();
            info.stopped_index = at.map(|x| x.0);
            info.resume_at = at.map_or(0.0, |x| x.1);
        } else if self.state == State::Paused {
            if self.live.is_some() {
                let rate = self.live_rate;
                if self.open_output(rate) {
                    self.resampler = self.out.as_ref().and_then(|o| (rate != o.rate).then(|| Linear::new(rate, o.rate)));
                    self.shared.paused.store(false, Ordering::Relaxed);
                    self.state = State::Playing;
                } else {
                    self.stop();
                }
                return;
            }
            let (i, at) = {
                let mut info = self.common.info.lock().unwrap();
                (info.stopped_index.unwrap_or(0), std::mem::take(&mut info.resume_at))
            };
            self.play_from(i, at);
        }
    }

    /// The song and position: playing, or where it was paused / stopped.
    fn here(&self) -> Option<(usize, f64)> {
        self.current().or_else(|| {
            let info = self.common.info.lock().unwrap();
            info.stopped_index.map(|i| (i, info.resume_at))
        })
    }

    /// The queue becomes the songs at `order` (old positions). The song
    /// heard keeps playing; if it was taken out, what followed it plays.
    /// Audio already decoded for a song that isn't next any more is
    /// dropped (the song heard restarts where it is: a short gap).
    fn rearrange(&mut self, order: Vec<usize>) {
        let old_len = self.queue.len();
        let order: Vec<usize> = order.into_iter().filter(|&i| i < old_len).collect();
        let mut map = vec![None; old_len];
        for (new, &old) in order.iter().enumerate() {
            if map[old].is_none() {
                map[old] = Some(new);
            }
        }
        // Where song `old` went; if it went, the place of what followed it.
        let place = |old: usize| map[old].unwrap_or_else(|| order.iter().filter(|&&o| o < old).count());
        let heard = if self.state == State::Playing { self.current() } else { None };
        self.queue = order.iter().map(|&i| self.queue[i].clone()).collect();
        {
            let mut info = self.common.info.lock().unwrap();
            if let Some(s) = info.stopped_index.filter(|&s| s < old_len) {
                if map[s].is_none() {
                    info.resume_at = 0.0;
                }
                info.stopped_index = Some(place(s));
            }
        }
        let Some((h, pos)) = heard else { return };
        let Some(nh) = map[h] else {
            self.play_from(place(h), 0.0);
            return;
        };
        for seg in self.common.segments.lock().unwrap().iter_mut() {
            seg.index = map.get(seg.index).copied().flatten().unwrap_or(nh);
        }
        let d = self.dec_index;
        let after = match self.repeat {
            Repeat::One => nh,
            _ => nh + 1,
        };
        if d == h {
            self.dec_index = nh;
            if self.draining && self.src.is_none() && after < self.queue.len() {
                // The queue had run out under the last song: carry on into what's after it now.
                self.draining = false;
                self.begin(after, 0.0, true);
            }
        } else if map.get(d).copied().flatten() == Some(after) {
            self.dec_index = after;
        } else {
            self.play_from(nh, pos);
        }
    }

    /// Starts song `i` at `at` seconds, dropping whatever is buffered.
    fn play_from(&mut self, i: usize, at: f64) {
        self.live = None;
        {
            let mut info = self.common.info.lock().unwrap();
            info.live = None;
            info.live_format = None;
        }
        if i >= self.queue.len() {
            self.stop();
            return;
        }
        self.flush();
        self.draining = false;
        self.reopen_pending = None;
        self.shared.paused.store(false, Ordering::Relaxed);
        self.state = State::Playing;
        self.begin(i, at, false);
    }

    /// Starts playing a continuous live stream without erasing the saved library queue.
    fn start_live(&mut self, source: Box<dyn LiveSource>) {
        let saved = if self.live.is_none() && self.state == State::Playing {
            self.current()
        } else {
            None
        };
        self.flush();
        self.src = None;
        self.draining = false;
        self.reopen_pending = None;
        if let Some((i, pos)) = saved {
            let mut info = self.common.info.lock().unwrap();
            info.stopped_index = Some(i);
            info.resume_at = pos;
        }
        let rate = source.sample_rate().max(8000);
        let meta = (source.label(), source.subtitle());
        self.live = Some(source);
        self.live_rate = rate;
        self.last_live_sync = Instant::now();
        self.shared.paused.store(false, Ordering::Relaxed);
        let same_rate = self.out.as_ref().is_some_and(|o| o.requested == rate);
        let ok = if same_rate { true } else { self.open_output(rate) };
        if !ok {
            self.live = None;
            self.state = State::Stopped;
            let mut info = self.common.info.lock().unwrap();
            info.live = None;
            info.live_format = None;
            return;
        }
        self.resampler = self.out.as_ref().and_then(|o| (rate != o.rate).then(|| Linear::new(rate, o.rate)));
        self.state = State::Playing;
        let mut info = self.common.info.lock().unwrap();
        info.error = None;
        info.live = Some(meta);
        info.live_format = Some(Format {
            codec: "Synth".into(),
            sample_rate: rate,
            bits: Some(32),
            channels: 2,
            lossless: true,
        });
    }

    /// Opens song `i` (or the next one that plays) for decoding. `gapless`:
    /// it follows the song still in the buffer.
    fn begin(&mut self, mut i: usize, at: f64, gapless: bool) {
        let mut at = at;
        let src = loop {
            if i >= self.queue.len() {
                break None;
            }
            match Source::open(&self.queue[i]) {
                Ok(mut s) => {
                    if at > 0.0 {
                        at = s.seek(at).unwrap_or(0.0);
                    }
                    break Some(s);
                }
                Err(e) => {
                    let name = self.queue[i].file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    self.set_error(format!("{name}: {e:#}"));
                    i += 1;
                    at = 0.0;
                }
            }
        };
        let Some(src) = src else {
            self.src = None;
            if gapless {
                self.draining = true;
            } else {
                self.stop();
            }
            return;
        };
        let rate = src.info.sample_rate;
        self.dec_index = i;
        self.src = Some(src);
        let same_rate = self.out.as_ref().is_some_and(|o| o.requested == rate);
        if same_rate {
            self.set_resampler();
            self.push_segment(at);
        } else if gapless && self.out.is_some() {
            // Let the previous song finish at its rate first.
            self.reopen_pending = Some(at);
        } else {
            self.reopen(at);
        }
    }

    /// Opens the output at `rate` (dropping any previous output handle first).
    fn open_output(&mut self, rate: u32) -> bool {
        self.out = None;
        let cap = (rate as usize * 2 * 3 / 4).max(8192);
        let (producer, consumer) = rtrb::RingBuffer::new(cap);
        let shared = self.shared.clone();
        let mut consumer = Some(consumer);
        let mut make = |channels: usize| Renderer::new(consumer.take().expect("one renderer"), shared.clone(), channels);
        match self.backend.open(rate, &mut make) {
            Ok((real, handle)) => {
                self.shared.scope.rate.store(real, Ordering::Relaxed);
                self.written = self.consumed();
                self.out = Some(Out { _handle: handle, producer, rate: real, requested: rate });
                true
            }
            Err(e) => {
                self.set_error(format!("{e:#}"));
                false
            }
        }
    }

    /// (Re)opens the output at the current song's rate.
    fn reopen(&mut self, at: f64) {
        let Some(rate) = self.src.as_ref().map(|s| s.info.sample_rate) else { return };
        if self.open_output(rate) {
            self.set_resampler();
            self.push_segment(at);
        } else {
            self.src = None;
            self.stop();
        }
    }

    fn set_resampler(&mut self) {
        let (Some(src), Some(out)) = (&self.src, &self.out) else { return };
        let r = src.info.sample_rate;
        self.resampler = (r != out.rate).then(|| Linear::new(r, out.rate));
    }

    fn push_segment(&mut self, base: f64) {
        let (Some(src), Some(out)) = (&self.src, &self.out) else { return };
        let seg = Segment {
            start: self.written,
            index: self.dec_index,
            base,
            rate: out.rate,
            duration: src.duration,
            format: src.info.clone(),
        };
        self.common.segments.lock().unwrap().push_back(seg);
    }

    /// Drops everything buffered (the callback empties the ring).
    fn flush(&mut self) {
        if self.out.is_some() {
            self.shared.flush.store(true, Ordering::Release);
            let t = Instant::now();
            while self.shared.flush.load(Ordering::Acquire) && t.elapsed() < Duration::from_millis(300) {
                std::thread::sleep(Duration::from_millis(1));
            }
            self.shared.flush.store(false, Ordering::Release);
        }
        self.written = self.consumed();
        self.pending.clear();
        self.pending_pos = 0;
        self.common.segments.lock().unwrap().clear();
    }

    fn stop(&mut self) {
        let was_live = self.live.is_some();
        let at = if was_live {
            None
        } else {
            self.current().map(|(i, _)| i).or_else(|| self.common.info.lock().unwrap().stopped_index)
        };
        self.flush();
        self.src = None;
        self.live = None;
        self.out = None; // releases the sound device
        self.draining = false;
        self.reopen_pending = None;
        self.shared.paused.store(false, Ordering::Relaxed);
        self.state = State::Stopped;
        let mut info = self.common.info.lock().unwrap();
        info.live = None;
        info.live_format = None;
        if !was_live {
            info.stopped_index = at;
            info.resume_at = 0.0;
        }
        drop(info);
        self.publish();
    }

    /// Keeps the ring topped up.
    fn fill(&mut self) {
        loop {
            if let Some(at) = self.reopen_pending {
                if self.consumed() >= self.written {
                    self.reopen_pending = None;
                    self.reopen(at);
                }
                return;
            }
            let Some(out) = &mut self.out else { return };
            if self.pending_pos < self.pending.len() {
                let n = (out.producer.slots().min(self.pending.len() - self.pending_pos)) & !1;
                if n == 0 {
                    return;
                }
                if let Ok(mut chunk) = out.producer.write_chunk(n) {
                    let (a, b) = chunk.as_mut_slices();
                    let src = &self.pending[self.pending_pos..self.pending_pos + n];
                    a.copy_from_slice(&src[..a.len()]);
                    b.copy_from_slice(&src[a.len()..]);
                    chunk.commit_all();
                }
                self.pending_pos += n;
                self.written += (n / 2) as u64;
                continue;
            }
            self.pending.clear();
            self.pending_pos = 0;
            if out.producer.slots() < 8192 {
                return;
            }
            if let Some(src) = &mut self.src {
                self.decoded.clear();
                match src.next(&mut self.decoded) {
                    Ok(true) => match &mut self.resampler {
                        Some(r) => r.process(&self.decoded, &mut self.pending),
                        None => std::mem::swap(&mut self.pending, &mut self.decoded),
                    },
                    Ok(false) => self.after_song(),
                    Err(e) => {
                        self.set_error(format!("{e:#}"));
                        self.after_song();
                    }
                }
            } else if self.state == State::Playing && let Some(live) = &mut self.live {
                self.decoded.resize(2048, 0.0);
                if live.render(&mut self.decoded) {
                    match &mut self.resampler {
                        Some(r) => r.process(&self.decoded, &mut self.pending),
                        None => std::mem::swap(&mut self.pending, &mut self.decoded),
                    }
                } else {
                    self.stop();
                }
            } else {
                return;
            }
        }
    }

    fn after_song(&mut self) {
        let mut next = self.dec_index + 1;
        match self.repeat {
            Repeat::One => next = self.dec_index,
            Repeat::All if next >= self.queue.len() => next = 0,
            _ => {}
        }
        if next < self.queue.len() {
            self.begin(next, 0.0, true);
        } else {
            self.src = None;
            self.draining = true;
        }
    }

    fn tick(&mut self) {
        let c = self.consumed();
        if let Some(live) = &self.live
            && self.last_live_sync.elapsed() >= Duration::from_millis(250)
        {
            self.last_live_sync = Instant::now();
            let meta = (live.label(), live.subtitle());
            let mut info = self.common.info.lock().unwrap();
            if info.live.as_ref() != Some(&meta) {
                info.live = Some(meta);
            }
        }
        if self.draining && self.state != State::Stopped && c >= self.written {
            // Everything has been heard.
            self.common.info.lock().unwrap().stopped_index = Some(0);
            let keep_err = self.common.info.lock().unwrap().error.clone();
            self.stop();
            self.common.info.lock().unwrap().error = keep_err;
            self.common.info.lock().unwrap().stopped_index = Some(0);
        }
        // Forget songs that have been heard (keep the one playing).
        let mut segs = self.common.segments.lock().unwrap();
        while segs.len() > 1 && segs[1].start <= c {
            segs.pop_front();
        }
    }
}

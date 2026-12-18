//! Master stereo effects bus: damped algorithmic hall reverb, tempo-synced
//! stereo ping-pong delay, warmth filter, DC blocker, and soft ceiling limiter.

use crate::SAMPLE_RATE;

/// 1-pole low-pass damped comb filter for warm, non-metallic reverb tails.
struct Comb {
    buf: Vec<f32>,
    idx: usize,
    filter_store: f32,
}

impl Comb {
    fn new(len: usize) -> Self {
        Comb { buf: vec![0.0; len.max(1)], idx: 0, filter_store: 0.0 }
    }

    fn reset(&mut self) {
        self.buf.fill(0.0);
        self.filter_store = 0.0;
    }

    #[inline]
    fn process(&mut self, input: f32, feedback: f32, damp: f32) -> f32 {
        let out = self.buf[self.idx];
        self.filter_store = out * (1.0 - damp) + self.filter_store * damp;
        self.buf[self.idx] = input + self.filter_store * feedback;
        self.idx += 1;
        if self.idx >= self.buf.len() {
            self.idx = 0;
        }
        out
    }
}

struct Allpass {
    buf: Vec<f32>,
    idx: usize,
}

impl Allpass {
    fn new(len: usize) -> Self {
        Allpass { buf: vec![0.0; len.max(1)], idx: 0 }
    }

    fn reset(&mut self) {
        self.buf.fill(0.0);
    }

    #[inline]
    fn process(&mut self, input: f32) -> f32 {
        let buf_out = self.buf[self.idx];
        let out = -input + buf_out;
        self.buf[self.idx] = input + buf_out * 0.5;
        self.idx += 1;
        if self.idx >= self.buf.len() {
            self.idx = 0;
        }
        out
    }
}

struct StereoReverb {
    combs_l: [Comb; 4],
    combs_r: [Comb; 4],
    allpass_l: [Allpass; 2],
    allpass_r: [Allpass; 2],
}

impl StereoReverb {
    fn new() -> Self {
        let scale = SAMPLE_RATE as f32 / 44_100.0;
        let s = |n: usize| ((n as f32 * scale).round() as usize).max(1);
        // Prime-ish Freeverb-inspired lengths with L/R stereo offset.
        StereoReverb {
            combs_l: [Comb::new(s(1116)), Comb::new(s(1277)), Comb::new(s(1422)), Comb::new(s(1557))],
            combs_r: [Comb::new(s(1139)), Comb::new(s(1300)), Comb::new(s(1445)), Comb::new(s(1580))],
            allpass_l: [Allpass::new(s(556)), Allpass::new(s(441))],
            allpass_r: [Allpass::new(s(579)), Allpass::new(s(464))],
        }
    }

    fn reset(&mut self) {
        for c in &mut self.combs_l {
            c.reset();
        }
        for c in &mut self.combs_r {
            c.reset();
        }
        for a in &mut self.allpass_l {
            a.reset();
        }
        for a in &mut self.allpass_r {
            a.reset();
        }
    }

    #[inline]
    fn process(&mut self, in_l: f32, in_r: f32, room: f32, damp: f32) -> (f32, f32) {
        let fb = room.clamp(0.3, 0.91);
        let d = damp.clamp(0.05, 0.85);
        let mono_in = (in_l + in_r) * 0.015;
        let mut out_l = 0.0;
        let mut out_r = 0.0;
        for c in &mut self.combs_l {
            out_l += c.process(mono_in, fb, d);
        }
        for c in &mut self.combs_r {
            out_r += c.process(mono_in, fb, d);
        }
        for a in &mut self.allpass_l {
            out_l = a.process(out_l);
        }
        for a in &mut self.allpass_r {
            out_r = a.process(out_r);
        }
        (out_l, out_r)
    }
}

struct PingPongDelay {
    buf_l: Vec<f32>,
    buf_r: Vec<f32>,
    write: usize,
    delay_samples: usize,
    lp_l: f32,
    lp_r: f32,
}

impl PingPongDelay {
    fn new() -> Self {
        let max = SAMPLE_RATE as usize * 2;
        PingPongDelay {
            buf_l: vec![0.0; max],
            buf_r: vec![0.0; max],
            write: 0,
            delay_samples: (SAMPLE_RATE as f32 * 0.375) as usize,
            lp_l: 0.0,
            lp_r: 0.0,
        }
    }

    fn reset(&mut self) {
        self.buf_l.fill(0.0);
        self.buf_r.fill(0.0);
        self.lp_l = 0.0;
        self.lp_r = 0.0;
    }

    fn set_delay_seconds(&mut self, secs: f32) {
        let n = (secs * SAMPLE_RATE as f32).round() as usize;
        self.delay_samples = n.clamp(64, self.buf_l.len() - 1);
    }

    #[inline]
    fn process(&mut self, send_l: f32, send_r: f32, feedback: f32) -> (f32, f32) {
        let len = self.buf_l.len();
        let read_l = (self.write + len - self.delay_samples) % len;
        // Slight offset on R for wide dotted-eighth / quarter stereo feel.
        let delay_r = ((self.delay_samples * 3) / 4).max(64);
        let read_r = (self.write + len - delay_r) % len;

        let tap_l = self.buf_l[read_l];
        let tap_r = self.buf_r[read_r];

        // Warm 1-pole low-pass in feedback loop so echoes sit behind dry notes.
        self.lp_l = self.lp_l * 0.55 + tap_l * 0.45;
        self.lp_r = self.lp_r * 0.55 + tap_r * 0.45;

        let fb = feedback.clamp(0.0, 0.72);
        self.buf_l[self.write] = send_l + self.lp_r * fb;
        self.buf_r[self.write] = send_r + self.lp_l * fb;

        self.write += 1;
        if self.write >= len {
            self.write = 0;
        }
        (tap_l, tap_r)
    }
}

pub struct MasterFx {
    reverb: StereoReverb,
    delay: PingPongDelay,
    warm_l: f32,
    warm_r: f32,
    dc_in_l: f32,
    dc_out_l: f32,
    dc_in_r: f32,
    dc_out_r: f32,
}

impl MasterFx {
    pub fn new() -> Self {
        MasterFx {
            reverb: StereoReverb::new(),
            delay: PingPongDelay::new(),
            warm_l: 0.0,
            warm_r: 0.0,
            dc_in_l: 0.0,
            dc_out_l: 0.0,
            dc_in_r: 0.0,
            dc_out_r: 0.0,
        }
    }

    pub fn reset(&mut self) {
        self.reverb.reset();
        self.delay.reset();
        self.warm_l = 0.0;
        self.warm_r = 0.0;
        self.dc_in_l = 0.0;
        self.dc_out_l = 0.0;
        self.dc_in_r = 0.0;
        self.dc_out_r = 0.0;
    }

    pub fn set_delay_seconds(&mut self, secs: f32) {
        self.delay.set_delay_seconds(secs);
    }

    #[allow(clippy::too_many_arguments)]
    #[inline]
    pub fn process(
        &mut self,
        dry_l: f32,
        dry_r: f32,
        delay_send_l: f32,
        delay_send_r: f32,
        delay_wet: f32,
        delay_fb: f32,
        reverb_wet: f32,
        reverb_room: f32,
        warmth: f32,
    ) -> (f32, f32) {
        self.process_with_bed(
            dry_l,
            dry_r,
            delay_send_l,
            delay_send_r,
            delay_wet,
            delay_fb,
            reverb_wet,
            reverb_room,
            warmth,
            0.0,
            0.0,
        )
    }

    /// Runs the music delay/reverb/warmth chain, mixes in a dry ambient bed post-reverb
    /// (avoiding comb-filter ringing on continuous noise/nature), then applies DC blocking and limiting.
    #[allow(clippy::too_many_arguments)]
    #[inline]
    pub fn process_with_bed(
        &mut self,
        dry_l: f32,
        dry_r: f32,
        delay_send_l: f32,
        delay_send_r: f32,
        delay_wet: f32,
        delay_fb: f32,
        reverb_wet: f32,
        reverb_room: f32,
        warmth: f32,
        bed_l: f32,
        bed_r: f32,
    ) -> (f32, f32) {
        let (dl, dr) = self.delay.process(delay_send_l, delay_send_r, delay_fb);
        let pre_l = dry_l + dl * delay_wet;
        let pre_r = dry_r + dr * delay_wet;

        let (rl, rr) = self.reverb.process(pre_l, pre_r, reverb_room, 0.42);
        let mix_l = pre_l * (1.0 - reverb_wet * 0.35) + rl * reverb_wet * 1.45;
        let mix_r = pre_r * (1.0 - reverb_wet * 0.35) + rr * reverb_wet * 1.45;

        // Gentle warmth smoothing (0.0 = bypass, 0.35 = soft background sheen).
        let w = warmth.clamp(0.0, 0.45);
        self.warm_l = mix_l * (1.0 - w) + self.warm_l * w;
        self.warm_r = mix_r * (1.0 - w) + self.warm_r * w;

        self.finish(self.warm_l + bed_l, self.warm_r + bed_r)
    }

    /// Bypass delay/reverb/warmth for pure nature/noise soundscapes so continuous
    /// broadband audio is never comb-filtered, while still applying DC blocking and limiting.
    #[inline]
    pub fn process_clean(&mut self, in_l: f32, in_r: f32) -> (f32, f32) {
        self.finish(in_l, in_r)
    }

    #[inline]
    fn finish(&mut self, l: f32, r: f32) -> (f32, f32) {
        // DC blocker.
        let dc_l = l - self.dc_in_l + 0.996 * self.dc_out_l;
        self.dc_in_l = l;
        self.dc_out_l = dc_l;

        let dc_r = r - self.dc_in_r + 0.996 * self.dc_out_r;
        self.dc_in_r = r;
        self.dc_out_r = dc_r;

        // Soft ceiling limiter (prevents clipping & guards against NaN/Inf).
        let lim = |x: f32| {
            if !x.is_finite() {
                0.0
            } else {
                (x * 0.95).tanh() * 0.92
            }
        };
        (lim(dc_l), lim(dc_r))
    }
}

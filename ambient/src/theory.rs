//! Music theory primitives, deterministic PRNG, voice-leading, and macro form.

/// SplitMix64 fast deterministic PRNG (zero allocations, audio-thread safe).
#[derive(Debug, Clone)]
pub struct Rng {
    state: u64,
}

impl Rng {
    pub fn new(seed: u64) -> Self {
        Rng { state: seed.wrapping_add(0x9E37_79B9_7F4A_7C15) }
    }

    pub fn from_time() -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x517C_C1B7_2722_0A95);
        Self::new(nanos ^ 0xA24B_AED4_963E_E407)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform in `[0.0, 1.0)`.
    pub fn f32(&mut self) -> f32 {
        ((self.next_u64() >> 40) as f32) * (1.0 / ((1u64 << 24) as f32))
    }

    /// Signed uniform in `[-1.0, 1.0)`.
    pub fn signed_f32(&mut self) -> f32 {
        self.f32() * 2.0 - 1.0
    }

    pub fn range_usize(&mut self, min: usize, max_exclusive: usize) -> usize {
        if max_exclusive <= min {
            return min;
        }
        min + (self.next_u64() as usize) % (max_exclusive - min)
    }

    pub fn range_f32(&mut self, min: f32, max: f32) -> f32 {
        min + self.f32() * (max - min)
    }

    pub fn chance(&mut self, probability: f32) -> bool {
        self.f32() < probability
    }

    pub fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.range_usize(0, items.len())]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scale {
    Major,
    NaturalMinor,
    Dorian,
    Lydian,
}

impl Scale {
    pub const fn intervals(self) -> &'static [u8; 7] {
        match self {
            Scale::Major => &[0, 2, 4, 5, 7, 9, 11],
            Scale::NaturalMinor => &[0, 2, 3, 5, 7, 8, 10],
            Scale::Dorian => &[0, 2, 3, 5, 7, 9, 10],
            Scale::Lydian => &[0, 2, 4, 6, 7, 9, 11],
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Scale::Major => "major",
            Scale::NaturalMinor => "minor",
            Scale::Dorian => "Dorian",
            Scale::Lydian => "Lydian",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Key {
    pub root_pc: u8,
    pub scale: Scale,
}

impl Key {
    pub const fn new(root_pc: u8, scale: Scale) -> Self {
        Key { root_pc: root_pc % 12, scale }
    }

    pub fn note_name(pc: u8) -> &'static str {
        const NAMES: [&str; 12] = ["C", "C#", "D", "Eb", "E", "F", "F#", "G", "Ab", "A", "Bb", "B"];
        NAMES[(pc % 12) as usize]
    }

    pub fn display_name(&self) -> String {
        format!("{} {}", Self::note_name(self.root_pc), self.scale.label())
    }

    /// Pitch class (0..11) for scale degree `0..6`.
    pub fn degree_pc(&self, degree: usize) -> u8 {
        (self.root_pc + self.scale.intervals()[degree % 7]) % 12
    }

    /// MIDI note number for a scale degree (can exceed 0..6, wrapping octaves cleanly).
    pub fn midi_for_degree(&self, degree: i32, base_octave: i32) -> i32 {
        let oct_shift = degree.div_euclid(7);
        let deg = degree.rem_euclid(7) as usize;
        let semis = self.scale.intervals()[deg] as i32;
        (base_octave + 1 + oct_shift) * 12 + (self.root_pc as i32) + semis
    }

    /// Builds a diatonic triad or seventh chord on `degree` (0-indexed).
    pub fn diatonic_chord(&self, degree: usize, seventh: bool, ninth: bool) -> Chord {
        let mut tones = vec![
            self.degree_pc(degree),
            self.degree_pc(degree + 2),
            self.degree_pc(degree + 4),
        ];
        if seventh {
            tones.push(self.degree_pc(degree + 6));
        }
        if ninth {
            tones.push(self.degree_pc(degree + 8));
        }
        Chord { root_pc: self.degree_pc(degree), tones }
    }

    /// Smoothly modulates along the circle of fifths or to the relative major/minor.
    pub fn modulate_step(&self, rng: &mut Rng) -> Key {
        match rng.range_usize(0, 4) {
            0 => Key::new((self.root_pc + 7) % 12, self.scale), // up a fifth
            1 => Key::new((self.root_pc + 5) % 12, self.scale), // up a fourth
            2 => match self.scale {
                Scale::Major => Key::new((self.root_pc + 9) % 12, Scale::NaturalMinor),
                Scale::NaturalMinor => Key::new((self.root_pc + 3) % 12, Scale::Major),
                Scale::Dorian => Key::new(self.root_pc, Scale::NaturalMinor),
                Scale::Lydian => Key::new(self.root_pc, Scale::Major),
            },
            _ => Key::new((self.root_pc + 2) % 12, self.scale),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Chord {
    pub root_pc: u8,
    pub tones: Vec<u8>,
}

/// Chooses MIDI pitches for `chord` in `[low, high]` minimizing voice-leading distance
/// from `prev` so progressions glide smoothly without jarring register jumps.
pub fn voice_lead(chord: &Chord, prev: &[i32], low: i32, high: i32) -> Vec<i32> {
    if chord.tones.is_empty() {
        return Vec::new();
    }
    let n = chord.tones.len();
    let center = (low + high) / 2;

    if prev.len() != n {
        // Initial voicing: place tones in ascending order around the center.
        let mut out = Vec::with_capacity(n);
        let mut cursor = (center - 6).max(low);
        for &pc in &chord.tones {
            let mut m = cursor - (cursor.rem_euclid(12)) + pc as i32;
            while m < cursor {
                m += 12;
            }
            if m > high {
                m -= 12;
            }
            out.push(m.clamp(low, high));
            cursor = m + 3;
        }
        out.sort_unstable();
        return out;
    }

    // Move each previous voice to the nearest pitch class in the chord (or permute).
    // Evaluating rotations of `chord.tones` keeps upper-voice motion smooth and natural.
    let mut best_voicing: Option<Vec<i32>> = None;
    let mut best_cost = i32::MAX;

    for rot in 0..n {
        let mut cand = Vec::with_capacity(n);
        let mut cost = 0i32;
        for i in 0..n {
            let target_pc = chord.tones[(i + rot) % n] as i32;
            let p = prev[i];
            let base = p - p.rem_euclid(12) + target_pc;
            let choices = [base - 12, base, base + 12];
            let mut best_m = base;
            let mut best_d = i32::MAX;
            for c in choices {
                if c >= low && c <= high {
                    let d = (c - p).abs();
                    if d < best_d {
                        best_d = d;
                        best_m = c;
                    }
                }
            }
            if best_d == i32::MAX {
                best_m = base.clamp(low, high);
                best_d = (best_m - p).abs() + 12;
            }
            cost += best_d;
            cand.push(best_m);
        }
        // Slight penalty for voices crossing or bunching too tightly.
        let mut sorted = cand.clone();
        sorted.sort_unstable();
        for w in sorted.windows(2) {
            if w[1] - w[0] < 2 {
                cost += 4;
            }
        }
        // Keep average pitch near the center of the comfortable range.
        let avg = sorted.iter().sum::<i32>() / n as i32;
        cost += (avg - center).abs() / 2;

        if cost < best_cost {
            best_cost = cost;
            best_voicing = Some(sorted);
        }
    }

    best_voicing.unwrap_or_else(|| prev.to_vec())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Section {
    Intro,
    MainA,
    VariationA,
    BridgeB,
    Breakdown,
}

impl Section {
    pub const fn label(self) -> &'static str {
        match self {
            Section::Intro => "Intro",
            Section::MainA => "Main A",
            Section::VariationA => "Variation A",
            Section::BridgeB => "Bridge B",
            Section::Breakdown => "Breakdown",
        }
    }

    pub const fn bars(self) -> usize {
        match self {
            Section::Intro => 4,
            Section::MainA => 8,
            Section::VariationA => 8,
            Section::BridgeB => 8,
            Section::Breakdown => 4,
        }
    }

    pub const fn next(self) -> Section {
        match self {
            Section::Intro => Section::MainA,
            Section::MainA => Section::VariationA,
            Section::VariationA => Section::BridgeB,
            Section::BridgeB => Section::Breakdown,
            Section::Breakdown => Section::MainA,
        }
    }
}

#[inline]
pub fn midi_to_hz(midi: f32) -> f32 {
    440.0 * 2.0f32.powf((midi - 69.0) / 12.0)
}

pub const fn intensity_label(intensity: f32) -> &'static str {
    if intensity < 0.25 {
        "Ambient"
    } else if intensity < 0.45 {
        "Calm"
    } else if intensity < 0.65 {
        "Steady"
    } else if intensity < 0.85 {
        "Driving"
    } else {
        "Energized"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voice_leading_keeps_motion_smooth() {
        let key = Key::new(2, Scale::NaturalMinor); // D minor
        let c1 = key.diatonic_chord(0, true, false); // Dm7
        let c2 = key.diatonic_chord(5, true, false); // Bbmaj7
        let v1 = voice_lead(&c1, &[], 48, 72);
        let v2 = voice_lead(&c2, &v1, 48, 72);
        assert_eq!(v1.len(), 4);
        assert_eq!(v2.len(), 4);
        let max_step = v1.iter().zip(v2.iter()).map(|(a, b)| (a - b).abs()).max().unwrap();
        assert!(max_step <= 5, "expected smooth voice leading, got max step {max_step}: {v1:?} -> {v2:?}");
    }
}

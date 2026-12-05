//! The synthetic films the reference's subtitle tests are written against
//! (`media/tests/subtitle_synth.py`, `media/tests/eligibility_synth.py`),
//! drawn from the same generator as Python's `random.Random(seed)` so that a
//! seed here is the film the reference tested.

#![allow(dead_code)]

use mediabox_media_worker::subtitles::pyfloat as pf;
use mediabox_media_worker::subtitles::sync::{Interval, Window, merge};

/// CPython's `random.Random`: MT19937 seeded by `init_by_array` from the
/// integer's 32-bit words (`Modules/_randommodule.c`), and the
/// distributions of `Lib/random.py`.
pub struct PyRandom {
    state: [u32; 624],
    index: usize,
    gauss_next: Option<f64>,
}

impl PyRandom {
    pub fn new(seed: u64) -> Self {
        let mut key: Vec<u32> = Vec::new();
        let mut rest = seed;
        while rest > 0 {
            key.push(rest as u32);
            rest >>= 32;
        }
        if key.is_empty() {
            key.push(0);
        }
        let mut rng = Self {
            state: [0; 624],
            index: 624,
            gauss_next: None,
        };
        rng.init_genrand(19_650_218);
        let n = 624usize;
        let mut i = 1usize;
        let mut j = 0usize;
        let mut k = n.max(key.len());
        while k > 0 {
            let previous = rng.state[i - 1];
            rng.state[i] = (rng.state[i] ^ (previous ^ (previous >> 30)).wrapping_mul(1_664_525))
                .wrapping_add(key[j])
                .wrapping_add(j as u32);
            i += 1;
            j += 1;
            if i >= n {
                rng.state[0] = rng.state[n - 1];
                i = 1;
            }
            if j >= key.len() {
                j = 0;
            }
            k -= 1;
        }
        k = n - 1;
        while k > 0 {
            let previous = rng.state[i - 1];
            rng.state[i] = (rng.state[i]
                ^ (previous ^ (previous >> 30)).wrapping_mul(1_566_083_941))
            .wrapping_sub(i as u32);
            i += 1;
            if i >= n {
                rng.state[0] = rng.state[n - 1];
                i = 1;
            }
            k -= 1;
        }
        rng.state[0] = 0x8000_0000;
        rng
    }

    fn init_genrand(&mut self, seed: u32) {
        self.state[0] = seed;
        for i in 1..624 {
            let previous = self.state[i - 1];
            self.state[i] = 1_812_433_253u32
                .wrapping_mul(previous ^ (previous >> 30))
                .wrapping_add(i as u32);
        }
        self.index = 624;
    }

    fn next_u32(&mut self) -> u32 {
        const UPPER: u32 = 0x8000_0000;
        const LOWER: u32 = 0x7fff_ffff;
        const MATRIX: u32 = 0x9908_b0df;
        if self.index >= 624 {
            for k in 0..624 {
                let y = (self.state[k] & UPPER) | (self.state[(k + 1) % 624] & LOWER);
                let mut value = self.state[(k + 397) % 624] ^ (y >> 1);
                if y & 1 != 0 {
                    value ^= MATRIX;
                }
                self.state[k] = value;
            }
            self.index = 0;
        }
        let mut y = self.state[self.index];
        self.index += 1;
        y ^= y >> 11;
        y ^= (y << 7) & 0x9d2c_5680;
        y ^= (y << 15) & 0xefc6_0000;
        y ^= y >> 18;
        y
    }

    /// `random()`: 53 bits, `genrand_res53`.
    pub fn random(&mut self) -> f64 {
        let a = f64::from(self.next_u32() >> 5);
        let b = f64::from(self.next_u32() >> 6);
        (a * 67_108_864.0 + b) * (1.0 / 9_007_199_254_740_992.0)
    }

    pub fn uniform(&mut self, a: f64, b: f64) -> f64 {
        a + (b - a) * self.random()
    }

    pub fn expovariate(&mut self, lambd: f64) -> f64 {
        -(1.0 - self.random()).ln() / lambd
    }

    pub fn gauss(&mut self, mu: f64, sigma: f64) -> f64 {
        let z = match self.gauss_next.take() {
            Some(z) => z,
            None => {
                let x2pi = self.random() * (2.0 * std::f64::consts::PI);
                let g2rad = (-2.0 * (1.0 - self.random()).ln()).sqrt();
                self.gauss_next = Some(x2pi.sin() * g2rad);
                x2pi.cos() * g2rad
            }
        };
        mu + z * sigma
    }
}

fn sort_pairs(pairs: &mut [Interval]) {
    pairs.sort_by(|x, y| pf::order(&x.0, &y.0).then_with(|| pf::order(&x.1, &y.1)));
}

// ------------------------------------------------------- subtitle_synth

#[derive(Debug, Clone)]
pub struct Film {
    pub duration: f64,
    pub speech: Vec<Interval>,
    pub heard: Vec<Interval>,
    pub reference: Vec<Interval>,
}

#[derive(Debug, Clone, Copy)]
pub struct FilmOptions {
    pub duration: f64,
    pub mean_gap: f64,
    pub quiet_scenes: usize,
    pub miss_rate: f64,
    pub false_rate: f64,
    pub edge_jitter: f64,
}

impl Default for FilmOptions {
    fn default() -> Self {
        Self {
            duration: 5400.0,
            mean_gap: 3.5,
            quiet_scenes: 12,
            miss_rate: 0.15,
            false_rate: 1.0 / 12.0,
            edge_jitter: 0.2,
        }
    }
}

pub fn film(seed: u64) -> Film {
    film_with(seed, FilmOptions::default())
}

pub fn film_with(seed: u64, o: FilmOptions) -> Film {
    let duration = o.duration;
    let mut rng = PyRandom::new(seed);
    let mut quiet: Vec<Interval> = Vec::new();
    for _ in 0..o.quiet_scenes {
        let start = rng.uniform(0.0, duration);
        quiet.push((start, start + rng.uniform(40.0, 150.0)));
    }
    let quiet = merge(quiet, 0.0);

    let mut speech: Vec<Interval> = Vec::new();
    let mut t = rng.uniform(20.0, 60.0);
    while t < duration {
        let length = rng.uniform(0.7, 4.5);
        if !quiet.iter().any(|(a, b)| *a <= t && t <= *b) {
            speech.push((t, pf::min(duration, t + length)));
        }
        t += length + rng.expovariate(1.0 / o.mean_gap);
    }

    let mut heard: Vec<Interval> = Vec::new();
    for (start, end) in &speech {
        if rng.random() < o.miss_rate {
            continue;
        }
        let a = start + rng.gauss(0.0, o.edge_jitter);
        let b = end + rng.gauss(0.0, o.edge_jitter);
        heard.push((a, b));
    }
    let mut t = 0.0;
    while t < duration {
        t += rng.expovariate(o.false_rate);
        let length = rng.uniform(0.3, 3.0);
        heard.push((t, t + length));
    }
    let heard = merge(
        heard
            .into_iter()
            .map(|(a, b)| (pf::max(0.0, a), pf::min(duration, b))),
        0.15,
    );

    let mut reference: Vec<Interval> = Vec::new();
    let mut index = 0;
    while index < speech.len() {
        let (start, mut end) = speech[index];
        if index + 1 < speech.len() && speech[index + 1].0 - end < 0.6 && rng.random() < 0.3 {
            end = speech[index + 1].1;
            index += 1;
        }
        index += 1;
        if rng.random() < 0.06 {
            continue;
        }
        let a = start - rng.uniform(0.0, 0.25);
        let b = end + rng.uniform(0.2, 0.9);
        reference.push((a, b));
    }
    for _ in 0..(duration / 400.0) as i64 {
        let start = rng.uniform(0.0, duration);
        reference.push((start, start + rng.uniform(1.5, 4.0)));
    }
    sort_pairs(&mut reference);
    Film {
        duration,
        speech,
        heard,
        reference,
    }
}

/// What the detector reports for each sampled stretch.
pub fn listen(heard: &[Interval], spans: &[Interval]) -> Vec<Window> {
    spans
        .iter()
        .map(|(a, b)| {
            let inside = heard
                .iter()
                .filter(|(start, end)| end > a && start < b)
                .map(|(start, end)| (pf::max(*a, *start), pf::min(*b, *end)))
                .collect();
            Window::new(*a, *b, inside)
        })
        .collect()
}

/// The subtitle file's own times, given where each line belongs.
pub fn invert(
    reference: &[Interval],
    video_to_subtitle: impl Fn(f64) -> Option<f64>,
) -> Vec<Interval> {
    reference
        .iter()
        .filter_map(|(start, end)| {
            let a = video_to_subtitle(*start)?;
            let b = video_to_subtitle(*end)?;
            (b > a).then_some((a, b))
        })
        .collect()
}

/// A subtitle made for a different cut.
pub fn cut(reference: &[Interval], edits: &[(f64, f64)]) -> Vec<Interval> {
    let mut edits = edits.to_vec();
    sort_pairs(&mut edits);
    let mut out: Vec<Interval> = Vec::new();
    for (start, end) in reference {
        if edits
            .iter()
            .any(|(at, seconds)| *seconds < 0.0 && *at <= *start && *start < at - seconds)
        {
            continue;
        }
        let shift = pf::sum(edits.iter().filter(|(at, _)| start >= at).map(|(_, s)| *s));
        out.push((start + shift, end + shift));
    }
    let mut rng = PyRandom::new(edits.len() as u64);
    for (at, seconds) in &edits {
        if *seconds <= 0.0 {
            continue;
        }
        let base = at + pf::sum(edits.iter().filter(|(a, _)| a < at).map(|(_, s)| *s));
        let mut t = base + 1.0;
        while t < base + seconds - 3.0 {
            let length = rng.uniform(1.0, 3.0);
            out.push((t, t + length));
            t += rng.uniform(3.0, 6.0);
        }
    }
    sort_pairs(&mut out);
    out
}

// ---------------------------------------------------- eligibility_synth

pub type Line = (f64, f64);

/// Scenes of talk and scenes of none, up to the credits.
pub fn dialogue(seed: u64, duration: f64, credits: f64) -> Vec<Line> {
    let mut rng = PyRandom::new(seed);
    let mut lines: Vec<Line> = Vec::new();
    let mut t = rng.uniform(20.0, 40.0);
    let end = duration - credits;
    while t < end {
        let scene = rng.uniform(60.0, 300.0);
        let stop = pf::min(end, t + scene);
        while t < stop {
            let length = rng.uniform(1.0, 4.5);
            lines.push((t, pf::min(stop, t + length)));
            t += length + rng.uniform(0.2, 2.5);
        }
        t = stop + rng.uniform(10.0, 90.0);
    }
    lines.into_iter().filter(|(a, b)| b - a > 0.3).collect()
}

pub fn dialogue_default(seed: u64) -> Vec<Line> {
    dialogue(seed, 6700.0, 240.0)
}

#[derive(Debug, Clone, Copy)]
pub struct Rendition {
    pub split: f64,
    pub merge: f64,
    pub drop: f64,
    pub jitter: f64,
    pub lag: f64,
    pub scene_lag: f64,
}

impl Default for Rendition {
    fn default() -> Self {
        Self {
            split: 0.20,
            merge: 0.15,
            drop: 0.05,
            jitter: 0.06,
            lag: 0.0,
            scene_lag: 0.0,
        }
    }
}

/// The same dialogue as one language's subtitle author wrote it.
pub fn rendition(lines: &[Line], seed: u64, o: Rendition) -> Vec<Line> {
    let mut rng = PyRandom::new(seed);
    let mut out: Vec<Line> = Vec::new();
    let mut i = 0;
    let mut scene_shift = 0.0;
    let mut previous_end = -1e9;
    while i < lines.len() {
        if lines[i].0 - previous_end > 8.0 {
            scene_shift = if o.scene_lag != 0.0 {
                rng.gauss(0.0, o.scene_lag)
            } else {
                0.0
            };
        }
        previous_end = lines[i].1;
        let (mut a, mut b) = lines[i];
        let roll = rng.random();
        if roll < o.drop {
            i += 1;
            continue;
        }
        if roll < o.drop + o.merge && i + 1 < lines.len() && lines[i + 1].0 - b < 1.5 {
            b = lines[i + 1].1;
            i += 1;
        }
        let shift = (if o.lag != 0.0 {
            rng.gauss(0.0, o.lag)
        } else {
            0.0
        }) + scene_shift;
        let new_a = a + rng.gauss(0.0, o.jitter) + shift;
        let new_b = b + rng.gauss(0.0, o.jitter) + shift;
        a = new_a;
        b = new_b;
        if rng.random() < o.split && b - a > 2.0 {
            let middle = (a + b) / 2.0 + rng.uniform(-0.3, 0.3);
            out.push((a, middle - 0.05));
            out.push((middle + 0.05, b));
        } else if b > a {
            out.push((a, b));
        }
        i += 1;
    }
    sort_pairs(&mut out);
    out
}

/// A PGS track's packets: one when a line appears, one when it clears.
pub fn picture_events(lines: &[Line]) -> Vec<f64> {
    pf::sorted(
        lines
            .iter()
            .map(|(a, _)| *a)
            .chain(lines.iter().map(|(_, b)| *b)),
    )
}

/// A text track's blocks: one per line, at its start.
pub fn text_events(lines: &[Line]) -> Vec<f64> {
    pf::sorted(lines.iter().map(|(a, _)| *a))
}

pub fn on_timeline(lines: &[Line], ratio: f64, offset: f64) -> Vec<Line> {
    lines
        .iter()
        .map(|(a, b)| ((a - offset) / ratio, (b - offset) / ratio))
        .collect()
}

pub fn with_step(lines: &[Line], at: f64, jump: f64) -> Vec<Line> {
    lines
        .iter()
        .map(|(a, b)| {
            if *a >= at {
                (a + jump, b + jump)
            } else {
                (*a, *b)
            }
        })
        .collect()
}

#[test]
fn the_generator_is_pythons() {
    // `random.Random(0).random()` and `random.Random(42)`'s first three, as
    // CPython documents and prints them.
    assert_eq!(PyRandom::new(0).random(), 0.844_421_851_525_048_1);
    let mut rng = PyRandom::new(42);
    assert_eq!(rng.random(), 0.639_426_798_457_883_7);
    assert_eq!(rng.random(), 0.025_010_755_222_666_936);
    assert_eq!(rng.random(), 0.275_029_318_369_119_26);
}

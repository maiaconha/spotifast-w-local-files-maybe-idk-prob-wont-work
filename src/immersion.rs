//! Two listening modes for local playback: Immersive and Backing vocals.
//!
//! A stereo recording has no objects to place, so this is not Dolby Atmos. It
//! splits each moment of the sound by how the two channels relate:
//!
//! - *Centre*: the same in both, usually the lead vocal, bass, kick and snare.
//! - *Sides*: panned to one side, such as guitars, keys and stacked vocals.
//! - *Ambience*: unrelated between the channels, such as reverb and wide pads.
//!
//! Immersive keeps the centre in front, moves the sides out to virtual
//! speakers and the ambience behind the listener, and adds a few room
//! reflections. It is made for headphones. Backing vocals raises what is off
//! centre in the vocal range and lowers what is in the middle.
//!
//! The layers always add up to the recording. Splitting needs one transform's
//! worth of sound (46 ms at 44.1 kHz), so the untouched signal plays while
//! that fills, and the two are crossfaded: nothing goes silent on a switch.

use std::f64::consts::{PI, TAU};

/// Hops per transform.
const OVERLAP: usize = 4;
/// Square-root Hann windows, applied twice, add up to this at that overlap.
const OVERLAP_GAIN: f64 = 2.0;
const LAYERS: usize = 3;
const CENTRE: usize = 0;
const SIDES: usize = 1;
const AMBIENCE: usize = 2;

/// How long a mode takes to come in or go out.
const FADE_SECONDS: f64 = 0.06;
/// How long the channels' relation is averaged over.
const RELATION_SECONDS: f64 = 0.045;
/// Sound below this has no direction worth keeping: it stays as recorded.
const BASS_HZ: [f64; 2] = [130.0, 260.0];

/// How far Backing vocals moves the two groups, in decibels.
const BACKING_RAISE_DB: f64 = 4.0;
const LEAD_LOWER_DB: f64 = -6.0;
/// The vocal range, with the slopes at its ends.
const VOCAL_LOW_HZ: [f64; 2] = [180.0, 320.0];
const VOCAL_HIGH_HZ: [f64; 2] = [7_000.0, 11_000.0];

/// Where the virtual speakers stand, in degrees from straight ahead.
const SIDES_AT: f64 = 65.0;
const AMBIENCE_AT: f64 = 125.0;
const SIDES_GAIN: f64 = 1.05;
const AMBIENCE_GAIN: f64 = 1.3;
const HEAD_RADIUS_M: f64 = 0.0875;
const SPEED_OF_SOUND: f64 = 343.0;

/// Early reflections: delay in milliseconds, degrees, gain. The mirrored
/// side uses its own delays so that the two never line up into an echo.
const REFLECTIONS: [[(f64, f64, f64); 4]; 2] = [
    [
        (11.3, 50.0, 0.17),
        (17.9, 100.0, 0.15),
        (26.3, 140.0, 0.12),
        (37.1, 80.0, 0.09),
    ],
    [
        (12.7, 50.0, 0.17),
        (19.7, 100.0, 0.15),
        (24.1, 140.0, 0.12),
        (34.9, 80.0, 0.09),
    ],
];
const REFLECTION_LOWPASS_HZ: f64 = 5_000.0;

/// Which modes are on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Modes {
    pub immersive: bool,
    pub backing_vocals: bool,
}

impl Modes {
    pub fn any(self) -> bool {
        self.immersive || self.backing_vocals
    }
}

fn smoothstep(from: f64, to: f64, x: f64) -> f64 {
    let t = ((x - from) / (to - from)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Moves `value` towards `target` by at most `step`.
fn approach(value: f64, target: f64, step: f64) -> f64 {
    if value < target {
        (value + step).min(target)
    } else {
        (value - step).max(target)
    }
}

/// Zero for a value far below hearing. A filter's tail otherwise shrinks
/// through silence into subnormal numbers, which processors compute slowly.
fn settled(value: f64) -> f64 {
    if value.abs() < 1e-30 { 0.0 } else { value }
}

type Complex = [f64; 2];

/// An in-place radix-2 transform, with its tables made once.
struct Fft {
    twiddles: Vec<Complex>,
    swaps: Vec<(u32, u32)>,
}

impl Fft {
    fn new(size: usize) -> Self {
        let bits = size.trailing_zeros();
        let swaps = (0..size as u32)
            .map(|i| (i, i.reverse_bits() >> (32 - bits)))
            .filter(|(i, j)| i < j)
            .collect();
        let twiddles = (0..size / 2)
            .map(|k| {
                let (sin, cos) = (-TAU * k as f64 / size as f64).sin_cos();
                [cos, sin]
            })
            .collect();
        Self { twiddles, swaps }
    }

    fn run(&self, data: &mut [Complex]) {
        for &(i, j) in &self.swaps {
            data.swap(i as usize, j as usize);
        }
        let mut half = 1;
        while half < data.len() {
            let stride = self.twiddles.len() / half;
            for block in data.chunks_exact_mut(half * 2) {
                let (low, high) = block.split_at_mut(half);
                for ((a, b), w) in low
                    .iter_mut()
                    .zip(high)
                    .zip(self.twiddles.iter().step_by(stride))
                {
                    let turned = [b[0] * w[0] - b[1] * w[1], b[0] * w[1] + b[1] * w[0]];
                    *b = [a[0] - turned[0], a[1] - turned[1]];
                    *a = [a[0] + turned[0], a[1] + turned[1]];
                }
            }
            half *= 2;
        }
    }
}

/// A circular delay line, long enough for whatever is read from it.
struct Delay {
    kept: Vec<f64>,
    at: usize,
}

impl Delay {
    fn new(longest: usize) -> Self {
        Self {
            kept: vec![0.0; (longest + 1).next_power_of_two()],
            at: 0,
        }
    }

    fn push(&mut self, sample: f64) {
        self.at = (self.at + 1) & (self.kept.len() - 1);
        self.kept[self.at] = sample;
    }

    fn read(&self, ago: usize) -> f64 {
        self.kept[self.at.wrapping_sub(ago) & (self.kept.len() - 1)]
    }

    fn clear(&mut self) {
        self.kept.fill(0.0);
    }
}

/// One ear's side of a sound's direction: its delay, and the head's shadow
/// as a first-order shelf (Brown and Duda's spherical head).
#[derive(Clone, Copy, Default)]
struct Ear {
    delay: usize,
    b0: f64,
    b1: f64,
    a1: f64,
    x1: f64,
    y1: f64,
}

impl Ear {
    fn run(&mut self, line: &Delay, base: usize) -> f64 {
        let x = line.read(base + self.delay);
        let y = settled(self.b0 * x + self.b1 * self.x1 - self.a1 * self.y1);
        self.x1 = x;
        self.y1 = y;
        y
    }

    fn clear(&mut self) {
        self.x1 = 0.0;
        self.y1 = 0.0;
    }
}

/// The near and the far ear for a sound `degrees` to one side. The pair
/// carries the sound's own power at every frequency, so placing a sound
/// moves it without changing its tone.
fn ears(degrees: f64, gain: f64, sample_rate: f64) -> [Ear; 2] {
    let angle = degrees.to_radians();
    let shelf = |incidence: f64| 1.05 + 0.95 * (incidence / 150f64.to_radians() * PI).cos();
    let travel = |incidence: f64| {
        let radii = if incidence < PI / 2.0 {
            1.0 - incidence.cos()
        } else {
            1.0 + incidence - PI / 2.0
        };
        radii * HEAD_RADIUS_M / SPEED_OF_SOUND
    };
    let incidence = [(angle - PI / 2.0).abs(), PI - (angle - PI / 2.0).abs()];
    let heights = incidence.map(shelf);
    let level = (2.0 / (heights[0].powi(2) + heights[1].powi(2))).sqrt();
    let corner = 2.0 * SPEED_OF_SOUND / HEAD_RADIUS_M;
    let k = 2.0 * sample_rate;
    [0, 1].map(|ear| {
        let high = heights[ear] * level;
        let a0 = k + corner;
        Ear {
            delay: ((travel(incidence[ear]) - travel(incidence[0])) * sample_rate).round() as usize,
            b0: gain * std::f64::consts::FRAC_1_SQRT_2 * (high * k + corner) / a0,
            b1: gain * std::f64::consts::FRAC_1_SQRT_2 * (corner - high * k) / a0,
            a1: (corner - k) / a0,
            ..Ear::default()
        }
    })
}

/// A reflection off a wall to one side.
struct Reflection {
    delay: usize,
    ears: [Ear; 2],
}

/// Places the layers around the listener.
struct Room {
    sides: [Delay; 2],
    ambience: [Delay; 2],
    walls: [Delay; 2],
    /// The one-pole lowpass in front of `walls`.
    dulled: [f64; 2],
    dulling: f64,
    side_ears: [[Ear; 2]; 2],
    ambience_ears: [[Ear; 2]; 2],
    /// The ambience arrives after the rest, and not together on both sides.
    ambience_late: [usize; 2],
    reflections: [[Reflection; 4]; 2],
}

impl Room {
    fn new(sample_rate: f64) -> Self {
        let samples = |ms: f64| (ms / 1000.0 * sample_rate).round() as usize;
        let line = |ms: f64| [Delay::new(samples(ms)), Delay::new(samples(ms))];
        Self {
            sides: line(2.0),
            ambience: line(16.0),
            walls: line(40.0),
            dulled: [0.0; 2],
            dulling: 1.0 - (-TAU * REFLECTION_LOWPASS_HZ / sample_rate).exp(),
            side_ears: [ears(SIDES_AT, SIDES_GAIN, sample_rate); 2],
            ambience_ears: [ears(AMBIENCE_AT, AMBIENCE_GAIN, sample_rate); 2],
            ambience_late: [samples(7.1), samples(9.7)],
            reflections: REFLECTIONS.map(|side| {
                side.map(|(ms, degrees, gain)| Reflection {
                    delay: samples(ms),
                    ears: ears(degrees, gain, sample_rate),
                })
            }),
        }
    }

    fn clear(&mut self) {
        for line in [&mut self.sides, &mut self.ambience, &mut self.walls] {
            line.iter_mut().for_each(Delay::clear);
        }
        self.dulled = [0.0; 2];
        for pair in self.side_ears.iter_mut().chain(&mut self.ambience_ears) {
            pair.iter_mut().for_each(Ear::clear);
        }
        for reflection in self.reflections.iter_mut().flatten() {
            reflection.ears.iter_mut().for_each(Ear::clear);
        }
    }

    fn run(&mut self, layers: &[[f64; 2]; LAYERS]) -> [f64; 2] {
        let mut out = layers[CENTRE];
        for side in 0..2 {
            let far = 1 - side;
            self.sides[side].push(layers[SIDES][side]);
            self.ambience[side].push(layers[AMBIENCE][side]);
            let sounding = layers[CENTRE][side] * 0.6 + layers[SIDES][side];
            self.dulled[side] =
                settled(self.dulled[side] + self.dulling * (sounding - self.dulled[side]));
            self.walls[side].push(self.dulled[side]);

            let [near_ear, far_ear] = &mut self.side_ears[side];
            out[side] += near_ear.run(&self.sides[side], 0);
            out[far] += far_ear.run(&self.sides[side], 0);

            let late = self.ambience_late[side];
            let [near_ear, far_ear] = &mut self.ambience_ears[side];
            out[side] += near_ear.run(&self.ambience[side], late);
            out[far] += far_ear.run(&self.ambience[side], late);

            for reflection in &mut self.reflections[side] {
                let [near_ear, far_ear] = &mut reflection.ears;
                out[side] += near_ear.run(&self.walls[side], reflection.delay);
                out[far] += far_ear.run(&self.walls[side], reflection.delay);
            }
        }
        out
    }
}

/// What is known about one frequency.
#[derive(Clone, Copy, Default)]
struct Bin {
    left_power: f64,
    right_power: f64,
    cross: Complex,
    /// How much of the sound here may leave the centre: none in the bass.
    placeable: f64,
    /// How much of Backing vocals applies here.
    vocal: f64,
}

/// The stage itself. Allocates only in `new`.
pub struct Immersion {
    size: usize,
    hop: usize,
    fft: Fft,
    window: Vec<f64>,
    bins: Vec<Bin>,
    /// How much of the relation between the channels each hop renews.
    renewal: f64,
    /// The last `size` frames, circular.
    input: Vec<[f64; 2]>,
    /// Each layer's sound being added up, circular, in step with `input`.
    output: Vec<[[f64; 2]; LAYERS]>,
    at: usize,
    /// Frames heard since the last clear, up to when the output is complete.
    heard: usize,
    spectrum: Vec<Complex>,
    layers: [Vec<Complex>; LAYERS],
    room: Room,
    step: f64,
    /// 0 plays the untouched signal, 1 the processed one.
    wet: f64,
    immersive: f64,
    backing: f64,
}

impl Immersion {
    pub fn new(sample_rate: f64) -> Self {
        // The same stretch of time at every rate.
        let size = ((2048.0 * sample_rate / 44_100.0) as usize)
            .next_power_of_two()
            .clamp(256, 16_384);
        let hop = size / OVERLAP;
        let hz = |bin: usize| bin as f64 * sample_rate / size as f64;
        Self {
            size,
            hop,
            fft: Fft::new(size),
            window: (0..size)
                .map(|i| (PI * i as f64 / size as f64).sin())
                .collect(),
            bins: (0..=size / 2)
                .map(|bin| Bin {
                    placeable: smoothstep(BASS_HZ[0], BASS_HZ[1], hz(bin)),
                    vocal: smoothstep(VOCAL_LOW_HZ[0], VOCAL_LOW_HZ[1], hz(bin))
                        * (1.0 - smoothstep(VOCAL_HIGH_HZ[0], VOCAL_HIGH_HZ[1], hz(bin))),
                    ..Bin::default()
                })
                .collect(),
            renewal: 1.0 - (-(hop as f64) / (RELATION_SECONDS * sample_rate)).exp(),
            input: vec![[0.0; 2]; size],
            output: vec![[[0.0; 2]; LAYERS]; size],
            at: 0,
            heard: 0,
            spectrum: vec![[0.0; 2]; size],
            layers: std::array::from_fn(|_| vec![[0.0; 2]; size]),
            room: Room::new(sample_rate),
            step: 1.0 / (FADE_SECONDS * sample_rate),
            wet: 0.0,
            immersive: 0.0,
            backing: 0.0,
        }
    }

    /// Forgets the signal, as after a seek.
    pub fn reset(&mut self) {
        self.input.fill([0.0; 2]);
        self.output.fill([[0.0; 2]; LAYERS]);
        for bin in &mut self.bins {
            bin.left_power = 0.0;
            bin.right_power = 0.0;
            bin.cross = [0.0; 2];
        }
        self.at = 0;
        self.heard = 0;
        self.room.clear();
        self.wet = 0.0;
    }

    /// Runs interleaved stereo samples through the modes, in place.
    pub fn process(&mut self, samples: &mut [f64], modes: Modes) {
        if !modes.any() && self.wet == 0.0 {
            if self.heard > 0 {
                self.reset();
            }
            return;
        }
        if self.wet == 0.0 {
            // Nothing processed is heard yet, so there is nothing to fade.
            self.immersive = f64::from(u8::from(modes.immersive));
            self.backing = f64::from(u8::from(modes.backing_vocals));
        }
        for frame in samples.as_chunks_mut::<2>().0 {
            // On the way out the modes hold still under the crossfade.
            if modes.any() {
                if self.immersive == 0.0 && modes.immersive {
                    // What it held is from when the mode was last on.
                    self.room.clear();
                }
                let towards = |on| f64::from(u8::from(on));
                self.immersive = approach(self.immersive, towards(modes.immersive), self.step);
                self.backing = approach(self.backing, towards(modes.backing_vocals), self.step);
            }
            let ready = self.heard >= self.size;
            let target = f64::from(u8::from(modes.any() && ready));
            self.wet = approach(self.wet, target, self.step);

            let layers = std::mem::take(&mut self.output[self.at]);
            self.input[self.at] = *frame;
            self.at = (self.at + 1) % self.size;
            self.heard = (self.heard + 1).min(self.size);
            if self.at.is_multiple_of(self.hop) {
                self.split();
            }

            let flat = [0, 1].map(|ear| layers.iter().map(|layer| layer[ear]).sum::<f64>());
            let placed = if self.immersive > 0.0 {
                self.room.run(&layers)
            } else {
                flat
            };
            for ear in 0..2 {
                let processed = flat[ear] + (placed[ear] - flat[ear]) * self.immersive;
                frame[ear] += (processed - frame[ear]) * self.wet;
            }
        }
    }

    /// Splits the last `size` frames into layers and adds them to the output.
    fn split(&mut self) {
        let size = self.size;
        // Both channels are real, so one transform carries the two.
        for (i, (slot, window)) in self.spectrum.iter_mut().zip(&self.window).enumerate() {
            let frame = self.input[(self.at + i) % size];
            *slot = [frame[0] * window, frame[1] * window];
        }
        self.fft.run(&mut self.spectrum);

        let raise = 10f64.powf(BACKING_RAISE_DB / 20.0);
        let lower = 10f64.powf(LEAD_LOWER_DB / 20.0);
        for (k, bin) in self.bins.iter_mut().enumerate() {
            let mirror = (size - k) % size;
            let (z, m) = (self.spectrum[k], self.spectrum[mirror]);
            let left = [(z[0] + m[0]) / 2.0, (z[1] - m[1]) / 2.0];
            let right = [(z[1] + m[1]) / 2.0, (m[0] - z[0]) / 2.0];

            let renew = |old: &mut f64, new: f64| {
                *old = settled(*old + self.renewal * (new - *old));
            };
            renew(&mut bin.left_power, left[0].powi(2) + left[1].powi(2));
            renew(&mut bin.right_power, right[0].powi(2) + right[1].powi(2));
            renew(&mut bin.cross[0], left[0] * right[0] + left[1] * right[1]);
            renew(&mut bin.cross[1], left[1] * right[0] - left[0] * right[1]);

            let power = bin.left_power + bin.right_power;
            // 1 when both channels hold the same sound at the same level.
            let sameness = 2.0 * bin.cross[0] / (power + 1e-18);
            // 1 when they hold the same sound at any level.
            let relation = (bin.cross[0].powi(2) + bin.cross[1].powi(2)).sqrt()
                / ((bin.left_power * bin.right_power).sqrt() + 1e-18);
            // A sound in one channel alone is panned, not ambient.
            let shared = 2.0 * bin.left_power.min(bin.right_power) / (power + 1e-18);
            let off_centre = 1.0 - smoothstep(0.72, 0.96, sameness);
            let ambient = off_centre
                * (1.0 - smoothstep(0.45, 0.9, relation))
                * smoothstep(0.05, 0.3, shared);

            let backing = lower + (raise - lower) * off_centre;
            let gain = 1.0 + (backing - 1.0) * bin.vocal * self.backing;
            let mut shares = [0.0; LAYERS];
            shares[AMBIENCE] = ambient * bin.placeable;
            shares[SIDES] = (off_centre - ambient) * bin.placeable;
            shares[CENTRE] = 1.0 - shares[SIDES] - shares[AMBIENCE];
            // The same share of both channels is the same share of the pair.
            // Swapping the parts turns the forward transform into the inverse.
            for (layer, share) in self.layers.iter_mut().zip(shares) {
                let share = share * gain;
                layer[k] = [z[1] * share, z[0] * share];
                layer[mirror] = [m[1] * share, m[0] * share];
            }
        }

        for (index, layer) in self.layers.iter_mut().enumerate() {
            self.fft.run(layer);
            for (i, (value, window)) in layer.iter().zip(&self.window).enumerate() {
                let scale = window / (size as f64 * OVERLAP_GAIN);
                let sum = &mut self.output[(self.at + i) % size][index];
                sum[0] += value[1] * scale;
                sum[1] += value[0] * scale;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: f64 = 44_100.0;
    const IMMERSIVE: Modes = Modes {
        immersive: true,
        backing_vocals: false,
    };
    const BACKING: Modes = Modes {
        immersive: false,
        backing_vocals: true,
    };

    fn tone(hz: f64, gains: [f64; 2], frames: usize) -> Vec<f64> {
        (0..frames)
            .flat_map(|i| {
                let sample = 0.25 * (TAU * hz * i as f64 / RATE).sin();
                [sample * gains[0], sample * gains[1]]
            })
            .collect()
    }

    /// Unrelated noise in each channel, the same on every run.
    fn noise(frames: usize) -> Vec<f64> {
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        (0..frames * 2)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state as f64 / u64::MAX as f64 - 0.5) * 0.3
            })
            .collect()
    }

    /// Plays in packets as uneven as a decoder's.
    fn play(stage: &mut Immersion, samples: &[f64], modes: Modes) -> Vec<f64> {
        let mut out = samples.to_vec();
        let mut rest = &mut out[..];
        for frames in [441, 1152, 7, 960].into_iter().cycle() {
            let (now, later) = rest.split_at_mut((frames * 2).min(rest.len()));
            stage.process(now, modes);
            rest = later;
            if rest.is_empty() {
                break;
            }
        }
        out
    }

    fn level_db(samples: &[f64], channel: usize) -> f64 {
        let settled = &samples[samples.len() / 2..];
        let power: f64 = settled.iter().skip(channel).step_by(2).map(|s| s * s).sum();
        10.0 * (power / (settled.len() / 2) as f64).log10()
    }

    #[test]
    fn with_both_modes_off_the_sound_is_untouched() {
        let original = noise(8192);
        let mut stage = Immersion::new(RATE);
        assert_eq!(play(&mut stage, &original, Modes::default()), original);
    }

    #[test]
    fn the_layers_add_up_to_the_recording() {
        let original = noise(16_384);
        let mut stage = Immersion::new(RATE);
        // Nothing is placed or raised, only taken apart and put together.
        let mut out = Vec::new();
        for frame in original.as_chunks::<2>().0 {
            let layers = std::mem::take(&mut stage.output[stage.at]);
            stage.input[stage.at] = *frame;
            stage.at = (stage.at + 1) % stage.size;
            if stage.at.is_multiple_of(stage.hop) {
                stage.split();
            }
            out.extend([0, 1].map(|ear| layers.iter().map(|layer| layer[ear]).sum::<f64>()));
        }
        let late = stage.size * 2;
        for (i, (got, wanted)) in out[late * 2..].iter().zip(&original[late..]).enumerate() {
            assert!((got - wanted).abs() < 1e-9, "{i}: {got} for {wanted}");
        }
    }

    #[test]
    fn backing_vocals_raises_the_sides_and_lowers_the_middle() {
        for (gains, wanted) in [
            ([1.0, 1.0], LEAD_LOWER_DB),
            ([1.0, 0.2], BACKING_RAISE_DB),
            ([0.0, 1.0], BACKING_RAISE_DB),
        ] {
            let original = tone(1000.0, gains, 32_768);
            let out = play(&mut Immersion::new(RATE), &original, BACKING);
            for channel in 0..2 {
                if gains[channel] > 0.0 {
                    let moved = level_db(&out, channel) - level_db(&original, channel);
                    assert!((moved - wanted).abs() < 0.3, "{gains:?} moved {moved:.1}");
                }
            }
        }
        // The bass is not a voice, wherever it is.
        let original = tone(70.0, [1.0, 1.0], 32_768);
        let out = play(&mut Immersion::new(RATE), &original, BACKING);
        assert!((level_db(&out, 0) - level_db(&original, 0)).abs() < 0.2);
    }

    #[test]
    fn immersive_brings_a_one_sided_sound_to_both_ears_later_and_quieter() {
        // Noise, since a lone tone's level depends on how its reflections meet.
        let mut original = noise(65_536);
        original
            .iter_mut()
            .skip(1)
            .step_by(2)
            .for_each(|s| *s = 0.0);
        let out = play(&mut Immersion::new(RATE), &original, IMMERSIVE);
        let difference = level_db(&out, 0) - level_db(&out, 1);
        assert!((2.0..15.0).contains(&difference), "{difference:.1} dB");
        let [near, far] = ears(SIDES_AT, 1.0, RATE);
        assert_eq!(near.delay, 0);
        let milliseconds = far.delay as f64 / RATE * 1000.0;
        assert!((0.4..0.7).contains(&milliseconds), "{milliseconds:.2} ms");
    }

    #[test]
    fn immersive_keeps_about_the_same_loudness() {
        for original in [noise(65_536), tone(1000.0, [1.0, 1.0], 65_536)] {
            let out = play(&mut Immersion::new(RATE), &original, IMMERSIVE);
            for channel in 0..2 {
                let moved = level_db(&out, channel) - level_db(&original, channel);
                assert!(moved.abs() < 2.5, "moved {moved:.1} dB");
            }
        }
    }

    /// A slow tone changes little from one sample to the next, so a click
    /// stands out as a step.
    #[test]
    fn switching_modes_and_seeking_never_click_or_go_silent() {
        let original = tone(200.0, [1.0, 1.0], 8192);
        let mut stage = Immersion::new(RATE);
        let both = Modes {
            immersive: true,
            backing_vocals: true,
        };
        let mut out = Vec::new();
        // Whole cycles would be needed to join the pieces, so play one tone.
        let long = tone(200.0, [1.0, 1.0], 8192 * 6);
        for (piece, modes) in long.chunks(original.len()).zip([
            Modes::default(),
            IMMERSIVE,
            both,
            BACKING,
            Modes::default(),
            IMMERSIVE,
        ]) {
            out.extend(play(&mut stage, piece, modes));
        }
        let left: Vec<f64> = out.iter().step_by(2).copied().collect();
        let step = left
            .windows(2)
            .map(|pair| (pair[1] - pair[0]).abs())
            .fold(0.0, f64::max);
        assert!(step < 0.02, "a step of {step:.3}");
        for (i, cycle) in left.chunks_exact(441).enumerate() {
            let peak = cycle.iter().fold(0.0_f64, |peak, s| peak.max(s.abs()));
            assert!(peak > 0.02, "silent at {i}: {peak:.3}");
        }

        stage.reset();
        let after = play(&mut stage, &original[..512], IMMERSIVE);
        assert_eq!(after, original[..512], "plays at once after a seek");
    }

    #[test]
    fn silence_leaves_nothing_behind_to_compute() {
        let mut stage = Immersion::new(RATE);
        let both = Modes {
            immersive: true,
            backing_vocals: true,
        };
        play(&mut stage, &noise(16_384), both);
        let out = play(&mut stage, &vec![0.0; 44_100 * 2 * 8], both);
        assert_eq!(out[out.len() - 2..], [0.0, 0.0]);
        assert_eq!(stage.room.dulled, [0.0; 2]);
        assert!(stage.bins.iter().all(|bin| {
            [bin.left_power, bin.right_power, bin.cross[0], bin.cross[1]]
                .iter()
                .all(|kept| *kept == 0.0 || kept.is_normal())
        }));
        let ears = stage.room.side_ears.iter().flatten();
        assert!(ears.clone().all(|ear| ear.y1 == 0.0));
    }

    #[test]
    fn every_sample_rate_stays_finite() {
        for rate in [8_000.0, 44_100.0, 48_000.0, 96_000.0, 192_000.0] {
            let out = play(
                &mut Immersion::new(rate),
                &noise(40_000),
                Modes {
                    immersive: true,
                    backing_vocals: true,
                },
            );
            assert!(out.iter().all(|s| s.is_finite() && s.abs() < 2.0), "{rate}");
        }
    }
}

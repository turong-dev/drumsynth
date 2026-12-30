//! First-order antiderivative-antialiased (ADAA) waveshaper.
//!
//! A float-native alternative to the vendored `warps::Modulator` in the
//! mi-drum strip, built to the same parameter surface so the two can be
//! swapped at runtime and measured against each other in one bench pass.
//!
//! # Why this exists
//!
//! Measured on hardware, the Warps stage costs **82,183 cycles per track per
//! 32-sample block** at the shipped default algorithm — 2,568 cycles per
//! sample — and **43,952** even with the cheapest algorithm it has. Six
//! tracks of it is 290% of the per-block budget on its own.
//!
//! Almost none of that is the sound. Three things make it expensive, and all
//! three are properties of Warps being a *module* rather than a strip stage:
//!
//! 1. **It oversamples 6x unconditionally.** Two 6x upsamplers and one
//!    downsampler, 48-tap polyphase, which is `3 * 48 = 144` multiply-
//!    accumulates per sample before any cross-modulation happens. It runs
//!    even for `ALGORITHM_XFADE`, which is linear and generates nothing to
//!    alias.
//! 2. **It is a 16-bit module.** `Modulator::Process` takes and returns
//!    `ShortFrame`, so the shim round-trips `f32 -> int16 -> f32` per sample
//!    per channel — cycles spent, and a 32-bit signal path quantised to 16
//!    bits, to model an ADC and a DAC that are not there.
//! 3. **It assumes a whole CPU.** One stereo pair at 96 kHz on an STM32F4
//!    with nothing else running, against six instances at 48 kHz sharing a
//!    core with MIDI, USB and the sequencer.
//!
//! # How ADAA replaces the oversampling
//!
//! Oversampling is not doing anything audible; it is there so the
//! nonlinearity's harmonics have somewhere to go other than folding back down
//! the spectrum. First-order ADAA buys the same thing analytically. For a
//! memoryless nonlinearity `f` with antiderivative `F`:
//!
//! ```text
//!            F(x[n]) - F(x[n-1])
//!     y[n] = -------------------
//!              x[n] - x[n-1]
//! ```
//!
//! which is the average of `f` over the segment between consecutive samples
//! rather than its instantaneous value — a one-sample box filter applied
//! before the sampling, where it still helps. It suppresses aliasing by
//! roughly what 2-4x oversampling gets, for one extra `F` evaluation (the
//! previous one is cached), a subtract and a divide. No sample rate
//! conversion at all, so the 144 MACs/sample go away entirely.
//!
//! Two caveats, both handled below. The quotient is `0/0` when consecutive
//! samples are equal and loses precision when they are merely close, so under
//! [`ADAA_EPS`] it falls back to evaluating `f` at the midpoint. And it is
//! *first* order: it does not remove aliasing, it attenuates it. For
//! percussion through a stage mixed at `SHAPE.MIX = 0.35` that is a different
//! trade than for a sustained tone, which is the trade this stage is for.
//!
//! # Choosing nonlinearities that are cheap to integrate
//!
//! ADAA is only cheap if `F` is. That rules some shapes out: the Padé tanh in
//! [`fast::soft_clip`] integrates to a logarithm, which is exactly the kind of
//! libm call in an audio path this engine has been paying for elsewhere. The
//! two here were picked for their antiderivatives:
//!
//! - **Cubic soft clip**, `x - x³/3`, flat at `±2/3`. Polynomial, so `F` is
//!   polynomial: `x²/2 - x⁴/12`, and a line beyond the knee.
//! - **Sine folder**, `sin(πx)`. `F` is `-cos(πx)/π`, and this engine already
//!   has a quarter-wave sine table — so `F` is the same table lookup as `f`,
//!   a quarter turn along. [`fast::sin_turns`] costs one interpolation.
//!
//! Ring modulation is not a one-dimensional memoryless nonlinearity, so ADAA
//! does not apply to it. It aliases only when its inputs carry content above
//! `fs/4`, so the modulator gets a one-pole low-pass instead — three
//! operations in place of 144.

use super::fast;
use super::filter::{cutoff_coeff, OnePoleLp};

/// Below this separation between consecutive samples, the ADAA difference
/// quotient is replaced by evaluating the nonlinearity at the midpoint.
///
/// The quotient is `0/0` at `dx == 0` and loses significance long before
/// that: `F(x) - F(x_prev)` is a subtraction of two nearly equal `f32`, so
/// the numerator's relative error grows as the denominator shrinks. `1e-4`
/// is well above where that bites in `f32` and well below a step size any
/// real signal spends time at, so the fallback fires on silence and on the
/// flat part of a clipped waveform, which is where it is also exactly right.
const ADAA_EPS: f32 = 1.0e-4;

/// Keeps the argument handed to [`fast::sin_turns`] positive.
///
/// `sin_turns` wraps its input with a truncating cast, which is correct for
/// positive arguments and *not* for negative ones — `-0.3` truncates to `0`
/// and leaves a negative phase that walks off the end of the quarter-wave
/// table. A whole number of turns changes nothing about the sine, so biasing
/// by 16 costs one add and makes every input this stage can produce safe.
const SIN_BIAS: f32 = 16.0;

/// Maximum input gain into the saturator at full drive.
const MAX_DRIVE_GAIN: f32 = 8.0;

/// How many times the folder wraps at full timbre.
const MAX_FOLD_DEPTH: f32 = 4.0;

/// One first-order ADAA state: the previous input and the previous `F`.
///
/// `F(x_prev)` is cached rather than recomputed, which halves the number of
/// antiderivative evaluations — the whole technique costs one `F` per sample,
/// not two.
#[derive(Clone, Copy, Default)]
struct Adaa1 {
    x_prev: f32,
    big_f_prev: f32,
}

impl Adaa1 {
    #[inline(always)]
    fn tick(&mut self, x: f32, f: impl Fn(f32) -> f32, big_f: impl Fn(f32) -> f32) -> f32 {
        let big_f_x = big_f(x);
        let dx = x - self.x_prev;
        // `abs` rather than `libm::fabsf`: this is a sign-bit mask the
        // compiler emits as `vabs`, not a call.
        let y = if (if dx < 0.0 { -dx } else { dx }) < ADAA_EPS {
            f(0.5 * (x + self.x_prev))
        } else {
            (big_f_x - self.big_f_prev) / dx
        };
        self.x_prev = x;
        self.big_f_prev = big_f_x;
        y
    }

    #[inline]
    fn reset(&mut self) {
        self.x_prev = 0.0;
        self.big_f_prev = 0.0;
    }
}

/// Cubic soft clip: `x - x³/3`, saturating to `±2/3`.
#[inline(always)]
fn clip3(x: f32) -> f32 {
    if x <= -1.0 {
        -2.0 / 3.0
    } else if x >= 1.0 {
        2.0 / 3.0
    } else {
        x - x * x * x * (1.0 / 3.0)
    }
}

/// Antiderivative of [`clip3`].
///
/// Even, because `clip3` is odd. Inside the knee it is `x²/2 - x⁴/12`;
/// outside, `clip3` is constant so its integral is the line `|x|·2/3 - 1/4`,
/// where `-1/4` is the constant that makes the two pieces meet at `|x| = 1`.
#[inline(always)]
fn clip3_int(x: f32) -> f32 {
    let a = if x < 0.0 { -x } else { x };
    if a >= 1.0 {
        a * (2.0 / 3.0) - 0.25
    } else {
        let x2 = x * x;
        x2 * 0.5 - x2 * x2 * (1.0 / 12.0)
    }
}

/// Sine wavefolder: `sin(πx)`.
#[inline(always)]
fn fold(x: f32) -> f32 {
    fast::sin_turns(0.5 * x + SIN_BIAS)
}

/// Antiderivative of [`fold`]: `-cos(πx)/π`.
///
/// `cos(θ) = sin(θ + π/2)`, and `sin_turns` takes turns, so the quarter turn
/// is a `+0.25` on the argument: the same table lookup as [`fold`], offset.
#[inline(always)]
fn fold_int(x: f32) -> f32 {
    -fast::sin_turns(0.5 * x + SIN_BIAS + 0.25) * core::f32::consts::FRAC_1_PI
}

/// Dead zone of the diode model: below this the diode does not conduct.
const DIODE_KNEE: f32 = 0.667;

/// Combined scale of Warps' diode approximation.
///
/// Upstream writes it as `dead_zone += fabs(dead_zone)` — a branchless
/// `max(d, 0) * 2` — then squares, then scales by `0.0432476...`. Squaring the
/// doubled value is `4x`, so the whole thing is `4 * 0.0432476` applied to
/// `max(|x| - knee, 0)²`. Folded into one constant here because the
/// antiderivative needs the closed form anyway.
const DIODE_SCALE: f32 = 0.173_190_63;

/// Diode ring-modulator nonlinearity, after Julian Parker (DAFx-11) — the
/// model Warps uses for `ALGORITHM_ANALOG_RING_MODULATION`.
///
/// Zero inside the dead zone, quadratic outside, odd overall. Kept because it
/// is the one piece of Warps' character that is genuinely cheap: no table, no
/// transcendental, and a cubic antiderivative.
#[inline(always)]
fn diode(x: f32) -> f32 {
    let a = (if x < 0.0 { -x } else { x }) - DIODE_KNEE;
    if a <= 0.0 {
        0.0
    } else {
        let m = DIODE_SCALE * a * a;
        if x < 0.0 {
            -m
        } else {
            m
        }
    }
}

/// Antiderivative of [`diode`]. Even, because `diode` is odd.
#[inline(always)]
fn diode_int(x: f32) -> f32 {
    let a = (if x < 0.0 { -x } else { x }) - DIODE_KNEE;
    if a <= 0.0 {
        0.0
    } else {
        DIODE_SCALE * a * a * a * (1.0 / 3.0)
    }
}

/// The shaping algorithms, in the order the `algorithm` parameter sweeps
/// them. Adjacent entries are crossfaded, as Warps does with its own table.
///
/// # This does not line up with Warps, and that matters for A/B
///
/// Warps dispatches on `min(algorithm * 8, 5.999)` across **six** table
/// entries; this sweeps **three**. So the same `SHAPE.ALG` value selects
/// different things in the two stages — at 0.5, Warps is running
/// `XOR + COMPARATOR` while this is running the sine fold. Any comparison
/// made by setting one param and swapping the stage underneath is therefore
/// comparing two *different effects*, not two implementations of one, and a
/// render A/B at a fixed param value will mislead you in whichever direction
/// the algorithms happen to differ.
///
/// Matching them needs a per-stage param value, or a common algorithm map
/// both stages are driven from. Until that exists, compare at `algorithm =
/// 0.0`, where both are at the crossfade end of their tables and the stages
/// are doing the nearest thing to the same job.
const ALGORITHM_COUNT: usize = 4;

/// A two-input waveshaping stage: ADAA saturation, ADAA folding, and ring
/// modulation, with the parameter surface of the Warps stage it replaces.
///
/// All three algorithms are evaluated every sample and the selected pair
/// blended, rather than evaluating only the pair in use. That costs more than
/// Warps' dispatch does, and it is still cheap: it keeps every ADAA state
/// advancing on a continuous input, so moving the algorithm knob cannot click
/// on a stale `x_prev`. Buying continuity with arithmetic is the right way
/// round at these magnitudes.
pub struct Shaper {
    bypass: bool,
    /// Blend position across [`ALGORITHM_COUNT`], pre-scaled.
    algorithm: f32,
    timbre: f32,
    /// Input gain into the saturators, derived from `drive` at control rate.
    drive_gain: f32,

    // Everything below is derived from the three above by [`Self::derive`],
    // at control rate, so neither the block path nor the per-sample one
    // recomputes it. `fade_m`/`fade_c` are the two table lookups that made a
    // one-sample `process_dual` call cost more than the sample it shaped.
    /// How many times the folder wraps, from `timbre`.
    fold_depth: f32,
    /// Diode ring input gain, from `timbre`.
    diode_gain: f32,
    /// Equal-power crossfade gains, from `timbre`.
    fade_m: f32,
    fade_c: f32,
    /// Which two algorithms are being blended, and how far between them.
    idx: usize,
    frac: f32,

    sat_carrier: Adaa1,
    sat_modulator: Adaa1,
    folder: Adaa1,
    /// The diode ring runs two nonlinearities, on the sum and the difference
    /// of the two inputs, so it needs an ADAA state for each.
    diode_sum: Adaa1,
    diode_diff: Adaa1,
    /// Band-limits the modulator so the ring-modulation product stays under
    /// Nyquist. This is the substitute for oversampling on the one algorithm
    /// ADAA cannot cover.
    mod_lp: OnePoleLp,
}

impl Shaper {
    /// `sample_rate` fixes the modulator band-limit at `fs/4`, which is the
    /// bound that keeps a product of two signals inside Nyquist.
    pub fn new(sample_rate: f32) -> Self {
        let mod_lp = OnePoleLp::new(cutoff_coeff(sample_rate * 0.25, sample_rate));
        let mut s = Self {
            bypass: false,
            algorithm: 0.0,
            timbre: 0.5,
            drive_gain: 1.0,
            fold_depth: 0.0,
            diode_gain: 0.0,
            fade_m: 0.0,
            fade_c: 0.0,
            idx: 0,
            frac: 0.0,
            sat_carrier: Adaa1::default(),
            sat_modulator: Adaa1::default(),
            folder: Adaa1::default(),
            diode_sum: Adaa1::default(),
            diode_diff: Adaa1::default(),
            mod_lp,
        };
        s.derive();
        s
    }

    /// Recompute everything the audio path reads that only changes when a
    /// parameter does.
    ///
    /// Called from [`Self::new`] and [`Self::set_parameters`] rather than
    /// from either audio entry point, so the two can never disagree about what
    /// a given `(algorithm, timbre, drive)` means, and so a caller that sets
    /// parameters once per block does not pay for the table lookups again per
    /// sample.
    fn derive(&mut self) {
        let timbre = self.timbre;
        self.fold_depth = 1.0 + timbre * MAX_FOLD_DEPTH;
        // Upstream's `4 + parameter * 24`.
        self.diode_gain = 4.0 + timbre * 24.0;
        self.fade_m = fast::sin_turns(0.25 * timbre);
        self.fade_c = fast::sin_turns(0.25 + 0.25 * timbre);
        self.idx = self.algorithm as usize;
        self.frac = self.algorithm - self.idx as f32;
    }

    /// Bypass detent, matching `warps::Modulator::set_bypass`: the carrier
    /// passes through untouched and the aux tap carries the modulator.
    ///
    /// Clear the ADAA states on the edge into bypass. [`Self::process_dual`]
    /// returns before it runs them, so leaving them alone freezes `x_prev` and
    /// `F_prev` at the last pre-bypass sample — and releasing bypass then
    /// differences the first engaged sample against a stale input rather than
    /// against the sample before it. Measured on a 0.02 transient after a full
    /// -0.9 note: the first sample out was **-0.30, sign-flipped and 15x too
    /// loud**, a 30 dB step, and the second was still 8x out. Warps' bypass had
    /// no memory to go stale and could not do this, so it is a regression the
    /// replacement introduced rather than one it inherited.
    ///
    /// Control rate, so clearing costs nothing on the audio path, and a fresh
    /// stage is already at zero — so this only fires on a real transition. What
    /// the first engaged sample produces is then `f(x/2)` from the `dx < eps`
    /// fallback against a zeroed `x_prev`, which for every nonlinearity here is
    /// within rounding of `f(x)` at the levels this stage runs at.
    #[inline]
    pub fn set_bypass(&mut self, bypass: bool) {
        if bypass && !self.bypass {
            self.reset();
        }
        self.bypass = bypass;
    }

    /// Control-rate parameters, mirroring the Warps call this replaces.
    ///
    /// `drive` arrives already remapped by the strip onto `0.50..1.00` (see
    /// `shaper_drive_from_param`), so the usable span is the top half; it maps
    /// linearly onto an input gain of `1.0..`[`MAX_DRIVE_GAIN`]. Warps' own
    /// `carrier_shape` and `note` arguments have no analogue here: the strip
    /// pinned `Carrier::External` permanently, which left `note` unread.
    #[inline]
    pub fn set_parameters(&mut self, algorithm: f32, timbre: f32, drive: f32) {
        let a = algorithm.clamp(0.0, 1.0);
        // Scaled so the top of the knob lands *on* the last algorithm rather
        // than a hair below it, and clamped off the end so the integral part
        // can always index `i + 1`.
        self.algorithm = (a * (ALGORITHM_COUNT - 1) as f32).min(ALGORITHM_COUNT as f32 - 1.001);
        self.timbre = timbre.clamp(0.0, 1.0);
        let d = ((drive.clamp(0.0, 1.0) - 0.5) * 2.0).clamp(0.0, 1.0);
        self.drive_gain = 1.0 + d * (MAX_DRIVE_GAIN - 1.0);
        self.derive();
    }

    /// Clear every filter and ADAA state. The strip calls this when a voice
    /// is reset, so a new note does not inherit the previous one's `x_prev`.
    pub fn reset(&mut self) {
        self.sat_carrier.reset();
        self.sat_modulator.reset();
        self.folder.reset();
        self.diode_sum.reset();
        self.diode_diff.reset();
        self.mod_lp.reset();
    }

    /// One sample of the stage: the shaped carrier and the aux tap.
    ///
    /// The single body both entry points run, so the block path and the
    /// per-sample one cannot drift apart.
    #[inline(always)]
    fn shape(&mut self, carrier: f32, modulator: f32) -> (f32, f32) {
        let gain = self.drive_gain;
        // Both inputs through their own ADAA saturator, which is where the
        // drive character comes from and what feeds the aux tap.
        let c = self.sat_carrier.tick(carrier * gain, clip3, clip3_int);
        let m = self.sat_modulator.tick(modulator * gain, clip3, clip3_int);

        let aux = (c + m) * 0.5;

        // 0: crossfade. Linear in the signals, so it generates nothing
        //    to alias and needs no antialiasing treatment at all.
        let xfade = c * self.fade_c + m * self.fade_m;

        // 1: fold. The violent one, and the reason ADAA is here.
        //
        // Trimmed to the saturator's own ceiling. `fold` is a sine, so it
        // leaves full scale whatever goes in, while `clip3` tops out at
        // 2/3 — without this the fold position is ~3.5 dB louder than the
        // crossfade either side of it and the algorithm knob is a volume
        // control. Measured against Warps at `SHAPE.DRV` 0.9 and
        // `SHAPE.MIX` 1.0, the untrimmed version clipped at full scale
        // where Warps peaked at 0.21.
        let folded = self.folder.tick(c * self.fold_depth, fold, fold_int) * (2.0 / 3.0);

        // 2: analog ring. Warps' diode model, through ADAA on both
        //    halves. The gain into the diodes is what `timbre` drives here,
        //    as it does upstream, and `soft_clip` catches the top the way
        //    Warps' `SoftLimit` does — the same Padé tanh, division-free.
        let c2 = c * 2.0;
        let d = self.diode_sum.tick(m + c2, diode, diode_int)
            + self.diode_diff.tick(m - c2, diode, diode_int);
        let analog_ring = fast::soft_clip(d * self.diode_gain) * (2.0 / 3.0);

        // 3: digital ring. Band-limited modulator rather than
        //    oversampling. 1.5 for the level-matching reason above: two
        //    signals each bounded by 2/3 multiply to 4/9, and 1.5 puts that
        //    back on 2/3.
        let m_bl = self.mod_lp.tick(m);
        let ring = c * m_bl * 1.5;

        let algos = [xfade, folded, analog_ring, ring];
        let a = algos[self.idx];
        let b = algos[(self.idx + 1).min(ALGORITHM_COUNT - 1)];
        (a + (b - a) * self.frac, aux)
    }

    /// Shape one sample: `carrier` against `modulator`.
    ///
    /// The per-sample counterpart of [`Self::process_dual`], for a caller
    /// whose signal path is per-sample and cannot hand the stage a block — a
    /// voice that ticks once per sample alongside a sample-accurate sequencer,
    /// for instance. It runs the same body, so the two agree bit for bit.
    ///
    /// What it does not do is produce the aux tap: a per-sample caller has
    /// nowhere to put one, and a caller that needs it has a block to hand over
    /// anyway. Bypass returns `carrier` untouched, exactly as `process_dual`
    /// leaves it.
    #[inline]
    pub fn tick(&mut self, carrier: f32, modulator: f32) -> f32 {
        if self.bypass {
            return carrier;
        }
        self.shape(carrier, modulator).0
    }

    /// Shape `carrier` in place against `modulator`, writing the auxiliary
    /// tap to `aux_out`.
    ///
    /// Signature and semantics match `mi_dsp::warps::Warps::process_dual`, so
    /// the strip can hold both and pick one. The aux tap is the sum of the
    /// two saturated inputs, which is what Warps puts there.
    pub fn process_dual(&mut self, carrier: &mut [f32], modulator: &[f32], aux_out: &mut [f32]) {
        let n = carrier.len().min(modulator.len()).min(aux_out.len());

        if self.bypass {
            // Warps' bypass copies both channels through, so the aux tap
            // carries the modulator rather than going silent.
            aux_out[..n].copy_from_slice(&modulator[..n]);
            return;
        }

        for i in 0..n {
            let (shaped, aux) = self.shape(carrier[i], modulator[i]);
            carrier[i] = shaped;
            aux_out[i] = aux;
        }
    }
}

/// How many algorithms the one-input stage blends across.
const WAVE_ALGORITHM_COUNT: usize = 3;

/// Bitcrusher resolution at `timbre` 0 and at `timbre` 1.
///
/// Sixteen bits is transparent — the quantisation floor sits near -96 dB — and
/// two is the point where the waveform stops being a waveform.
const CRUSH_BITS_MAX: f32 = 16.0;
const CRUSH_BITS_MIN: f32 = 2.0;

/// Longest sample-and-hold, in samples, at `timbre` 1.
///
/// Sixteen samples at 48 kHz is a 3 kHz sample rate: low enough that a bass
/// note turns into a staircase, high enough that the result is still a tone.
const CRUSH_HOLD_MAX: u32 = 16;

/// A one-input waveshaper: saturation, sine folding and bitcrushing, blended
/// by one continuous algorithm parameter.
///
/// The master-bus counterpart of [`Shaper`], and the reason it exists: a
/// master bus has no second signal to offer, and a stage that needs one either
/// goes silent or has to be fed a drone. Nothing here takes a modulator, so
/// nothing here can be pointed at silence by accident.
///
/// The three algorithms, in the order `algorithm` sweeps them:
///
/// - **0 — saturation.** The same cubic soft clip the two-input stage puts in
///   front of everything else, through first-order ADAA. `drive` sets the
///   input gain; `timbre` does nothing here.
/// - **1 — sine fold.** `sin(πx)` through ADAA, trimmed to the saturator's
///   ceiling so the algorithm knob is not a volume control. `timbre` is the
///   fold depth.
/// - **2 — bitcrush.** Bit reduction and a sample-and-hold, both from
///   `timbre`. No antialiasing, deliberately: the aliasing is the effect.
///
/// Bypass is bit-transparent and clears the ADAA states on the edge into it,
/// exactly as [`Shaper::set_bypass`] does, so a master stage that is off costs
/// nothing and cannot step when it comes back.
pub struct WaveShaper {
    bypass: bool,
    /// Blend position across [`WAVE_ALGORITHM_COUNT`], pre-scaled.
    algorithm: f32,
    /// Which two algorithms are being blended, and how far between them.
    idx: usize,
    frac: f32,
    /// Input gain into the saturator, derived from `drive` at control rate.
    drive_gain: f32,
    /// How many times the folder wraps, from `timbre`.
    fold_depth: f32,
    /// Quantiser steps per unit amplitude, and the sample-and-hold length,
    /// both from `timbre`.
    crush_levels: f32,
    crush_hold: u32,
    sat: Adaa1,
    folder: Adaa1,
    /// The sample-and-hold's held value, and how many samples it has left.
    held: f32,
    hold_left: u32,
}

impl Default for WaveShaper {
    fn default() -> Self {
        Self::new()
    }
}

impl WaveShaper {
    /// A stage at its neutral parameters: saturation, no drive, no fold, a
    /// bitcrusher too fine to hear.
    ///
    /// `const`, unlike [`Shaper::new`]: nothing here needs a setup-time
    /// `expf`, so an engine can build one in a static initialiser.
    ///
    /// These are what `set_parameters(0.0, 0.0, 0.5)` produces;
    /// `a_new_stage_matches_its_own_neutral_parameters` is the guard on that
    /// claim, since a `const` constructor cannot call the setter.
    pub const fn new() -> Self {
        Self {
            bypass: false,
            algorithm: 0.0,
            idx: 0,
            frac: 0.0,
            drive_gain: 1.0,
            fold_depth: 1.0,
            crush_levels: 65_536.0,
            crush_hold: 1,
            sat: Adaa1 {
                x_prev: 0.0,
                big_f_prev: 0.0,
            },
            folder: Adaa1 {
                x_prev: 0.0,
                big_f_prev: 0.0,
            },
            held: 0.0,
            hold_left: 0,
        }
    }

    /// Control-rate parameters, in the same convention as
    /// [`Shaper::set_parameters`]: `drive` arrives on `0.50..1.00` and maps
    /// onto `1.0..`[`MAX_DRIVE_GAIN`] of input gain, so a caller can share one
    /// remap between the two stages.
    #[inline]
    pub fn set_parameters(&mut self, algorithm: f32, timbre: f32, drive: f32) {
        let a = algorithm.clamp(0.0, 1.0);
        // Scaled so the top of the knob lands *on* the last algorithm rather
        // than a hair below it, and clamped off the end so the integral part
        // can always index `idx + 1`.
        self.algorithm =
            (a * (WAVE_ALGORITHM_COUNT - 1) as f32).min(WAVE_ALGORITHM_COUNT as f32 - 1.001);
        let d = ((drive.clamp(0.0, 1.0) - 0.5) * 2.0).clamp(0.0, 1.0);
        self.drive_gain = 1.0 + d * (MAX_DRIVE_GAIN - 1.0);

        let t = timbre.clamp(0.0, 1.0);
        self.fold_depth = 1.0 + t * MAX_FOLD_DEPTH;
        let bits = CRUSH_BITS_MAX + (CRUSH_BITS_MIN - CRUSH_BITS_MAX) * t;
        self.crush_levels = libm::powf(2.0, bits);
        self.crush_hold = 1 + (t * (CRUSH_HOLD_MAX - 1) as f32) as u32;

        self.idx = self.algorithm as usize;
        self.frac = self.algorithm - self.idx as f32;
    }

    /// Bypass detent, with the same edge behaviour as [`Shaper::set_bypass`]:
    /// the ADAA and sample-and-hold state is cleared on the way *in*, because
    /// a bypassed stage does not advance it and a stale state is what makes
    /// releasing bypass step.
    #[inline]
    pub fn set_bypass(&mut self, bypass: bool) {
        if bypass && !self.bypass {
            self.reset();
        }
        self.bypass = bypass;
    }

    /// Clear every piece of state the stage carries.
    pub fn reset(&mut self) {
        self.sat.reset();
        self.folder.reset();
        self.held = 0.0;
        self.hold_left = 0;
    }

    /// Shape one sample.
    #[inline]
    pub fn tick(&mut self, x: f32) -> f32 {
        if self.bypass {
            return x;
        }

        // Everything downstream reads the saturated signal, so `drive` is the
        // same control whichever algorithm is selected — and every algorithm
        // is bounded by the saturator in front of it. All three are evaluated
        // every sample even when only one is selected, which is what keeps the
        // ADAA and sample-and-hold state advancing on a continuous input, so
        // moving the algorithm knob cannot click on a stale one.
        let sat = self.sat.tick(x * self.drive_gain, clip3, clip3_int);
        let folded = self.folder.tick(sat * self.fold_depth, fold, fold_int) * (2.0 / 3.0);
        let crushed = self.crush(sat);

        let algos = [sat, folded, crushed];
        let a = algos[self.idx];
        let b = algos[(self.idx + 1).min(WAVE_ALGORITHM_COUNT - 1)];
        a + (b - a) * self.frac
    }

    /// Shape a whole block in place.
    ///
    /// The master-bus entry point: the bus is a buffer, and a stage that runs
    /// per sample over one is the same arithmetic with the loop written once
    /// here instead of at every call site.
    pub fn process_block(&mut self, buf: &mut [f32]) {
        for s in buf.iter_mut() {
            *s = self.tick(*s);
        }
    }

    /// Bit reduction plus a sample-and-hold.
    ///
    /// Round-half-away-from-zero on a truncating cast rather than a `round`
    /// call: this runs on the audio path, and the asymmetry is inaudible next
    /// to the effect.
    #[inline(always)]
    fn crush(&mut self, x: f32) -> f32 {
        if self.hold_left == 0 {
            let s = x * self.crush_levels;
            let rounded = if s < 0.0 { s - 0.5 } else { s + 0.5 };
            self.held = (rounded as i32) as f32 / self.crush_levels;
            self.hold_left = self.crush_hold - 1;
        } else {
            self.hold_left -= 1;
        }
        self.held
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The antiderivatives have to actually be antiderivatives, or ADAA
    /// produces a plausible-looking signal that is not the shaper's output.
    /// Checked numerically rather than by inspection: `(F(x+h) - F(x-h)) /
    /// 2h` must converge on `f(x)`.
    #[test]
    fn antiderivatives_differentiate_back_to_their_nonlinearity() {
        let h = 1.0e-3;
        for k in -40..=40 {
            let x = k as f32 * 0.1;
            // Skip the knees, where the derivative is not continuous and a
            // central difference straddles two pieces.
            if (x.abs() - 1.0).abs() < 2.0 * h {
                continue;
            }
            let num = (clip3_int(x + h) - clip3_int(x - h)) / (2.0 * h);
            assert!(
                (num - clip3(x)).abs() < 1.0e-3,
                "clip3 at {x}: numeric {num} vs {}",
                clip3(x)
            );

            if (x.abs() - DIODE_KNEE).abs() > 2.0 * h {
                let num = (diode_int(x + h) - diode_int(x - h)) / (2.0 * h);
                assert!(
                    (num - diode(x)).abs() < 1.0e-3,
                    "diode at {x}: numeric {num} vs {}",
                    diode(x)
                );
            }

            let num = (fold_int(x + h) - fold_int(x - h)) / (2.0 * h);
            assert!(
                (num - fold(x)).abs() < 1.0e-2,
                "fold at {x}: numeric {num} vs {}",
                fold(x)
            );
        }
    }

    /// ADAA must agree with the plain nonlinearity on a slowly moving signal:
    /// as the step between samples goes to zero the difference quotient is
    /// the derivative of `F`, which is `f`. A stage that fails this is
    /// filtering, not antialiasing.
    #[test]
    fn adaa_converges_on_the_direct_nonlinearity_when_oversampled() {
        let mut st = Adaa1::default();
        let mut worst = 0.0f32;
        // One slow cycle: consecutive samples differ by ~6e-4, comfortably
        // above ADAA_EPS, so this exercises the quotient and not the
        // fallback.
        for i in 0..10_000 {
            let x = 2.0 * fast::sin_turns(i as f32 / 10_000.0);
            let y = st.tick(x, clip3, clip3_int);
            let d = (y - clip3(x)).abs();
            if d > worst {
                worst = d;
            }
        }
        assert!(worst < 1.0e-2, "ADAA diverged from clip3 by {worst}");
    }

    /// The `dx -> 0` fallback has to be continuous with the quotient around
    /// it, or every near-flat passage gets a click.
    #[test]
    fn the_epsilon_fallback_matches_the_quotient_either_side_of_it() {
        for &x0 in &[-1.5f32, -0.4, 0.0, 0.3, 1.2] {
            let mut below = Adaa1::default();
            let mut above = Adaa1::default();
            below.tick(x0, clip3, clip3_int);
            above.tick(x0, clip3, clip3_int);
            // One step just inside the fallback, one just outside.
            let y_in = below.tick(x0 + ADAA_EPS * 0.5, clip3, clip3_int);
            let y_out = above.tick(x0 + ADAA_EPS * 4.0, clip3, clip3_int);
            assert!(
                (y_in - y_out).abs() < 1.0e-3,
                "fallback discontinuity at {x0}: {y_in} vs {y_out}"
            );
        }
    }

    /// Bypass must be bit-transparent on the carrier. The Warps path is not —
    /// its bypass still round-trips through int16 — so this is a property the
    /// replacement gains, and one worth pinning.
    #[test]
    fn bypass_passes_the_carrier_through_untouched() {
        let mut s = Shaper::new(48_000.0);
        s.set_bypass(true);
        let mut carrier = [0.3f32, -0.7, 0.9, -0.15];
        let before = carrier;
        let modulator = [0.1f32, 0.2, 0.3, 0.4];
        let mut aux = [0.0f32; 4];
        s.process_dual(&mut carrier, &modulator, &mut aux);
        assert_eq!(carrier, before);
        assert_eq!(aux, modulator);
    }

    /// Releasing bypass must not step. Bypass skips the ADAA states entirely,
    /// so without clearing them on the edge the first sample back in is
    /// differentiated against the last pre-bypass one — which, for a note that
    /// was loud and then decayed to silence, is a sign-flipped transient an
    /// order of magnitude too large.
    ///
    /// The reference is the same transient through a stage that was never
    /// bypassed: `clip3_int(0) == 0`, so clearing to zero makes the first
    /// sample agree with the quotient rather than merely being close to it.
    #[test]
    fn releasing_bypass_does_not_step() {
        let silent = [0.0f32; 32];
        let mut aux = [0.0f32; 32];

        let mut s = Shaper::new(48_000.0);
        s.set_parameters(0.0, 0.5, 1.0);

        // A loud note, so the states are nowhere near zero.
        for _ in 0..16 {
            let mut carrier = [0.0f32; 32];
            for (k, c) in carrier.iter_mut().enumerate() {
                *c = 0.9 * fast::sin_turns(k as f32 / 32.0);
            }
            s.process_dual(&mut carrier, &silent, &mut aux);
        }

        // Bypassed, with the voice decayed away — a drum tail, not silence.
        s.set_bypass(true);
        for _ in 0..64 {
            let mut carrier = [0.0f32; 32];
            for (k, c) in carrier.iter_mut().enumerate() {
                *c = 0.002 * k as f32;
            }
            s.process_dual(&mut carrier, &silent, &mut aux);
        }

        // A fresh transient at the size a hit actually has at the strip input.
        let transient: [f32; 32] = core::array::from_fn(|k| 0.02 * (k as f32 + 1.0));
        let mut bypassed_then_released = transient;
        s.set_bypass(false);
        s.process_dual(&mut bypassed_then_released, &silent, &mut aux);

        let mut never_bypassed = transient;
        let mut clean = Shaper::new(48_000.0);
        clean.set_parameters(0.0, 0.5, 1.0);
        clean.process_dual(&mut never_bypassed, &silent, &mut aux);

        let worst = bypassed_then_released
            .iter()
            .zip(&never_bypassed)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        assert!(
            worst < 1.0e-3,
            "releasing bypass stepped by {worst}: \
             {} vs a never-bypassed {}",
            bypassed_then_released[0],
            never_bypassed[0]
        );
    }

    /// Nothing in here may produce a NaN or run away, whatever it is handed.
    #[test]
    fn extreme_inputs_stay_finite() {
        let mut s = Shaper::new(48_000.0);
        for &algo in &[0.0f32, 0.25, 0.5, 0.75, 1.0] {
            for &drive in &[0.0f32, 0.5, 0.75, 1.0] {
                s.reset();
                s.set_parameters(algo, 1.0, drive);
                let mut carrier = [12.0f32, -9.0, 0.0, 1.0e-30, -1.0e-30, 4.0, -4.0, 0.0];
                let modulator = [-7.0f32, 3.0, 0.0, 1.0, -1.0, 1.0e-20, 0.0, 5.0];
                let mut aux = [0.0f32; 8];
                s.process_dual(&mut carrier, &modulator, &mut aux);
                for (i, v) in carrier.iter().chain(aux.iter()).enumerate() {
                    assert!(
                        v.is_finite(),
                        "non-finite at {i} for algo {algo} drive {drive}: {v}"
                    );
                }
            }
        }
    }

    /// No algorithm may be louder than the saturator that feeds it, or the
    /// algorithm knob doubles as a volume control and an A/B against another
    /// stage compares loudness rather than character. This is the property
    /// the first render A/B caught: the untrimmed folder clipped at full
    /// scale where Warps peaked at 0.21.
    #[test]
    fn the_algorithms_are_level_matched_to_each_other() {
        let mut levels = [0.0f32; 4];
        for (i, algo) in [0.0f32, 1.0 / 3.0, 2.0 / 3.0, 1.0].iter().enumerate() {
            let mut s = Shaper::new(48_000.0);
            s.set_parameters(*algo, 1.0, 1.0);
            let mut carrier = [0.0f32; 512];
            let mut modulator = [0.0f32; 512];
            for k in 0..512 {
                carrier[k] = 0.8 * fast::sin_turns(k as f32 * 7.0 / 512.0);
                modulator[k] = 0.8 * fast::sin_turns(k as f32 * 3.0 / 512.0);
            }
            let mut aux = [0.0f32; 512];
            s.process_dual(&mut carrier, &modulator, &mut aux);
            levels[i] = carrier.iter().fold(0.0f32, |a, v| a.max(v.abs()));
        }
        let hi = levels.iter().cloned().fold(0.0f32, f32::max);
        let lo = levels.iter().cloned().fold(f32::MAX, f32::min);
        // The saturator ceiling is 2/3; equal-power crossfade may reach
        // `sqrt(2)` of it where the two inputs correlate, which is the normal
        // behaviour of an equal-power law and not a level bug. Full scale is
        // the real bound.
        assert!(hi <= 1.0, "an algorithm reaches full scale: {levels:?}");
        assert!(
            hi / lo < 2.5,
            "algorithms differ by more than 8 dB: {levels:?}"
        );
    }

    /// Drive has to do something monotonic, or the knob is decorative.
    #[test]
    fn drive_increases_saturation() {
        let mut quiet = Shaper::new(48_000.0);
        let mut loud = Shaper::new(48_000.0);
        // Algorithm 0 at timbre 0 is the saturated carrier alone.
        quiet.set_parameters(0.0, 0.0, 0.5);
        loud.set_parameters(0.0, 0.0, 1.0);
        let mut a = [0.0f32; 64];
        let mut b = [0.0f32; 64];
        for i in 0..64 {
            let v = 0.4 * fast::sin_turns(i as f32 / 64.0);
            a[i] = v;
            b[i] = v;
        }
        let modulator = [0.0f32; 64];
        let mut aux = [0.0f32; 64];
        quiet.process_dual(&mut a, &modulator, &mut aux);
        loud.process_dual(&mut b, &modulator, &mut aux);
        let rms = |s: &[f32]| (s.iter().map(|v| v * v).sum::<f32>() / s.len() as f32).sqrt();
        assert!(
            rms(&b) > rms(&a) * 1.5,
            "drive did not raise level: {} vs {}",
            rms(&a),
            rms(&b)
        );
    }

    /// `tick` and `process_dual` have to be the same stage. They share a body,
    /// but the ADAA states are per instance, so "same body" only means "same
    /// sound" if both entry points advance them in the same order — which is
    /// what a caller that ticks per sample and one that hands over a block
    /// both depend on.
    #[test]
    fn tick_matches_process_dual_sample_for_sample() {
        let mut block = Shaper::new(48_000.0);
        let mut single = Shaper::new(48_000.0);
        block.set_parameters(0.6, 0.7, 0.9);
        single.set_parameters(0.6, 0.7, 0.9);

        let mut carrier = [0.0f32; 64];
        let mut modulator = [0.0f32; 64];
        for k in 0..64 {
            carrier[k] = 0.8 * fast::sin_turns(k as f32 * 5.0 / 64.0);
            modulator[k] = 0.6 * fast::sin_turns(k as f32 * 3.0 / 64.0);
        }

        let mut expected = carrier;
        let mut aux = [0.0f32; 64];
        block.process_dual(&mut expected, &modulator, &mut aux);

        for k in 0..64 {
            assert_eq!(
                single.tick(carrier[k], modulator[k]),
                expected[k],
                "sample {k} differs between the block and per-sample paths"
            );
        }
    }

    /// Bypass is bit-transparent on the per-sample path too, and it must not
    /// advance the ADAA states while it is on — otherwise releasing it
    /// differences the first engaged sample against a stale one, which is the
    /// 30 dB step `set_bypass`'s reset exists to prevent.
    #[test]
    fn tick_is_transparent_in_bypass() {
        let mut s = Shaper::new(48_000.0);
        s.set_parameters(0.5, 1.0, 1.0);
        s.set_bypass(true);
        for k in 0..64 {
            let c = 0.9 * fast::sin_turns(k as f32 / 64.0);
            assert_eq!(s.tick(c, 0.3), c, "bypass shaped sample {k}");
        }
    }

    /// A caller that ticks per sample pays for the derived crossfade gains
    /// once, at `set_parameters`, not once per sample. This is the guard on
    /// that: if the gains ever move back into the audio path, this fails and
    /// says why it matters.
    #[test]
    fn the_derived_gains_are_computed_at_control_rate() {
        let mut s = Shaper::new(48_000.0);
        s.set_parameters(0.0, 1.0, 1.0);
        // At timbre 1.0 the crossfade is pure modulator: `fade_c` is
        // `sin_turns(0.5)` and `fade_m` is `sin_turns(0.25)`.
        assert_eq!(s.fade_c, fast::sin_turns(0.5));
        assert_eq!(s.fade_m, fast::sin_turns(0.25));
        assert_eq!(s.fold_depth, 1.0 + MAX_FOLD_DEPTH);
        assert_eq!(s.diode_gain, 28.0);
    }

    /// A `const` constructor cannot call the setter, so the two ways of getting
    /// a neutral stage have to be checked against each other rather than
    /// assumed.
    #[test]
    fn a_new_stage_matches_its_own_neutral_parameters() {
        let mut fresh = WaveShaper::new();
        let mut set = WaveShaper::new();
        set.set_parameters(0.0, 0.0, 0.5);
        for k in 0..512 {
            let x = 0.7 * fast::sin_turns(k as f32 * 7.0 / 512.0);
            assert_eq!(fresh.tick(x), set.tick(x), "sample {k}");
        }
    }

    #[test]
    fn one_input_bypass_is_transparent_and_releasing_it_does_not_step() {
        let mut s = WaveShaper::new();
        s.set_parameters(0.5, 1.0, 1.0);

        // A loud passage, so the states are nowhere near zero.
        for k in 0..512 {
            s.tick(0.9 * fast::sin_turns(k as f32 / 64.0));
        }

        s.set_bypass(true);
        for k in 0..64 {
            let x = 0.002 * k as f32;
            assert_eq!(s.tick(x), x, "bypass shaped sample {k}");
        }

        // Releasing bypass must not difference the first engaged sample
        // against the last pre-bypass one. Clearing on the edge into bypass
        // makes the released stage bit-identical to a fresh one.
        s.set_bypass(false);
        let mut fresh = WaveShaper::new();
        fresh.set_parameters(0.5, 1.0, 1.0);
        assert_eq!(
            s.tick(0.02),
            fresh.tick(0.02),
            "releasing bypass did not return a cleared stage"
        );
    }

    #[test]
    fn the_one_input_algorithms_are_level_matched_to_each_other() {
        let mut levels = [0.0f32; 3];
        for (i, algo) in [0.0f32, 0.5, 1.0].iter().enumerate() {
            let mut s = WaveShaper::new();
            s.set_parameters(*algo, 1.0, 1.0);
            let mut peak = 0.0f32;
            for k in 0..2048 {
                let v = s.tick(0.8 * fast::sin_turns(k as f32 * 7.0 / 2048.0));
                peak = peak.max(v.abs());
            }
            levels[i] = peak;
        }
        let hi = levels.iter().cloned().fold(0.0f32, f32::max);
        let lo = levels.iter().cloned().fold(f32::MAX, f32::min);
        // The bitcrusher can land a hair above the saturator's 2/3 ceiling —
        // 0.667 rounds to 0.75 at two bits — but nothing here may reach full
        // scale, and no algorithm may be a volume control.
        assert!(hi <= 1.0, "an algorithm reaches full scale: {levels:?}");
        assert!(
            hi / lo < 2.5,
            "algorithms differ by more than 8 dB: {levels:?}"
        );
    }

    #[test]
    fn the_crush_reduces_resolution_and_holds_samples() {
        let mut s = WaveShaper::new();
        s.set_parameters(1.0, 1.0, 0.5);

        // At the top of the knob the blend is 99.9% bitcrush and a hair of
        // fold — the clamp that keeps `idx + 1` in range — so a held sample is
        // not bit-identical to the one before it. Both properties are measured
        // on a grid coarse enough to see past that: 0.05 against a 0.25
        // quantiser step.
        let mut distinct = [0.0f32; 32];
        let mut n_distinct = 0usize;
        let mut repeats = 0usize;
        let mut prev = 0.0f32;
        for k in 0..256 {
            let v = s.tick(k as f32 / 256.0 - 0.5);
            if k > 0 && (v - prev).abs() < 1.0e-3 {
                repeats += 1;
            }
            prev = v;
            let key = (v * 20.0 + if v < 0.0 { -0.5 } else { 0.5 }) as i32 as f32 / 20.0;
            if n_distinct < distinct.len() && !distinct[..n_distinct].contains(&key) {
                distinct[n_distinct] = key;
                n_distinct += 1;
            }
        }

        assert!(
            repeats > 200,
            "the sample-and-hold did not hold: {repeats} repeats in 256 samples"
        );
        assert!(
            n_distinct <= 8,
            "the bit reduction left {n_distinct} distinct levels"
        );
    }

    #[test]
    fn one_input_extreme_inputs_stay_finite() {
        let mut s = WaveShaper::new();
        for &algo in &[0.0f32, 0.25, 0.5, 0.75, 1.0] {
            for &drive in &[0.0f32, 0.5, 0.75, 1.0] {
                s.reset();
                s.set_parameters(algo, 1.0, drive);
                for x in [12.0f32, -9.0, 0.0, 1.0e-30, -1.0e-30, 4.0, -4.0] {
                    assert!(
                        s.tick(x).is_finite(),
                        "non-finite for algo {algo} drive {drive} at {x}"
                    );
                }
            }
        }
    }

    #[test]
    fn process_block_is_the_per_sample_path() {
        let mut block = WaveShaper::new();
        let mut single = WaveShaper::new();
        block.set_parameters(0.7, 0.4, 0.8);
        single.set_parameters(0.7, 0.4, 0.8);

        let mut buf = [0.0f32; 64];
        for (k, s) in buf.iter_mut().enumerate() {
            *s = 0.6 * fast::sin_turns(k as f32 * 3.0 / 64.0);
        }
        let input = buf;
        block.process_block(&mut buf);
        for k in 0..64 {
            assert_eq!(single.tick(input[k]), buf[k], "sample {k}");
        }
    }
}

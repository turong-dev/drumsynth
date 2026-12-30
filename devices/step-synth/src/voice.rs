//! The voice: two oscillators and noise through a resonant lowpass, a
//! saturator and an amp envelope, with three modulation sources.
//!
//! # Topology
//!
//! ```text
//!   OSC1 ──┐
//!          ├─► mix ─► SVF lowpass ─► drive ─► VCA ─► out
//!   OSC2 ──┤            ▲
//!          │            │ cutoff = base · 2^(env·oct + lfo·oct)
//!   NOISE ─┘            │
//!      │                │
//!      └─ FM ─► OSC1 phase
//!
//!   FLT ENV ──► cutoff (and pitch, via PIT.ENV)
//!   VCA ENV ──► amp
//!   LFO1 / LFO2 / SLOPE ──► cutoff | pitch | amp | FM
//! ```
//!
//! # Per-step parameters
//!
//! The voice takes a pitch in semitones and a velocity, which is all a step
//! has to say to it. Everything else about a step — gate length, timing
//! offset, ratchet — is the sequencer's business, not the voice's.
//!
//! # Why the oscillators are not [`SineOsc`](device_core::dsp::SineOsc)
//!
//! [`core`](device_core) has one oscillator and it is a sine. A percussive
//! monosynth with nothing but sines is a very quiet instrument, so
//! [`Osc`] here adds triangle, saw and square with polyBLEP band-limiting —
//! the standard two-sample correction that keeps a naive saw from aliasing
//! audibly at the top of its range. It costs a compare and a divide in the
//! discontinuity branch only.
//!
//! # Why the LFOs are triangles
//!
//! [`Lfo`](device_core::dsp::Lfo)'s sine wave returned `sin_turns(p) * 2.0` —
//! ±2 rather than the ±1 its documentation promises — from the first commit
//! until it was fixed. This voice was written against the bug and uses
//! [`LfoWave::Triangle`], which was always bounded as documented; now that
//! the sine is bounded too, switching is a one-line change and a different
//! sound rather than a correction.

use device_core::dsp::{
    fast, AhdEnv, HoldMode, Lfo, LfoMode, LfoWave, ModDest, Noise, Shaper, Svf, SvfMode,
};
use device_core::{BLOCK, INV_SAMPLE_RATE, SAMPLE_RATE};

use crate::params::{
    NUM_PARAMS, P_CUTOFF, P_DETUNE, P_DRIVE, P_ENV_AMT, P_FLT_ATT, P_FLT_DEC, P_FM_AMT,
    P_GATE_MODE, P_LFO1_DEP, P_LFO1_DST, P_LFO1_MODE, P_LFO1_RATE, P_LFO2_DEP, P_LFO2_DST,
    P_LFO2_MODE, P_LFO2_RATE, P_NOISE_LVL, P_OSC1_FRQ, P_OSC1_LVL, P_OSC1_WAV, P_OSC2_FRQ,
    P_OSC2_LVL, P_OSC2_WAV, P_PITCH_DEC, P_PITCH_ENV, P_RESO, P_SHAPE_ALG, P_SHAPE_MIX,
    P_SHAPE_SRC, P_SHAPE_TIM, P_SLP_DEP, P_SLP_DST, P_SLP_RATE, P_VCA_ATT, P_VCA_DEC,
};

/// Watchdog on a gated hold, in seconds.
///
/// In gate mode the VCA holds for as long as the step's gate is high, and a
/// gate that never closes — a stuck step, a dropped note-off — would hold
/// the voice open forever. Ten seconds bounds that without ever being the
/// note length: a step at the slowest rate is far shorter than this.
pub const GATED_MAX_HOLD_S: f32 = 10.0;

/// How far a modulation source moves the cutoff at full depth, in octaves.
const MOD_CUTOFF_OCT: f32 = 2.0;
/// How far a modulation source moves the pitch at full depth, in semitones.
const MOD_PITCH_SEMIS: f32 = 12.0;
/// How far OSC2 pushes OSC1's phase at full FM amount, in turns.
const FM_MAX_TURNS: f32 = 1.5;
/// The slope's curve: it falls by this many octaves over one cycle.
const SLOPE_OCTAVES: f32 = 6.0;

// ---------------------------------------------------------------------------
// Mapping curves — setup rate, so `powf` is fine here.
// ---------------------------------------------------------------------------

/// Oscillator frequency from a `0..1` knob: 20 Hz – 5 kHz, logarithmic.
fn osc_hz(v: f32) -> f32 {
    20.0 * libm::powf(250.0, v.clamp(0.0, 1.0))
}

/// Filter cutoff from a `0..1` knob: 20 Hz – 12 kHz, logarithmic.
///
/// The top of this range is above the Chamberlin SVF's stability ceiling at
/// any useful resonance, and [`Svf`] clamps it there — see that module's
/// notes. Asking for more than the filter can give is deliberate: the knob
/// should reach "fully open", not stop short of it.
fn cutoff_hz(v: f32) -> f32 {
    20.0 * libm::powf(600.0, v.clamp(0.0, 1.0))
}

/// Filter Q from a `0..1` knob: 0.707 (Butterworth) to ~20 (ringing).
fn reso_q(v: f32) -> f32 {
    0.707 * libm::powf(28.0, v.clamp(0.0, 1.0))
}

/// Modulator rate from a `0..1` knob: 0.1 Hz – 10 Hz, logarithmic.
fn mod_hz(v: f32) -> f32 {
    0.1 * libm::powf(100.0, v.clamp(0.0, 1.0))
}

/// Envelope attack from a `0..1` knob: 0.5 ms – 1 s, logarithmic.
fn attack_s(v: f32) -> f32 {
    0.0005 * libm::powf(2000.0, v.clamp(0.0, 1.0))
}

/// Envelope decay from a `0..1` knob: 10 ms – 4 s to −60 dB, logarithmic.
fn decay_s(v: f32) -> f32 {
    0.01 * libm::powf(400.0, v.clamp(0.0, 1.0))
}

/// A bipolar knob's `0..1` value as `−1..1`.
fn bipolar(v: f32) -> f32 {
    v.clamp(0.0, 1.0) * 2.0 - 1.0
}

// ---------------------------------------------------------------------------
// Oscillator
// ---------------------------------------------------------------------------

/// Oscillator waveform.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Wave {
    /// Sine — the softest, and the one FM sounds best on.
    Sine,
    /// Triangle. Naive, not band-limited: its harmonics fall off fast enough
    /// that the aliasing is far below the saw's.
    Triangle,
    /// Rising saw, polyBLEP corrected.
    Saw,
    /// Square, polyBLEP corrected on both edges.
    Square,
}

impl Wave {
    /// Quantise a `0..1` parameter onto a waveform.
    pub fn from_param(v: f32) -> Self {
        const WAVES: [Wave; 4] = [Wave::Sine, Wave::Triangle, Wave::Saw, Wave::Square];
        let i = (v.clamp(0.0, 1.0) * 3.0 + 0.5) as usize;
        WAVES[i.min(3)]
    }
}

/// PolyBLEP residual: the correction applied either side of a discontinuity.
///
/// `t` is the phase at the discontinuity's neighbourhood, `dt` the phase
/// increment. Returns zero everywhere except within one sample of the edge.
#[inline(always)]
fn poly_blep(t: f32, dt: f32) -> f32 {
    if dt <= 0.0 {
        return 0.0;
    }
    if t < dt {
        let x = t / dt;
        x + x - x * x - 1.0
    } else if t > 1.0 - dt {
        let x = (t - 1.0) / dt;
        x * x + x + x + 1.0
    } else {
        0.0
    }
}

/// A phase-accumulating oscillator with four waveforms.
#[derive(Clone, Copy)]
pub struct Osc {
    phase: f32,
    inc: f32,
    wave: Wave,
}

impl Osc {
    /// A silent oscillator at zero phase.
    pub const fn new() -> Self {
        Self {
            phase: 0.0,
            inc: 0.0,
            wave: Wave::Sine,
        }
    }

    /// Set the frequency in Hz. Sample rate — called once per sample here,
    /// because the pitch is modulated per sample.
    #[inline(always)]
    pub fn set_freq(&mut self, hz: f32) {
        self.inc = hz * INV_SAMPLE_RATE;
    }

    /// Current frequency in Hz.
    pub fn freq(&self) -> f32 {
        self.inc * SAMPLE_RATE
    }

    /// Choose a waveform. Control rate.
    pub fn set_wave(&mut self, wave: Wave) {
        self.wave = wave;
    }

    /// Current waveform.
    pub fn wave(&self) -> Wave {
        self.wave
    }

    /// Restart at zero phase.
    ///
    /// Done on every trigger: a percussive voice whose attack lands at a
    /// different point in the cycle each time sounds like a fault rather than
    /// like an analogue oscillator.
    pub fn reset_phase(&mut self) {
        self.phase = 0.0;
    }

    /// Advance one sample.
    #[inline(always)]
    pub fn tick(&mut self) -> f32 {
        self.tick_with_bias(0.0)
    }

    /// Advance one sample with an added phase bias in turns, for FM.
    ///
    /// The bias displaces the phase the waveform is *read* at without
    /// touching the accumulator, which is what keeps the carrier's own pitch
    /// where it was set.
    #[inline(always)]
    pub fn tick_with_bias(&mut self, bias_turns: f32) -> f32 {
        // The bias is bounded to a couple of turns either way, so a pair of
        // loops wraps it without a `floorf` on every sample.
        let mut p = self.phase + bias_turns;
        while p >= 1.0 {
            p -= 1.0;
        }
        while p < 0.0 {
            p += 1.0;
        }

        let dt = self.inc;
        let out = match self.wave {
            Wave::Sine => fast::sin_turns(p),
            Wave::Triangle => 4.0 * libm::fabsf(p - 0.5) - 1.0,
            Wave::Saw => 2.0 * p - 1.0 - poly_blep(p, dt),
            Wave::Square => {
                let mut s = if p < 0.5 { 1.0 } else { -1.0 };
                s += poly_blep(p, dt);
                let mut p2 = p + 0.5;
                if p2 >= 1.0 {
                    p2 -= 1.0;
                }
                s -= poly_blep(p2, dt);
                s
            }
        };

        self.phase += dt;
        if self.phase >= 1.0 {
            self.phase -= 1.0;
        }
        out
    }
}

impl Default for Osc {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// Modulation
// ---------------------------------------------------------------------------

/// Where a modulation source points.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Dest {
    /// Filter cutoff, in octaves.
    Cutoff,
    /// Oscillator pitch, in semitones.
    Pitch,
    /// Amp level.
    Amp,
    /// FM amount — this voice's timbre control.
    Fm,
}

impl Dest {
    /// Number of destinations a parameter selects between.
    pub const COUNT: usize = 4;

    /// Quantise a `0..1` parameter onto a destination.
    pub fn from_param(v: f32) -> Self {
        const DESTS: [Dest; Dest::COUNT] = [Dest::Cutoff, Dest::Pitch, Dest::Amp, Dest::Fm];
        let i = (v.clamp(0.0, 1.0) * (DESTS.len() - 1) as f32 + 0.5) as usize;
        DESTS[i.min(DESTS.len() - 1)]
    }
}

/// Which oscillator the shaper takes as its carrier, and which modulates it.
///
/// Direction only, deliberately: the stage sits at oscillator level, so the two
/// things it can be handed are the two oscillators. There is no third option
/// for "off" because `SHAPE.MIX` at zero already is one, and a position that
/// silently produces no modulation is the trap this stage has — with a zero
/// modulator both ring algorithms output nothing at all.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ShapeSrc {
    /// OSC1 is the carrier; OSC2 modulates it.
    Osc1ByOsc2,
    /// OSC2 is the carrier; OSC1 modulates it.
    Osc2ByOsc1,
}

impl ShapeSrc {
    /// Number of sources a parameter selects between.
    pub const COUNT: usize = 2;

    /// Quantise a `0..1` parameter onto a source.
    pub fn from_param(v: f32) -> Self {
        if v > 0.5 {
            Self::Osc2ByOsc1
        } else {
            Self::Osc1ByOsc2
        }
    }
}

/// A falling segment: one cycle is an exponential fall from 1 towards zero.
///
/// The third modulation source, and the one that makes rhythmic patches: it
/// restarts on every gate, so each step gets the same downward gesture, and
/// pointing it at the cutoff or the pitch gives the percussive "sweep" a
/// plain LFO cannot — an LFO is a cycle, this is a one-way fall that repeats.
///
/// Not [`Lfo`](device_core::dsp::Lfo) with [`LfoWave::Exp`], because that
/// wave *rises* across its cycle: it is `2^(-4(1-p)²)`, which is smallest at
/// the start. A slope that starts low and ends high is not the shape a
/// percussive instrument wants.
#[derive(Clone, Copy)]
pub struct Slope {
    phase: f32,
    inc: f32,
    value: f32,
}

impl Slope {
    /// A slope at rest, outputting zero.
    pub const fn new() -> Self {
        Self {
            phase: 0.0,
            inc: 0.0,
            value: 0.0,
        }
    }

    /// Set the cycle rate in Hz. Block rate.
    pub fn set_rate(&mut self, hz: f32) {
        self.inc = hz.abs() * BLOCK as f32 / SAMPLE_RATE;
    }

    /// Restart the fall. Called on every gate.
    pub fn trigger(&mut self) {
        self.phase = 0.0;
        self.value = 1.0;
    }

    /// Advance one block.
    pub fn tick_block(&mut self) {
        self.value = fast::exp2_approx(-SLOPE_OCTAVES * self.phase);
        self.phase += self.inc;
        if self.phase >= 1.0 {
            self.phase -= 1.0;
        }
    }

    /// Current output, `0..=1`.
    #[inline(always)]
    pub fn value(&self) -> f32 {
        self.value
    }
}

impl Default for Slope {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// The voice
// ---------------------------------------------------------------------------

/// One mono voice.
pub struct Voice {
    // Derived from parameters, at control rate.
    osc1_hz: f32,
    osc2_hz: f32,
    detune_ratio: f32,
    fm_turns: f32,
    pitch_env_semis: f32,
    cutoff_hz: f32,
    env_amt_oct: f32,
    /// The oscillator-level shaper, how much of it replaces the raw carrier,
    /// and which oscillator it takes as the carrier.
    shaper: Shaper,
    shape_mix: f32,
    shape_src: ShapeSrc,
    lvl1: f32,
    lvl2: f32,
    lvl3: f32,

    // Modulation sources and where they point.
    lfo1: Lfo,
    lfo2: Lfo,
    slope: Slope,
    dest1: Dest,
    dest2: Dest,
    dest3: Dest,
    depth1: f32,
    depth2: f32,
    depth3: f32,

    // What the modulators added up to for this block.
    mod_cut_oct: f32,
    mod_pitch_semis: f32,
    mod_amp: f32,
    mod_fm: f32,

    // Audio-rate state.
    osc1: Osc,
    osc2: Osc,
    noise: Noise,
    filter: Svf,
    flt_env: AhdEnv,
    vca_env: AhdEnv,
    pitch_env: AhdEnv,

    /// The note's pitch offset in semitones, set by the last trigger.
    pitch_semis: f32,
}

impl Default for Voice {
    fn default() -> Self {
        Self::new()
    }
}

impl Voice {
    /// A silent voice with every coefficient at its neutral value.
    ///
    /// Not `const`, unlike every other DSP object in the suite: the shaper's
    /// modulator band-limit is a setup-time `expf`, so building one needs a
    /// run. A `const` constructor would mean precomputing that coefficient,
    /// which is a decision about how the engine is placed on target rather
    /// than about this voice — see the FX construction question in `DESIGN.md`.
    pub fn new() -> Self {
        Self {
            osc1_hz: 110.0,
            osc2_hz: 110.0,
            detune_ratio: 1.0,
            fm_turns: 0.0,
            pitch_env_semis: 0.0,
            cutoff_hz: 1000.0,
            env_amt_oct: 0.0,
            shaper: Shaper::new(SAMPLE_RATE),
            shape_mix: 0.0,
            shape_src: ShapeSrc::Osc1ByOsc2,
            lvl1: 0.0,
            lvl2: 0.0,
            lvl3: 0.0,
            lfo1: Lfo::new(),
            lfo2: Lfo::new(),
            slope: Slope::new(),
            dest1: Dest::Cutoff,
            dest2: Dest::Cutoff,
            dest3: Dest::Cutoff,
            depth1: 0.0,
            depth2: 0.0,
            depth3: 0.0,
            mod_cut_oct: 0.0,
            mod_pitch_semis: 0.0,
            mod_amp: 1.0,
            mod_fm: 1.0,
            osc1: Osc::new(),
            osc2: Osc::new(),
            noise: Noise::new(0x1234_5678),
            filter: Svf::new(SvfMode::Lp),
            flt_env: AhdEnv::new(),
            vca_env: AhdEnv::new(),
            pitch_env: AhdEnv::new(),
            pitch_semis: 0.0,
        }
    }

    /// Recompute every derived coefficient from the parameter array.
    ///
    /// Control rate: the engine calls this when a parameter has changed, not
    /// once per block and certainly not once per sample. Everything expensive
    /// in the voice — the `powf` mappings, the SVF's Q-dependent stability
    /// ceiling — happens here.
    pub fn control(&mut self, p: &[f32; NUM_PARAMS]) {
        self.osc1_hz = osc_hz(p[P_OSC1_FRQ]);
        self.osc2_hz = osc_hz(p[P_OSC2_FRQ]);
        // ±100 cents is ±1 semitone.
        self.detune_ratio = fast::semitone_ratio(bipolar(p[P_DETUNE]));
        self.fm_turns = p[P_FM_AMT].clamp(0.0, 1.0) * FM_MAX_TURNS;
        self.pitch_env_semis = bipolar(p[P_PITCH_ENV]) * 36.0;

        self.cutoff_hz = cutoff_hz(p[P_CUTOFF]);
        self.env_amt_oct = bipolar(p[P_ENV_AMT]) * 4.0;
        self.filter
            .recalc(self.cutoff_hz, reso_q(p[P_RESO]), SAMPLE_RATE);

        // The shaper. `DRIVE` is its input gain, folded in from the
        // post-filter saturator this stage replaced: `set_parameters` wants
        // `0.50..1.00` and turns that into `1 + 7·m`, which is the gain the
        // old saturator had for the same knob.
        let shape_mix = p[P_SHAPE_MIX].clamp(0.0, 1.0);
        self.shape_mix = shape_mix;
        self.shape_src = ShapeSrc::from_param(p[P_SHAPE_SRC]);
        self.shaper.set_parameters(
            p[P_SHAPE_ALG].clamp(0.0, 1.0),
            p[P_SHAPE_TIM].clamp(0.0, 1.0),
            0.50 + 0.50 * p[P_DRIVE].clamp(0.0, 1.0),
        );
        // A mix of zero is a real bypass, not a crossfade against silence: it
        // is bit-transparent on the carrier, costs nothing, and clears the
        // ADAA states on the edge so releasing it cannot step.
        self.shaper.set_bypass(shape_mix <= 0.0);

        self.lvl1 = p[P_OSC1_LVL].clamp(0.0, 1.0);
        self.lvl2 = p[P_OSC2_LVL].clamp(0.0, 1.0);
        self.lvl3 = p[P_NOISE_LVL].clamp(0.0, 1.0);

        self.osc1.set_wave(Wave::from_param(p[P_OSC1_WAV]));
        self.osc2.set_wave(Wave::from_param(p[P_OSC2_WAV]));

        // Envelopes. In trigger mode the hold is skipped entirely, so the
        // gesture is attack → decay and the gate has no say in it. In gate
        // mode both envelopes hold until `release`, and the decay parameter
        // becomes the release time — which is what gives this voice something
        // the drum devices do not have: a release with a length.
        let gated = p[P_GATE_MODE] > 0.5;
        let mode = if gated {
            HoldMode::Gated
        } else {
            HoldMode::Timed
        };
        self.flt_env.set_hold_mode(mode);
        self.vca_env.set_hold_mode(mode);
        self.flt_env.set_max_hold_s(GATED_MAX_HOLD_S);
        self.vca_env.set_max_hold_s(GATED_MAX_HOLD_S);
        self.flt_env
            .set_params(attack_s(p[P_FLT_ATT]), 0.0, decay_s(p[P_FLT_DEC]));
        self.vca_env
            .set_params(attack_s(p[P_VCA_ATT]), 0.0, decay_s(p[P_VCA_DEC]));
        // Pitch envelope: one-shot decay (no hold, no gate) so the pitch bend
        // set by PIT.ENV falls back to the step's pitch on its own schedule.
        self.pitch_env.set_hold_mode(HoldMode::Timed);
        self.pitch_env.set_params(0.0, 0.0, decay_s(p[P_PITCH_DEC]));

        // Modulators. Depth and destination are kept here rather than handed
        // to `Lfo`, whose `ModDest` vocabulary belongs to the drum strip.
        self.lfo1.set_params(
            mod_hz(p[P_LFO1_RATE]),
            LfoWave::Triangle,
            lfo_mode(p[P_LFO1_MODE]),
            0.0,
            ModDest::None,
            0.0,
        );
        self.lfo2.set_params(
            mod_hz(p[P_LFO2_RATE]),
            LfoWave::Triangle,
            lfo_mode(p[P_LFO2_MODE]),
            0.0,
            ModDest::None,
            0.0,
        );
        self.slope.set_rate(mod_hz(p[P_SLP_RATE]));

        self.dest1 = Dest::from_param(p[P_LFO1_DST]);
        self.dest2 = Dest::from_param(p[P_LFO2_DST]);
        self.dest3 = Dest::from_param(p[P_SLP_DST]);
        self.depth1 = bipolar(p[P_LFO1_DEP]);
        self.depth2 = bipolar(p[P_LFO2_DEP]);
        self.depth3 = bipolar(p[P_SLP_DEP]);
    }

    /// Start a note at `semis` semitones from the voice's base pitch, at
    /// `velocity` (`0..=1`).
    pub fn trigger(&mut self, semis: f32, velocity: f32) {
        self.pitch_semis = semis;
        self.osc1.reset_phase();
        self.osc2.reset_phase();
        self.flt_env.trigger(velocity);
        self.vca_env.trigger(velocity);
        self.pitch_env.trigger(1.0);
        // Both LFO modes are told about the gate; a free-running one ignores
        // it and a reset one restarts, which is the whole of the difference
        // between them.
        self.lfo1.trigger();
        self.lfo2.trigger();
        self.slope.trigger();
    }

    /// Close the gate. Only does anything in gate mode; a trigger-mode voice
    /// is already running its own gesture out.
    pub fn release(&mut self) {
        self.flt_env.release();
        self.vca_env.release();
    }

    /// Silence immediately.
    pub fn reset(&mut self) {
        self.flt_env.reset();
        self.vca_env.reset();
        self.pitch_env.reset();
        self.filter.reset();
        self.shaper.reset();
        self.osc1.reset_phase();
        self.osc2.reset_phase();
    }

    /// True while the voice can still make sound.
    pub fn is_active(&self) -> bool {
        self.flt_env.is_active() || self.vca_env.is_active()
    }

    /// Advance the modulation sources by one block and total their
    /// contributions into the four values the audio path reads.
    pub fn tick_block(&mut self) {
        self.lfo1.tick_block();
        self.lfo2.tick_block();
        self.slope.tick_block();

        let mut cut = 0.0f32;
        let mut pitch = 0.0f32;
        let mut amp = 1.0f32;
        let mut fm = 1.0f32;
        accumulate(
            self.dest1,
            self.depth1 * self.lfo1.value(),
            &mut cut,
            &mut pitch,
            &mut amp,
            &mut fm,
        );
        accumulate(
            self.dest2,
            self.depth2 * self.lfo2.value(),
            &mut cut,
            &mut pitch,
            &mut amp,
            &mut fm,
        );
        accumulate(
            self.dest3,
            self.depth3 * self.slope.value(),
            &mut cut,
            &mut pitch,
            &mut amp,
            &mut fm,
        );

        self.mod_cut_oct = cut;
        self.mod_pitch_semis = pitch;
        // A modulation source that can drive the amp or the FM amount below
        // zero would invert the signal rather than silence it, which is not
        // what "depth" means on a level control.
        self.mod_amp = amp.max(0.0);
        self.mod_fm = fm.max(0.0);
    }

    /// Advance one sample and return the voice's output.
    #[inline(always)]
    pub fn tick(&mut self) -> f32 {
        let env_f = self.flt_env.tick();
        let env_a = self.vca_env.tick();
        let env_p = self.pitch_env.tick();

        // Pitch: the step's semitones, plus the pitch envelope (its own
        // decay, scaled by PIT.ENV), plus whatever the modulators asked for.
        let semis = self.pitch_semis + self.pitch_env_semis * env_p + self.mod_pitch_semis;
        let ratio = fast::semitone_ratio(semis);

        self.osc1.set_freq(self.osc1_hz * ratio);
        self.osc2.set_freq(self.osc2_hz * self.detune_ratio * ratio);

        let o2 = self.osc2.tick();
        let o1 = self.osc1.tick_with_bias(self.fm_turns * self.mod_fm * o2);
        let n = self.noise.tick();

        // The shaper, at oscillator level. Both inputs are taken after their
        // own level knob, so `OSC2.LVL` sets how much OSC2 is in the mix *and*
        // how hard it modulates — and the modulator is scaled by the filter
        // envelope, so the modulation follows the note instead of running
        // through its tail. `other` is the oscillator the shaper is not
        // shaping, which still reaches the mix at its own level.
        let (c_raw, m_raw, c_lvl, m_lvl, other) = match self.shape_src {
            ShapeSrc::Osc1ByOsc2 => (o1, o2, self.lvl1, self.lvl2, o2 * self.lvl2),
            ShapeSrc::Osc2ByOsc1 => (o2, o1, self.lvl2, self.lvl1, o1 * self.lvl1),
        };
        let carrier = c_raw * c_lvl;
        let shaped = self.shaper.tick(carrier, m_raw * m_lvl * env_f);
        let mix = carrier + self.shape_mix * (shaped - carrier) + other + n * self.lvl3;

        // Cutoff is exponential in the modulation, which is what keeps a
        // filter sweep sounding even across its range.
        let cutoff =
            self.cutoff_hz * fast::exp2_approx(self.env_amt_oct * env_f + self.mod_cut_oct);
        self.filter.set_cutoff(cutoff, SAMPLE_RATE);
        let filtered = self.filter.tick(mix);

        // The clip after the filter is a limiter now, not the drive stage it
        // was: `DRIVE` belongs to the shaper, and a resonant filter can ring
        // well past unity whatever went into it.
        fast::soft_clip(filtered) * env_a * self.mod_amp
    }

    /// The pitch offset of the last trigger, in semitones.
    pub fn pitch_semis(&self) -> f32 {
        self.pitch_semis
    }
}

/// Free-running or reset-on-gate, from a two-state parameter.
fn lfo_mode(v: f32) -> LfoMode {
    if v > 0.5 {
        LfoMode::Trig
    } else {
        LfoMode::Free
    }
}

/// Add one modulator's contribution to whichever total it points at.
#[inline(always)]
fn accumulate(dest: Dest, v: f32, cut: &mut f32, pitch: &mut f32, amp: &mut f32, fm: &mut f32) {
    match dest {
        Dest::Cutoff => *cut += MOD_CUTOFF_OCT * v,
        Dest::Pitch => *pitch += MOD_PITCH_SEMIS * v,
        Dest::Amp => *amp += v,
        Dest::Fm => *fm += v,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::params::default_params;
    use std::vec::Vec;

    /// A voice with the factory patch, plus whatever a test overrides.
    fn voice_with(overrides: &[(usize, f32)]) -> Voice {
        let mut p = default_params();
        for (i, v) in overrides {
            p[*i] = *v;
        }
        let mut v = Voice::new();
        v.control(&p);
        v
    }

    /// Render `seconds` of a voice after one trigger, tracking peak and
    /// energy. Block-rate modulators advance exactly as the engine drives
    /// them.
    fn render(v: &mut Voice, seconds: f32) -> (f32, f32) {
        let n = (seconds * SAMPLE_RATE) as usize;
        let mut peak = 0.0f32;
        let mut energy = 0.0f32;
        let mut i = 0;
        while i < n {
            v.tick_block();
            for _ in 0..BLOCK {
                if i >= n {
                    break;
                }
                let s = v.tick();
                assert!(s.is_finite(), "non-finite sample at {i}");
                peak = peak.max(libm::fabsf(s));
                energy += s * s;
                i += 1;
            }
        }
        (peak, energy)
    }

    #[test]
    fn silent_until_triggered() {
        let mut v = voice_with(&[]);
        let (peak, _) = render(&mut v, 0.2);
        assert_eq!(peak, 0.0, "an untriggered voice made sound");
    }

    #[test]
    fn velocity_scales_the_output() {
        let mut loud = voice_with(&[]);
        loud.trigger(0.0, 1.0);
        let (loud_peak, _) = render(&mut loud, 0.05);

        let mut quiet = voice_with(&[]);
        quiet.trigger(0.0, 0.25);
        let (quiet_peak, _) = render(&mut quiet, 0.05);

        assert!(loud_peak > 0.0, "a full-velocity hit was silent");
        assert!(
            quiet_peak < loud_peak,
            "velocity did not scale: {quiet_peak} vs {loud_peak}"
        );
    }

    #[test]
    fn trigger_mode_decays_to_silence() {
        let mut v = voice_with(&[(P_VCA_DEC, 0.2)]);
        v.trigger(0.0, 1.0);
        let (peak, _) = render(&mut v, 6.0);
        assert!(peak > 0.0);
        assert!(!v.is_active(), "a one-shot gesture never ended");
        assert_eq!(v.tick(), 0.0, "still sounding after the envelope ran out");
    }

    #[test]
    fn gate_mode_holds_until_release() {
        let mut v = voice_with(&[(P_GATE_MODE, 1.0), (P_VCA_DEC, 0.1)]);
        v.trigger(0.0, 1.0);
        // Well past the decay a trigger-mode voice would have run.
        let (peak, _) = render(&mut v, 1.0);
        assert!(peak > 0.0);
        assert!(v.is_active(), "the gate closed on its own");

        v.release();
        let (_, after) = render(&mut v, 6.0);
        assert!(!v.is_active(), "release did not end the note");
        assert!(after > 0.0, "release cut the note dead instead of decaying");
    }

    #[test]
    fn a_gate_that_never_closes_is_bounded() {
        let mut v = voice_with(&[(P_GATE_MODE, 1.0)]);
        v.trigger(0.0, 1.0);
        render(&mut v, GATED_MAX_HOLD_S + 1.0);
        assert!(!v.is_active(), "the watchdog did not fire");
    }

    #[test]
    fn twelve_semitones_up_doubles_the_frequency() {
        // A pure sine with the filter wide open and every modulator at zero,
        // so the only thing moving the pitch is the step's semitones.
        let patch = [
            (P_OSC1_WAV, 0.0),
            (P_OSC1_FRQ, 0.5),
            (P_CUTOFF, 1.0),
            (P_ENV_AMT, 0.5),
            (P_PITCH_ENV, 0.5),
            (P_VCA_DEC, 1.0),
            (P_LFO1_DEP, 0.5),
            (P_LFO2_DEP, 0.5),
            (P_SLP_DEP, 0.5),
        ];

        let crossings = |semis: f32| -> usize {
            let mut v = voice_with(&patch);
            v.trigger(semis, 1.0);
            let mut prev = 0.0f32;
            let mut n = 0usize;
            for _ in 0..(SAMPLE_RATE as usize / 2) {
                v.tick_block();
                for _ in 0..BLOCK {
                    let s = v.tick();
                    if prev < 0.0 && s >= 0.0 {
                        n += 1;
                    }
                    prev = s;
                }
            }
            n
        };

        let base = crossings(0.0) as f32;
        let octave = crossings(12.0) as f32;
        assert!(base > 10.0, "the base voice made no sound: {base}");
        let ratio = octave / base;
        assert!((ratio - 2.0).abs() < 0.1, "an octave was {ratio}x, not 2x");
    }

    #[test]
    fn extreme_parameters_stay_finite_and_bounded() {
        for value in [0.0f32, 1.0f32] {
            let mut p = default_params();
            for slot in p.iter_mut() {
                *slot = value;
            }
            let mut v = Voice::new();
            v.control(&p);
            v.trigger(0.0, 1.0);
            let (peak, _) = render(&mut v, 0.5);
            assert!(
                peak <= 1.0 + 1e-3,
                "output escaped unity at {value}: {peak}"
            );
        }
    }

    #[test]
    fn a_reset_lfo_restarts_on_the_gate_and_a_free_one_does_not() {
        // Both LFOs run at 10 Hz, so forty blocks is a quarter of the way
        // through a cycle — far enough from the start that a reset is
        // unmistakable in the value.
        fn value_after_gate(p: &mut [f32; NUM_PARAMS], mode: f32) -> f32 {
            p[P_LFO1_MODE] = mode;
            let mut v = Voice::new();
            v.control(p);
            for _ in 0..40 {
                v.tick_block();
            }
            v.trigger(0.0, 1.0);
            v.tick_block();
            v.lfo1.value()
        }

        let mut p = default_params();
        p[P_LFO1_RATE] = 1.0;

        let free = value_after_gate(&mut p, 0.0);
        let reset = value_after_gate(&mut p, 1.0);

        // A triangle starts at -1 at phase zero, so a reset LFO reads the
        // bottom of its cycle immediately after the gate.
        assert!(
            reset < -0.9,
            "a reset LFO did not restart at zero phase: {reset}"
        );
        assert!(
            free > -0.5,
            "a free-running LFO was reset by the gate: {free}"
        );
    }

    #[test]
    fn the_slope_falls_and_restarts_on_a_gate() {
        let mut s = Slope::new();
        s.set_rate(1.0);
        s.trigger();
        let first = s.value();
        assert_eq!(first, 1.0);
        for _ in 0..10 {
            s.tick_block();
        }
        assert!(s.value() < first, "the slope did not fall");
        s.trigger();
        assert_eq!(s.value(), 1.0, "the gate did not restart the slope");
    }

    #[test]
    fn every_waveform_is_bounded() {
        for w in [Wave::Sine, Wave::Triangle, Wave::Saw, Wave::Square] {
            let mut o = Osc::new();
            o.set_wave(w);
            o.set_freq(3000.0);
            for _ in 0..10_000 {
                let s = o.tick_with_bias(0.37);
                assert!(s.abs() <= 1.6, "{w:?} escaped: {s}");
            }
        }
    }

    #[test]
    fn a_zero_frequency_oscillator_does_not_divide_by_zero() {
        let mut o = Osc::new();
        o.set_wave(Wave::Saw);
        o.set_freq(0.0);
        for _ in 0..100 {
            assert!(o.tick().is_finite());
        }
    }

    #[test]
    fn destinations_quantise_onto_exactly_four_options() {
        assert_eq!(Dest::from_param(0.0), Dest::Cutoff);
        assert_eq!(Dest::from_param(1.0 / 3.0), Dest::Pitch);
        assert_eq!(Dest::from_param(2.0 / 3.0), Dest::Amp);
        assert_eq!(Dest::from_param(1.0), Dest::Fm);
    }

    #[test]
    fn waveforms_quantise_onto_exactly_four_options() {
        assert_eq!(Wave::from_param(0.0), Wave::Sine);
        assert_eq!(Wave::from_param(1.0 / 3.0), Wave::Triangle);
        assert_eq!(Wave::from_param(2.0 / 3.0), Wave::Saw);
        assert_eq!(Wave::from_param(1.0), Wave::Square);
    }

    /// Render `seconds` of a voice after one trigger, returning every sample.
    ///
    /// The peak-and-energy [`render`] is enough for most of these, but a test
    /// that asks whether two patches differ needs the samples themselves.
    fn samples(v: &mut Voice, seconds: f32) -> Vec<f32> {
        let n = (seconds * SAMPLE_RATE) as usize;
        let mut out = Vec::with_capacity(n);
        let mut i = 0;
        while i < n {
            v.tick_block();
            for _ in 0..BLOCK {
                if i >= n {
                    break;
                }
                let s = v.tick();
                assert!(s.is_finite(), "non-finite sample at {i}");
                out.push(s);
                i += 1;
            }
        }
        out
    }

    #[test]
    fn shape_src_quantises_onto_exactly_two_options() {
        assert_eq!(ShapeSrc::from_param(0.0), ShapeSrc::Osc1ByOsc2);
        assert_eq!(ShapeSrc::from_param(1.0), ShapeSrc::Osc2ByOsc1);
    }

    #[test]
    fn the_shaper_is_bypassed_at_zero_mix() {
        // `DRIVE` belongs to the shaper now, so with the stage bypassed it has
        // to do nothing at all — which is also the check that bypass is
        // bit-transparent rather than a crossfade against a shaped signal.
        let mut quiet = voice_with(&[(P_SHAPE_MIX, 0.0), (P_DRIVE, 0.0)]);
        quiet.trigger(0.0, 1.0);
        let a = samples(&mut quiet, 0.2);

        let mut loud = voice_with(&[(P_SHAPE_MIX, 0.0), (P_DRIVE, 1.0)]);
        loud.trigger(0.0, 1.0);
        let b = samples(&mut loud, 0.2);

        assert!(
            a.iter().any(|&s| s != 0.0),
            "the bypassed voice made no sound"
        );
        assert_eq!(a, b, "drive reached the output through a bypassed shaper");
    }

    #[test]
    fn the_shaper_changes_the_voice_when_its_mix_is_up() {
        let mut dry = voice_with(&[(P_SHAPE_MIX, 0.0)]);
        dry.trigger(0.0, 1.0);
        let a = samples(&mut dry, 0.2);

        let mut wet = voice_with(&[(P_SHAPE_MIX, 1.0), (P_OSC2_LVL, 0.8)]);
        wet.trigger(0.0, 1.0);
        let b = samples(&mut wet, 0.2);

        assert_ne!(a, b, "a shaper at full mix left the voice untouched");
    }

    #[test]
    fn the_source_selects_which_oscillator_is_the_carrier() {
        // OSC1 silenced and OSC2 up. With OSC1 as the carrier there is nothing
        // to shape, so the mix is OSC2 alone; with OSC2 as the carrier the
        // shaper has something to work on. The fold position is used because it
        // reads the carrier and nothing else.
        let forward = [
            (P_SHAPE_MIX, 1.0),
            (P_SHAPE_ALG, 1.0 / 3.0),
            (P_OSC1_LVL, 0.0),
            (P_OSC2_LVL, 0.8),
        ];
        let mut a = voice_with(&forward);
        a.trigger(0.0, 1.0);
        let a = samples(&mut a, 0.2);

        let mut reversed_patch = forward.to_vec();
        reversed_patch.push((P_SHAPE_SRC, 1.0));
        let mut b = voice_with(&reversed_patch);
        b.trigger(0.0, 1.0);
        let b = samples(&mut b, 0.2);

        assert!(
            a.iter().any(|&s| s != 0.0),
            "the forward case made no sound"
        );
        assert_ne!(a, b, "reversing the source did not change what was shaped");
    }

    #[test]
    fn a_silent_modulator_mutes_the_ring_algorithms_but_not_the_fold() {
        // The trap this stage has, pinned. `OSC2.LVL` at its factory zero makes
        // the modulator silent, and both ring algorithms are then zero by
        // construction: the analog ring reads `diode(2c) + diode(-2c)` with
        // mirror-image ADAA states, and the digital ring reads `c · 0`. The fold
        // reads the carrier alone and is unaffected. A patch that reaches for a
        // ring position without a modulator should be silent, not quietly wrong.
        let peak_at = |alg: f32| -> f32 {
            let mut v = voice_with(&[(P_SHAPE_MIX, 1.0), (P_SHAPE_ALG, alg), (P_OSC2_LVL, 0.0)]);
            v.trigger(0.0, 1.0);
            let (peak, _) = render(&mut v, 0.2);
            peak
        };

        // 1/3 is the fold, 2/3 the analog ring, 1.0 the digital ring.
        assert!(
            peak_at(1.0 / 3.0) > 0.0,
            "the fold went silent without a modulator"
        );
        assert!(
            peak_at(2.0 / 3.0) < 1.0e-6,
            "the analog ring sounded without a modulator: {}",
            peak_at(2.0 / 3.0)
        );
        assert!(
            peak_at(1.0) < 1.0e-6,
            "the digital ring sounded without a modulator: {}",
            peak_at(1.0)
        );
    }
}

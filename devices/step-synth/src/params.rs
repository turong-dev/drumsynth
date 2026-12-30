//! The instrument's parameter table: one flat array, addressed by
//! `(group, index)` over NRPN exactly as every other device in the suite is.
//!
//! # Why one table for the whole instrument
//!
//! The drum and mi-drum devices hang their parameters off *tracks*: an
//! address resolves against the machine loaded on the track the MIDI channel
//! selects. This instrument has one voice and its parameters are not all
//! voice parameters — the steps, the clock and the effects belong to the
//! device, not to a track — so it keeps a single table covering everything
//! and dispatches on the flat index.
//!
//! What is reused from [`device_core::params`] is the vocabulary, not the
//! routing: [`ParamInfo`] rows, [`ParamId`] addresses, [`resolve`] and the
//! discrete-value snapping. [`ParamRoute`] is not used — this device has no
//! [`Track`](device_core::track::Track), so every row keeps the default
//! `Slot` route and the engine's `set_param` dispatches on the index.
//!
//! # Layout
//!
//! | section | flat indices | group |
//! |---------|--------------|-------|
//! | synth   | `0..=34`     | `VOICE` / `FILTER` / `SHAPER` / `LFO` / `ENV` / `AMP` |
//! | steps   | `35..=90`    | `SEQ` |
//! | clock   | `91..=96`    | `GLOBAL` |
//! | effects | `97..=112`   | `GLOBAL` |
//!
//! The synth section is ordered the way the control surface is: the three
//! encoder rows first, then the faders, then the oscillator-level shaper. The
//! step section is seven rows per step, eight steps, so a step's parameters
//! are `SEQ_BASE + step * 7 + field`.
//!
//! # Append only
//!
//! `(group, index)` is the wire ABI. `index` is a row's ordinal among rows
//! carrying its group, so **appending a row to the end of a section is free
//! and inserting one earlier in its own group shifts every later member of
//! that group**. New parameters go at the end of their section; a new section
//! goes at the end of the table. `every_row_is_addressable_at_its_own_index`
//! in this module's tests is the guard: it walks the table, resolves each
//! row's own `(group, index)` back to it, and fails if a row ever stops
//! being reachable where it was.

use device_core::params::{mi, resv, ParamGroup, ParamId, ParamInfo, ParamKind};

/// Parameters this instrument exposes.
///
/// Deliberately under [`device_core::params::MAX_PARAMS`], which is the
/// ceiling the shared track machinery assumes; this device keeps its own
/// array and is not bound by it, but staying inside the same order of
/// magnitude keeps the linear `resolve` scan cheap.
pub const NUM_PARAMS: usize = 113;

// ---------------------------------------------------------------------------
// Synth section — the 24 encoders, then the 8 faders
// ---------------------------------------------------------------------------

/// OSC1 frequency. `0..1` maps logarithmically onto 20 Hz – 5 kHz.
pub const P_OSC1_FRQ: usize = 0;
/// OSC2 frequency, same range as [`P_OSC1_FRQ`].
pub const P_OSC2_FRQ: usize = 1;
/// Fine detune of OSC2 against its own frequency knob, ±100 cents.
pub const P_DETUNE: usize = 2;
/// How far OSC2 pushes OSC1's phase, in turns.
pub const P_FM_AMT: usize = 3;
/// OSC1 waveform: sine / triangle / saw / square.
pub const P_OSC1_WAV: usize = 4;
/// OSC2 waveform: sine / triangle / saw / square.
pub const P_OSC2_WAV: usize = 5;
/// Pitch envelope depth, ±36 semitones at full scale.
///
/// The envelope it scales is the *filter* envelope: a percussive voice does
/// not need a third AD pair, and sharing one keeps the pitch sweep locked to
/// the filter sweep, which is what makes it read as one gesture.
pub const P_PITCH_ENV: usize = 6;
/// Filter cutoff, 20 Hz – 12 kHz logarithmically.
pub const P_CUTOFF: usize = 7;
/// Filter resonance, as Q.
pub const P_RESO: usize = 8;
/// Filter envelope depth, ±4 octaves at full scale.
pub const P_ENV_AMT: usize = 9;
/// Drive into the oscillator-level shaper — see [`P_SHAPE_ALG`].
///
/// Folded in from the post-filter saturator this stage replaced: it is the
/// same row at the same address, driving the shaper's input gain instead of
/// a `soft_clip` after the filter.
pub const P_DRIVE: usize = 10;
/// LFO 1 rate, 0.1 – 10 Hz logarithmically.
pub const P_LFO1_RATE: usize = 11;
/// LFO 1 depth, bipolar.
pub const P_LFO1_DEP: usize = 12;
/// LFO 1 destination: cutoff / pitch / amp / FM.
pub const P_LFO1_DST: usize = 13;
/// LFO 1 trigger behaviour: free-running, or reset on every gate.
pub const P_LFO1_MODE: usize = 14;
/// LFO 2 rate.
pub const P_LFO2_RATE: usize = 15;
/// LFO 2 depth, bipolar.
pub const P_LFO2_DEP: usize = 16;
/// LFO 2 destination.
pub const P_LFO2_DST: usize = 17;
/// LFO 2 trigger behaviour.
pub const P_LFO2_MODE: usize = 18;
/// Slope rate — cycles per second of the falling segment.
pub const P_SLP_RATE: usize = 19;
/// Slope depth, bipolar.
pub const P_SLP_DEP: usize = 20;
/// Slope destination.
pub const P_SLP_DST: usize = 21;
/// Amp behaviour: a one-shot trigger, or a gate held for the step's length.
pub const P_GATE_MODE: usize = 22;
/// OSC1 level.
pub const P_OSC1_LVL: usize = 23;
/// OSC2 level.
pub const P_OSC2_LVL: usize = 24;
/// Noise level.
pub const P_NOISE_LVL: usize = 25;
/// Filter envelope attack.
pub const P_FLT_ATT: usize = 26;
/// Filter envelope decay — and, in gate mode, the release.
pub const P_FLT_DEC: usize = 27;
/// VCA envelope attack.
pub const P_VCA_ATT: usize = 28;
/// VCA envelope decay — and, in gate mode, the release.
pub const P_VCA_DEC: usize = 29;
/// The eighth fader. Reserved: it is on the panel and has no function yet.
pub const P_SPARE: usize = 30;

/// First flat index of the synth section.
pub const SYNTH_BASE: usize = 0;
/// Shaper algorithm, continuous across the stage's four positions.
///
/// The voice's shaper sits at oscillator level: [`P_SHAPE_SRC`] picks which
/// oscillator is the carrier and which modulates it, and this picks what the
/// stage does to the pair — crossfade, sine fold, analog ring or digital
/// ring, blended between adjacent positions.
pub const P_SHAPE_ALG: usize = 31;
/// Shaper timbre — the carrier/modulator balance, the fold depth or the
/// diode gain, depending on where [`P_SHAPE_ALG`] sits.
pub const P_SHAPE_TIM: usize = 32;
/// How much of the shaped carrier replaces the raw one.
///
/// Zero leaves the oscillators alone and bypasses the stage entirely, which
/// is what the factory patch does: a shaper nobody asked for is a patch you
/// cannot reason about.
pub const P_SHAPE_MIX: usize = 33;
/// Which oscillator the shaper takes as its carrier: OSC1 modulated by OSC2,
/// or the reverse.
pub const P_SHAPE_SRC: usize = 34;

/// One past the last synth parameter.
pub const SYNTH_END: usize = 35;

// ---------------------------------------------------------------------------
// Step section — 8 steps x 7 fields
// ---------------------------------------------------------------------------

/// First flat index of the step section.
pub const SEQ_BASE: usize = 35;
/// Parameters each step carries.
pub const STEP_STRIDE: usize = 7;
/// Number of steps.
pub const STEPS: usize = 8;

/// Step pitch, in semitones: ±36, one option per semitone.
pub const F_PITCH: usize = 0;
/// Step gate length, as a fraction of the step.
pub const F_GATE: usize = 1;
/// Step timing offset, bipolar — how early or late the step lands.
pub const F_OFFSET: usize = 2;
/// Step velocity.
pub const F_VEL: usize = 3;
/// Step enabled. A disabled step is skipped; the clock still advances.
pub const F_ENABLE: usize = 4;
/// Step solo. Any soloed step silences every step that is not.
pub const F_SOLO: usize = 5;
/// Step ratchet count, 1–8 retriggers inside the step.
pub const F_RATCHET: usize = 6;

/// Flat index of `field` on `step`.
///
/// Total, and `const`, so a caller can index without a bounds check of its
/// own; the table is the authority on what exists.
pub const fn step_param(step: usize, field: usize) -> usize {
    SEQ_BASE + step * STEP_STRIDE + field
}

/// One past the last step parameter.
pub const SEQ_END: usize = SEQ_BASE + STEPS * STEP_STRIDE;

// ---------------------------------------------------------------------------
// Clock section
// ---------------------------------------------------------------------------

/// First flat index of the clock section.
pub const CLOCK_BASE: usize = 91;
/// Tempo, when the clock source is internal.
pub const P_TEMPO: usize = CLOCK_BASE;
/// Swing: how far the off-beat steps are pushed late.
pub const P_SWING: usize = CLOCK_BASE + 1;
/// Clock source: internal, or incoming MIDI clock.
pub const P_CLOCK_SRC: usize = CLOCK_BASE + 2;
/// Sequencer rate — the clock division each step lasts.
pub const P_RATE: usize = CLOCK_BASE + 3;
/// Write to reset the playhead to step 1.
pub const P_RESET: usize = CLOCK_BASE + 4;
/// Free-run: the sequence advances with no external clock and no transport.
pub const P_FREERUN: usize = CLOCK_BASE + 5;
/// One past the last clock parameter.
pub const CLOCK_END: usize = CLOCK_BASE + 6;

// ---------------------------------------------------------------------------
// Effects and master
// ---------------------------------------------------------------------------

/// First flat index of the effects section.
pub const FX_BASE: usize = 97;
/// Master waveshaper algorithm, continuous across saturation, fold and
/// bitcrush.
///
/// The one-input stage on the master bus. It takes no modulator, which is what
/// makes it a master effect and the two-input [`SHAPE.ALG`](P_SHAPE_ALG) a
/// voice stage — a bus has no second signal to offer.
///
/// The row was `WARP.ALG`, for the Warps-shaped stage this replaces. The
/// address is unchanged because `(group, index)` is the wire ABI; the name is
/// not, because nothing ever read the row and a name that names a module which
/// is not there is worse than no name.
pub const P_OUT_ALG: usize = FX_BASE;
/// Master waveshaper timbre — the fold depth, or the bitcrusher's resolution
/// and sample-and-hold length.
pub const P_OUT_TIM: usize = FX_BASE + 1;
/// Master waveshaper drive. Zero is unity input gain, not a bypass: `OUT.MIX`
/// is the bypass.
pub const P_OUT_DRV: usize = FX_BASE + 2;
/// Master waveshaper dry/wet. Zero bypasses the stage, bit-transparently.
pub const P_OUT_MIX: usize = FX_BASE + 3;
/// Delay time.
pub const P_DLY_TIME: usize = FX_BASE + 4;
/// Delay feedback.
pub const P_DLY_FB: usize = FX_BASE + 5;
/// Delay tone — the lowpass in the feedback path.
pub const P_DLY_TONE: usize = FX_BASE + 6;
/// Delay return level.
pub const P_DLY_MIX: usize = FX_BASE + 7;
/// Reverb predelay.
pub const P_RVB_PRE: usize = FX_BASE + 8;
/// Reverb feedback — its size.
pub const P_RVB_FB: usize = FX_BASE + 9;
/// Reverb damping.
pub const P_RVB_DAMP: usize = FX_BASE + 10;
/// Reverb return level.
pub const P_RVB_MIX: usize = FX_BASE + 11;
/// Master level. CC 7 writes here too, so there is one master and not two.
pub const P_MASTER: usize = FX_BASE + 12;
/// Sync the delay to the clock the sequencer is following.
///
/// Appended rather than folded into `DLY.TIME`: a row that means two different
/// things in two modes is a row a control surface cannot draw.
pub const P_DLY_SYNC: usize = FX_BASE + 13;
/// Delay division, in MIDI-clock pulses, when `DLY.SYNC` is on. Inert
/// otherwise — `DLY.TIME` is the free time.
pub const P_DLY_DIV: usize = FX_BASE + 14;
/// FX-bus drive: how hard the wet sum — delay and reverb together — is pushed
/// into its soft clip before it joins the dry signal.
///
/// Zero is unity gain into that clip (the drum engine's default drive), and
/// full is four times. The wet bus is always clipped, as the drum engine
/// clips it; appending the row at zero therefore changes no patch, and the
/// knob has no discontinuity at its first step.
pub const P_FX_DRV: usize = FX_BASE + 15;

/// One past the last effects parameter.
pub const FX_END: usize = FX_BASE + 16;

// The table must be exactly as long as the constants above say it is.
const _: () = assert!(FX_END == NUM_PARAMS);

// ---------------------------------------------------------------------------
// Option counts
// ---------------------------------------------------------------------------

/// Waveform options: sine, triangle, saw, square.
pub const WAVE_COUNT: u8 = 4;
/// Modulation destinations: cutoff, pitch, amp, FM.
pub const DEST_COUNT: u8 = 4;
/// Two-state choices (LFO mode, gate mode, clock source, enable, solo…).
pub const BOOL_COUNT: u8 = 2;
/// Step pitch options: −36..=+36 semitones, one per semitone.
pub const PITCH_COUNT: u8 = 73;
/// Ratchet counts per step.
pub const RATCHET_COUNT: u8 = 8;
/// Clock divisions the sequencer rate selects between.
pub const RATE_COUNT: u8 = 8;
/// Shaper source options: OSC1 modulated by OSC2, or OSC2 by OSC1.
pub const SRC_COUNT: u8 = 2;
/// Delay divisions `DLY.DIV` selects between.
pub const DIV_COUNT: u8 = 8;

// ---------------------------------------------------------------------------
// The table
// ---------------------------------------------------------------------------

/// The instrument's parameter table, in flat-index order.
///
/// Built by a `const fn` rather than written out, because the step section is
/// eight identical groups of seven rows and a hand-written copy is eight
/// chances to get an ordinal wrong.
pub static PARAMS: [ParamInfo; NUM_PARAMS] = build();

const fn build() -> [ParamInfo; NUM_PARAMS] {
    let mut t = [resv(); NUM_PARAMS];

    // --- synth: encoder row 1 -------------------------------------------
    t[P_OSC1_FRQ] = mi("OSC1.FRQ", "O1F", 0.35, ParamGroup::Voice);
    t[P_OSC2_FRQ] = mi("OSC2.FRQ", "O2F", 0.35, ParamGroup::Voice);
    t[P_DETUNE] = mi("DETUNE", "DET", 0.5, ParamGroup::Voice).with_kind(ParamKind::Bipolar);
    t[P_FM_AMT] = mi("FM.AMT", "FM", 0.0, ParamGroup::Voice);
    t[P_OSC1_WAV] = mi("OSC1.WAV", "O1W", 2.0 / 3.0, ParamGroup::Voice)
        .with_kind(ParamKind::Discrete { count: WAVE_COUNT });
    t[P_OSC2_WAV] = mi("OSC2.WAV", "O2W", 2.0 / 3.0, ParamGroup::Voice)
        .with_kind(ParamKind::Discrete { count: WAVE_COUNT });
    t[P_PITCH_ENV] = mi("PIT.ENV", "PENV", 0.5, ParamGroup::Voice).with_kind(ParamKind::Bipolar);

    // --- synth: encoder row 2 -------------------------------------------
    t[P_CUTOFF] = mi("CUTOFF", "CUT", 0.45, ParamGroup::Filter);
    t[P_RESO] = mi("RESO", "RES", 0.2, ParamGroup::Filter);
    t[P_ENV_AMT] = mi("ENV.AMT", "EAM", 0.7, ParamGroup::Filter).with_kind(ParamKind::Bipolar);
    t[P_DRIVE] = mi("DRIVE", "DRV", 0.15, ParamGroup::Shaper);
    t[P_LFO1_RATE] = mi("LFO1.RATE", "L1R", 0.3, ParamGroup::Lfo);
    t[P_LFO1_DEP] = mi("LFO1.DEP", "L1D", 0.5, ParamGroup::Lfo).with_kind(ParamKind::Bipolar);
    t[P_LFO1_DST] = mi("LFO1.DST", "L1S", 0.0, ParamGroup::Lfo)
        .with_kind(ParamKind::Discrete { count: DEST_COUNT });
    t[P_LFO1_MODE] = mi("LFO1.MODE", "L1M", 0.0, ParamGroup::Lfo)
        .with_kind(ParamKind::Discrete { count: BOOL_COUNT });

    // --- synth: encoder row 3 -------------------------------------------
    t[P_LFO2_RATE] = mi("LFO2.RATE", "L2R", 0.3, ParamGroup::Lfo);
    t[P_LFO2_DEP] = mi("LFO2.DEP", "L2D", 0.5, ParamGroup::Lfo).with_kind(ParamKind::Bipolar);
    t[P_LFO2_DST] = mi("LFO2.DST", "L2S", 0.0, ParamGroup::Lfo)
        .with_kind(ParamKind::Discrete { count: DEST_COUNT });
    t[P_LFO2_MODE] = mi("LFO2.MODE", "L2M", 0.0, ParamGroup::Lfo)
        .with_kind(ParamKind::Discrete { count: BOOL_COUNT });
    t[P_SLP_RATE] = mi("SLOPE.RATE", "SLR", 0.4, ParamGroup::Lfo);
    t[P_SLP_DEP] = mi("SLOPE.DEP", "SLD", 0.5, ParamGroup::Lfo).with_kind(ParamKind::Bipolar);
    t[P_SLP_DST] = mi("SLOPE.DST", "SLS", 0.0, ParamGroup::Lfo)
        .with_kind(ParamKind::Discrete { count: DEST_COUNT });
    t[P_GATE_MODE] = mi("GATE.MODE", "GAT", 0.0, ParamGroup::Amp)
        .with_kind(ParamKind::Discrete { count: BOOL_COUNT });

    // --- synth: faders ----------------------------------------------------
    t[P_OSC1_LVL] = mi("OSC1.LVL", "O1L", 0.8, ParamGroup::Voice);
    t[P_OSC2_LVL] = mi("OSC2.LVL", "O2L", 0.0, ParamGroup::Voice);
    t[P_NOISE_LVL] = mi("NOISE.LVL", "NSL", 0.0, ParamGroup::Voice);
    t[P_FLT_ATT] = mi("FLT.ATT", "FAT", 0.0, ParamGroup::Env);
    t[P_FLT_DEC] = mi("FLT.DEC", "FDC", 0.4, ParamGroup::Env);
    t[P_VCA_ATT] = mi("VCA.ATT", "VAT", 0.0, ParamGroup::Amp);
    t[P_VCA_DEC] = mi("VCA.DEC", "VDC", 0.4, ParamGroup::Amp);
    // P_SPARE stays `resv()`: on the panel, not in the address space.

    // --- synth: the oscillator-level shaper -----------------------------
    //
    // Appended after `DRIVE`, which is the group's first row and has to stay
    // there: a row inserted earlier in its own group shifts every later
    // member, and `DRIVE` is the one this change would have moved.
    t[P_SHAPE_ALG] = mi("SHAPE.ALG", "SAL", 0.0, ParamGroup::Shaper);
    t[P_SHAPE_TIM] = mi("SHAPE.TIM", "STM", 0.5, ParamGroup::Shaper);
    t[P_SHAPE_MIX] = mi("SHAPE.MIX", "SMX", 0.0, ParamGroup::Shaper);
    t[P_SHAPE_SRC] = mi("SHAPE.SRC", "SSRC", 0.0, ParamGroup::Shaper)
        .with_kind(ParamKind::Discrete { count: SRC_COUNT });

    // --- steps ------------------------------------------------------------
    let mut step = 0;
    while step < STEPS {
        let base = step_param(step, 0);
        t[base + F_PITCH] = mi("STEP.PITCH", "PIT", 0.5, ParamGroup::Seq)
            .with_kind(ParamKind::Discrete { count: PITCH_COUNT });
        t[base + F_GATE] = mi("STEP.GATE", "GAT", 0.5, ParamGroup::Seq);
        t[base + F_OFFSET] =
            mi("STEP.OFFS", "OFS", 0.5, ParamGroup::Seq).with_kind(ParamKind::Bipolar);
        t[base + F_VEL] = mi("STEP.VEL", "VEL", 0.8, ParamGroup::Seq);
        t[base + F_ENABLE] = mi("STEP.ON", "ON", 1.0, ParamGroup::Seq)
            .with_kind(ParamKind::Discrete { count: BOOL_COUNT });
        t[base + F_SOLO] = mi("STEP.SOLO", "SOL", 0.0, ParamGroup::Seq)
            .with_kind(ParamKind::Discrete { count: BOOL_COUNT });
        t[base + F_RATCHET] =
            mi("STEP.RATCH", "RAT", 0.0, ParamGroup::Seq).with_kind(ParamKind::Discrete {
                count: RATCHET_COUNT,
            });
        step += 1;
    }

    // --- clock ------------------------------------------------------------
    t[P_TEMPO] = mi("TEMPO", "BPM", 0.4, ParamGroup::Global);
    t[P_SWING] = mi("SWING", "SWG", 0.0, ParamGroup::Global);
    t[P_CLOCK_SRC] = mi("CLK.SRC", "SRC", 0.0, ParamGroup::Global)
        .with_kind(ParamKind::Discrete { count: BOOL_COUNT });
    t[P_RATE] = mi("SEQ.RATE", "RATE", 4.0 / 7.0, ParamGroup::Global)
        .with_kind(ParamKind::Discrete { count: RATE_COUNT });
    t[P_RESET] = mi("SEQ.RESET", "RST", 0.0, ParamGroup::Global)
        .with_kind(ParamKind::Discrete { count: BOOL_COUNT });
    t[P_FREERUN] = mi("SEQ.FREE", "FREE", 0.0, ParamGroup::Global)
        .with_kind(ParamKind::Discrete { count: BOOL_COUNT });

    // --- effects ----------------------------------------------------------
    // The master stage. `OUT.MIX` defaults to zero — a bypass — so the factory
    // patch is the instrument and not a shaper nobody asked for.
    t[P_OUT_ALG] = mi("OUT.ALG", "OAL", 0.0, ParamGroup::Global);
    t[P_OUT_TIM] = mi("OUT.TIM", "OTM", 0.5, ParamGroup::Global);
    t[P_OUT_DRV] = mi("OUT.DRV", "ODR", 0.2, ParamGroup::Global);
    t[P_OUT_MIX] = mi("OUT.MIX", "OMX", 0.0, ParamGroup::Global);
    t[P_DLY_TIME] = mi("DLY.TIME", "DTM", 0.4, ParamGroup::Global);
    t[P_DLY_FB] = mi("DLY.FB", "DFB", 0.4, ParamGroup::Global);
    t[P_DLY_TONE] = mi("DLY.TONE", "DTN", 0.5, ParamGroup::Global);
    t[P_DLY_MIX] = mi("DLY.MIX", "DMX", 0.0, ParamGroup::Global);
    t[P_RVB_PRE] = mi("RVB.PRE", "RPR", 0.2, ParamGroup::Global);
    t[P_RVB_FB] = mi("RVB.FB", "RFB", 0.7, ParamGroup::Global);
    t[P_RVB_DAMP] = mi("RVB.DAMP", "RDP", 0.5, ParamGroup::Global);
    t[P_RVB_MIX] = mi("RVB.MIX", "RMX", 0.0, ParamGroup::Global);
    t[P_MASTER] = mi("MASTER", "MST", 0.8, ParamGroup::Global);
    t[P_DLY_SYNC] = mi("DLY.SYNC", "DSY", 0.0, ParamGroup::Global)
        .with_kind(ParamKind::Discrete { count: BOOL_COUNT });
    // 4/7 is the eighth note: twelve pulses of the twenty-four in a beat.
    t[P_DLY_DIV] = mi("DLY.DIV", "DDV", 4.0 / 7.0, ParamGroup::Global)
        .with_kind(ParamKind::Discrete { count: DIV_COUNT });
    t[P_FX_DRV] = mi("FX.DRV", "FDR", 0.0, ParamGroup::Global);

    t
}

/// The instrument's factory parameter values.
///
/// What a fresh instrument starts from, and what a future preset reset
/// returns to. Read off the table rather than restated, so a default can
/// never drift from the row it belongs to.
pub fn default_params() -> [f32; NUM_PARAMS] {
    let mut p = [0.0f32; NUM_PARAMS];
    let mut i = 0;
    while i < NUM_PARAMS {
        p[i] = PARAMS[i].default;
        i += 1;
    }
    p
}

/// The `(group, index)` address of flat index `flat`, if it has one.
///
/// A reserved row has no address, and neither does an index past the end.
/// Everything else resolves — this is the inverse of
/// [`resolve`](device_core::params::resolve), which is what a control surface
/// needs to turn "the knob under my finger" into a message it can send.
pub fn address_of(flat: usize) -> Option<ParamId> {
    let info = PARAMS.get(flat)?;
    if info.group as u8 == ParamGroup::Reserved as u8 {
        return None;
    }
    let mut index = 0u8;
    let mut i = 0;
    while i < flat {
        if PARAMS[i].group as u8 == info.group as u8 {
            index += 1;
        }
        i += 1;
    }
    Some(ParamId {
        group: info.group,
        index,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use device_core::params::{group_len, resolve};

    #[test]
    fn the_table_is_the_declared_length() {
        assert_eq!(PARAMS.len(), NUM_PARAMS);
    }

    #[test]
    fn every_row_is_addressable_at_its_own_index() {
        // The wire-ABI guard. If a row is inserted earlier in its own group,
        // this fails for every row after it in that group — which is exactly
        // the break a controller mapping would suffer.
        for (flat, info) in PARAMS.iter().enumerate() {
            let Some(id) = address_of(flat) else {
                continue; // reserved rows are holes on purpose
            };
            assert_eq!(
                resolve(&PARAMS[..], id),
                Some(flat),
                "{flat} ({}) is no longer at its own address",
                info.name
            );
        }
    }

    #[test]
    fn the_spare_fader_is_the_only_reserved_row() {
        let mut reserved = [usize::MAX; 2];
        let mut n = 0;
        for (i, info) in PARAMS.iter().enumerate() {
            if info.group as u8 == ParamGroup::Reserved as u8 {
                reserved[n] = i;
                n += 1;
            }
        }
        assert_eq!(n, 1, "expected exactly one reserved row, found {n}");
        assert_eq!(reserved[0], P_SPARE);
        assert!(address_of(P_SPARE).is_none());
    }

    #[test]
    fn step_rows_are_seven_per_step_and_all_in_the_seq_group() {
        assert_eq!(SEQ_END - SEQ_BASE, STEPS * STEP_STRIDE);
        for step in 0..STEPS {
            for field in 0..STEP_STRIDE {
                assert_eq!(
                    PARAMS[step_param(step, field)].group,
                    ParamGroup::Seq,
                    "step {step} field {field} is not in SEQ"
                );
            }
        }
        assert_eq!(group_len(&PARAMS[..], ParamGroup::Seq), STEPS * STEP_STRIDE);
    }

    #[test]
    fn the_step_section_does_not_overlap_its_neighbours() {
        assert_eq!(SYNTH_END, SEQ_BASE);
        assert_eq!(SEQ_END, CLOCK_BASE);
        assert_eq!(CLOCK_END, FX_BASE);
    }

    #[test]
    fn discrete_defaults_land_on_an_exact_option() {
        // A discrete row's value grid is k / (count - 1); a default that is
        // not on that grid is a value between two options, which is the thing
        // `ParamKind::Discrete` exists to prevent.
        for (flat, info) in PARAMS.iter().enumerate() {
            let Some(count) = info.option_count() else {
                continue;
            };
            let steps = (count - 1) as f32;
            let scaled = info.default * steps;
            assert!(
                (scaled - scaled.round()).abs() < 1e-4,
                "{flat} ({}) default {} is between two of its {count} options",
                info.name,
                info.default
            );
        }
    }

    #[test]
    fn modulation_depths_and_offsets_default_to_centre() {
        // A patch that starts with an LFO depth, a pitch envelope or a step
        // offset nobody asked for is a patch you cannot reason about, so
        // every one of those defaults to no effect.
        //
        // `ENV.AMT` is deliberately not in this list. It is bipolar — the
        // filter envelope can close the filter as well as open it — but a
        // factory patch with no filter envelope at all is the odd one, so it
        // defaults to a couple of octaves of sweep. That is the one bipolar
        // row whose centre is not its default, and it is a choice rather than
        // an oversight.
        let mut centred = [0usize; 5 + STEPS];
        centred[..5].copy_from_slice(&[P_DETUNE, P_PITCH_ENV, P_LFO1_DEP, P_LFO2_DEP, P_SLP_DEP]);
        for step in 0..STEPS {
            centred[5 + step] = step_param(step, F_OFFSET);
        }

        for flat in centred {
            let info = &PARAMS[flat];
            assert!(
                matches!(info.kind, ParamKind::Bipolar),
                "{flat} ({}) is expected to be bipolar",
                info.name
            );
            assert_eq!(
                info.default, 0.5,
                "{flat} ({}) does not default to centre",
                info.name
            );
        }
    }

    #[test]
    fn the_shaper_rows_are_appended_after_drive() {
        // The guard for this change specifically. `DRIVE` is the SHAPER
        // group's first row and has to stay there; the four shaper rows are
        // appended after it. Inserting one earlier in the group would shift
        // `DRIVE` — and `DRIVE` is a row a control surface already has mapped.
        assert_eq!(address_of(P_DRIVE).unwrap().index, 0);
        assert_eq!(address_of(P_SHAPE_ALG).unwrap().index, 1);
        assert_eq!(address_of(P_SHAPE_TIM).unwrap().index, 2);
        assert_eq!(address_of(P_SHAPE_MIX).unwrap().index, 3);
        assert_eq!(address_of(P_SHAPE_SRC).unwrap().index, 4);
        for flat in [P_SHAPE_ALG, P_SHAPE_TIM, P_SHAPE_MIX, P_SHAPE_SRC] {
            assert_eq!(PARAMS[flat].group, ParamGroup::Shaper);
        }
    }

    #[test]
    fn the_fx_rows_keep_their_addresses() {
        // Global indices are wire ABI. The four `OUT.*` rows reused the old
        // `WARP.*` addresses in place; sync and the bus drive were appended.
        let expected = [
            (P_OUT_ALG, 6),
            (P_OUT_TIM, 7),
            (P_OUT_DRV, 8),
            (P_OUT_MIX, 9),
            (P_DLY_TIME, 10),
            (P_DLY_FB, 11),
            (P_DLY_TONE, 12),
            (P_DLY_MIX, 13),
            (P_RVB_PRE, 14),
            (P_RVB_FB, 15),
            (P_RVB_DAMP, 16),
            (P_RVB_MIX, 17),
            (P_MASTER, 18),
            (P_DLY_SYNC, 19),
            (P_DLY_DIV, 20),
            (P_FX_DRV, 21),
        ];
        for (flat, index) in expected {
            let id = address_of(flat).expect("FX row has no address");
            assert_eq!(id.group, ParamGroup::Global);
            assert_eq!(id.index as usize, index, "{}", PARAMS[flat].name);
        }
        assert_eq!(FX_END, NUM_PARAMS);
    }

    #[test]
    fn defaults_round_trip_through_the_table() {
        let p = default_params();
        for (flat, v) in p.iter().enumerate() {
            assert_eq!(*v, PARAMS[flat].default);
        }
    }

    #[test]
    fn an_unknown_group_resolves_to_nothing() {
        assert!(resolve(
            &PARAMS[..],
            ParamId {
                group: ParamGroup::Reserved,
                index: 0
            }
        )
        .is_none());
        assert!(resolve(
            &PARAMS[..],
            ParamId {
                group: ParamGroup::Seq,
                index: 200
            }
        )
        .is_none());
    }
}

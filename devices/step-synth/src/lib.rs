//! A step-sequenced percussive monosynth.
//!
//! One voice in the shape of a Moog DFAM — two oscillators, noise, a
//! resonant lowpass, a saturator and two envelopes — driven by an 8-step
//! sequencer, with a clock and an effects section. It is the third instrument
//! in the suite, and the first that is not a drum machine: the drum and
//! mi-drum devices are eight or six tracks of one-shot voices played from
//! somewhere else, and this one plays itself.
//!
//! # What is here
//!
//! | module | what it is |
//! |--------|------------|
//! | [`params`] | The instrument's flat parameter table and its `(group, index)` addresses. |
//! | [`voice`] | The voice: oscillators, filter, envelopes, modulators. |
//! | [`seq`] | The eight-step sequencer and its two clocks. |
//!
//! The effects wiring is not here yet. The parameter table already carries its
//! rows, because the addresses are the wire ABI and a table that grows
//! underneath a control surface is a table that breaks it; they store values
//! and do nothing else until their phase lands.
//!
//! # Where it runs
//!
//! ```text
//!   render/  (host)          firmware/   (Teensy 4.1, later)
//!       │                          │
//!       └──────────┬───────────────┘
//!                  ▼
//!          step-synth-engine
//!                  │
//!                  ▼
//!            device-core
//! ```
//!
//! The same rules as every other engine crate: `#![no_std]`, no `alloc`, no
//! `unsafe`, `f32` only, block size fixed at [`BLOCK`].
//!
//! # One table, not tracks
//!
//! The other devices address parameters through a track: the MIDI channel
//! picks a track, and the track's machine decides what `(group, index)` means
//! there. This instrument has one voice, and its parameters are not all the
//! voice's — steps, clock and effects belong to the device. So there is one
//! table for the whole instrument, [`params::PARAMS`], and an address resolves
//! against it regardless of channel. See [`params`] for the layout and the
//! append-only rule.

#![no_std]
#![deny(unsafe_code)]
#![warn(missing_docs)]

#[cfg(test)]
extern crate std;

pub mod params;
pub mod seq;
pub mod voice;

pub use device_core::dsp;
pub use device_core::midi::{MidiEvent, MidiParser, CC_MASTER_GAIN, NRPN_MAX};
pub use device_core::params::{ParamGroup, ParamId, ParamInfo, ParamKind};
pub use device_core::{BLOCK, DENORMAL_FLOOR, INV_SAMPLE_RATE, SAMPLE_RATE};

pub use params::{address_of, default_params, NUM_PARAMS, PARAMS};
pub use seq::Sequencer;
pub use voice::{Dest, Osc, ShapeSrc, Slope, Voice, Wave};

use device_core::dsp::fx::delay::MAX_DELAY_S;
use device_core::dsp::fx::reverb::MAX_PREDELAY_S;
use device_core::dsp::{SendFx, WaveShaper};
use device_core::params::resolve;
use params::{
    P_DLY_FB, P_DLY_MIX, P_DLY_SYNC, P_DLY_TIME, P_DLY_TONE, P_FX_DRV, P_MASTER, P_OUT_ALG,
    P_OUT_DRV, P_OUT_MIX, P_OUT_TIM, P_RESET, P_RVB_DAMP, P_RVB_FB, P_RVB_MIX, P_RVB_PRE,
};
use seq::{div_pulses, external, synced_delay_s};

/// A wet bus quieter than this is not a tail worth reporting.
///
/// -140 dB: well above the denormal floor, well below anything a DAC resolves.
/// The question `is_active` answers is "is the instrument still making sound",
/// not "how loud is it".
const TAIL_FLOOR: f32 = 1.0e-7;

/// Free delay time from a `0..1` knob: 10 ms – 500 ms, logarithmic.
fn delay_time_s(v: f32) -> f32 {
    0.01 * libm::powf(50.0, v.clamp(0.0, 1.0))
}

/// Delay feedback tone from a `0..1` knob: 200 Hz – 12 kHz, logarithmic.
fn delay_tone_hz(v: f32) -> f32 {
    200.0 * libm::powf(60.0, v.clamp(0.0, 1.0))
}

/// Reverb damping from a `0..1` knob: 200 Hz – 16 kHz, logarithmic.
fn reverb_damp_hz(v: f32) -> f32 {
    200.0 * libm::powf(80.0, v.clamp(0.0, 1.0))
}

/// The top of the FX-bus drive range.
///
/// Four, because `soft_clip` clamps its input at ±3: a wet peak of 0.75 is
/// already at full scale there, so more travel than that would be a knob that
/// stops doing anything.
const FX_DRIVE_MAX: f32 = 4.0;

/// FX-bus drive from a `0..1` knob: unity at zero, [`FX_DRIVE_MAX`] at full.
fn fx_drive(v: f32) -> f32 {
    1.0 + (FX_DRIVE_MAX - 1.0) * v.clamp(0.0, 1.0)
}

/// The instrument.
///
/// Owns its parameter array, the voice, the sequencer and the master bus's
/// one-input shaper. `process` renders one [`BLOCK`] of stereo — genuinely
/// stereo once the FX are in, since both the delay and the reverb spread a
/// mono voice across two lines.
///
/// The delay and reverb are **not** owned here. `SendFx` is ~256 KB, `new()`
/// would build that as a stack local, and the in-place constructor that avoids
/// it is `unsafe`, which this crate denies. So `process` takes the caller's
/// `&mut SendFx`: the host boxes one, the firmware places one in `.uninit`
/// OCRAM, and the engine stays `no_std`, alloc-free and unsafe-free. The
/// cost is that a caller cannot forget it exists, which is the point.
pub struct StepSynth {
    params: [f32; NUM_PARAMS],
    /// Set when a parameter changed, cleared by the control pass. Without it
    /// the voice would recompute every `powf` mapping on every block, which
    /// is 1,500 times a second of work for parameters that did not move.
    dirty: bool,
    voice: Voice,
    seq: Sequencer,
    /// The master bus's one-input shaper.
    out_shaper: WaveShaper,
    /// Set by [`Self::reset`]; the next `process` flushes the caller's FX,
    /// which is the first place this engine has a reference to them.
    flush_fx: bool,
    /// Whether the wet bus carried signal in the most recent block.
    tail_active: bool,
}

impl Default for StepSynth {
    fn default() -> Self {
        Self::new()
    }
}

impl StepSynth {
    /// A fresh instrument on the factory patch, stopped and silent until
    /// something plays it.
    pub fn new() -> Self {
        Self {
            params: default_params(),
            dirty: true,
            voice: Voice::new(),
            seq: Sequencer::new(),
            out_shaper: WaveShaper::new(),
            flush_fx: false,
            tail_active: false,
        }
    }

    /// The parameter table: one row per flat index, in order.
    pub fn param_table() -> &'static [ParamInfo; NUM_PARAMS] {
        &PARAMS
    }

    /// Every parameter's current value.
    pub fn params(&self) -> &[f32; NUM_PARAMS] {
        &self.params
    }

    /// One parameter's current value.
    pub fn param(&self, idx: usize) -> f32 {
        self.params[idx]
    }

    /// The sequencer, for the playhead and the transport state.
    pub fn sequencer(&self) -> &Sequencer {
        &self.seq
    }

    /// The step the playhead is on, `0..8`.
    pub fn playhead(&self) -> usize {
        self.seq.step()
    }

    /// Set a parameter by flat index.
    ///
    /// Clamped to `0..=1`, and snapped onto an exact option when the row is
    /// discrete — the same snap the NRPN path applies, so a value set
    /// programmatically and one set over the wire cannot disagree about which
    /// option they mean. An index past the end of the table is ignored.
    ///
    /// Writing `SEQ.RESET` rewinds the playhead. It is a parameter rather than
    /// a method because the panel has no other way to reach the engine: it
    /// speaks NRPN, and this is an address it can send.
    pub fn set_param(&mut self, idx: usize, value: f32) {
        if idx >= NUM_PARAMS {
            return;
        }
        self.params[idx] = quantise(idx, value);
        self.dirty = true;
        if idx == P_RESET {
            self.seq.rewind();
        }
    }

    /// Play a note: `semis` semitones from the voice's base pitch, at
    /// `velocity` `0..=1`.
    pub fn trigger(&mut self, semis: f32, velocity: f32) {
        self.voice.trigger(semis, velocity);
    }

    /// Close the gate on the sounding note.
    pub fn release(&mut self) {
        self.voice.release();
    }

    /// Silence immediately, leaving the parameters alone.
    ///
    /// The caller's FX are flushed on the next `process`.
    pub fn reset(&mut self) {
        self.voice.reset();
        self.out_shaper.reset();
        self.flush_fx = true;
    }

    /// True while the instrument can still make sound: the voice, or an FX
    /// tail the caller's delay and reverb are still ringing out.
    ///
    /// The tail test is the wet bus's peak in the most recent block against
    /// [`TAIL_FLOOR`]. It is deliberately not a look at the FX's internals:
    /// `Delay` and `Reverb` do not expose one, and "the bus produced nothing
    /// audible last block" is the question a caller actually asks.
    pub fn is_active(&self) -> bool {
        self.voice.is_active() || self.tail_active
    }

    /// Push every derived value into the voice, the master shaper and the
    /// caller's FX. Control rate: it only runs when a parameter moved.
    fn control(&mut self, fx: &mut SendFx) {
        self.voice.control(&self.params);

        let p = &self.params;
        let out_mix = p[P_OUT_MIX].clamp(0.0, 1.0);
        self.out_shaper.set_parameters(
            p[P_OUT_ALG].clamp(0.0, 1.0),
            p[P_OUT_TIM].clamp(0.0, 1.0),
            0.50 + 0.50 * p[P_OUT_DRV].clamp(0.0, 1.0),
        );
        self.out_shaper.set_bypass(out_mix <= 0.0);

        // A synced delay follows the active clock: the measured pulse interval
        // under an external one, the `TEMPO` knob otherwise. That is the same
        // choice the sequencer makes about what is driving it.
        let time_s = if p[P_DLY_SYNC] > 0.5 {
            let measured = if external(p) {
                self.seq.samples_per_pulse()
            } else {
                None
            };
            synced_delay_s(p, div_pulses(p), measured, MAX_DELAY_S)
        } else {
            delay_time_s(p[P_DLY_TIME])
        };
        fx.delay.set_params(
            time_s,
            0.98 * p[P_DLY_FB].clamp(0.0, 1.0),
            delay_tone_hz(p[P_DLY_TONE]),
            p[P_DLY_MIX].clamp(0.0, 1.0),
        );
        fx.reverb.set_params(
            MAX_PREDELAY_S * p[P_RVB_PRE].clamp(0.0, 1.0),
            0.97 * p[P_RVB_FB].clamp(0.0, 1.0),
            reverb_damp_hz(p[P_RVB_DAMP]),
            p[P_RVB_MIX].clamp(0.0, 1.0),
        );
        // The bus's own drive, which `process` reads back: the engine owns
        // every FX parameter, including this one, so a caller that set
        // `fx.drive` by hand sees it overwritten on the next control pass.
        fx.drive = fx_drive(p[P_FX_DRV]);
    }

    /// Render one block of stereo into the caller's FX bus.
    ///
    /// The control pass runs first if anything changed — the voice's
    /// coefficients and every FX parameter — then the modulators advance one
    /// block, then the per-sample path runs with the sequencer ticking *inside*
    /// it, so a trigger lands on the sample it was scheduled for rather than at
    /// the top of the block. The master shaper and the FX are block-rate and
    /// run after that loop; master level and the final soft clip are applied
    /// last, so the wet bus is clipped too.
    pub fn process(&mut self, fx: &mut SendFx, out_l: &mut [f32; BLOCK], out_r: &mut [f32; BLOCK]) {
        if self.flush_fx {
            fx.reset();
            self.flush_fx = false;
        }
        if self.dirty {
            self.control(fx);
            self.dirty = false;
        }
        self.voice.tick_block();

        let master = self.params[P_MASTER].clamp(0.0, 1.0);
        let mut mono = [0.0f32; BLOCK];
        for s in mono.iter_mut() {
            self.seq.tick(&self.params, &mut self.voice);
            *s = self.voice.tick();
        }

        // The master shaper is an insert, not a parallel path: the FX are fed
        // the shaped signal, so a delay repeats what the bus sounds like.
        self.out_shaper.process_block(&mut mono);

        // Both FX accumulate into their output, so the wet buffers start at
        // zero and the dry signal is added afterwards.
        let mut wet_l = [0.0f32; BLOCK];
        let mut wet_r = [0.0f32; BLOCK];
        fx.delay.process_block(&mono, &mono, &mut wet_l, &mut wet_r);
        fx.reverb
            .process_block(&mono, &mono, &mut wet_l, &mut wet_r);

        // The wet bus is driven and clipped before it joins the dry signal,
        // as the drum engine does. `FX.DRV` at zero is unity gain into the
        // clip, not a bypass of it: clipping is a property of having an FX
        // bus, and gating it on `drive > 1.0` would put a discontinuity under
        // the knob at the first step off zero.
        let drive = fx.drive;

        let mut wet_peak = 0.0f32;
        for i in 0..BLOCK {
            // Tail detection reads the bus before the clip: the question is
            // whether the FX are still producing signal, not how loud it is.
            let wl = if wet_l[i] < 0.0 { -wet_l[i] } else { wet_l[i] };
            let wr = if wet_r[i] < 0.0 { -wet_r[i] } else { wet_r[i] };
            wet_peak = wet_peak.max(wl).max(wr);

            let wet_l_out = dsp::fast::soft_clip(wet_l[i] * drive);
            let wet_r_out = dsp::fast::soft_clip(wet_r[i] * drive);
            out_l[i] = dsp::fast::soft_clip((mono[i] + wet_l_out) * master);
            out_r[i] = dsp::fast::soft_clip((mono[i] + wet_r_out) * master);
        }
        self.tail_active = wet_peak > TAIL_FLOOR;
    }

    /// Apply one parsed MIDI event.
    ///
    /// The same vocabulary every other device speaks, resolved against this
    /// instrument's own table instead of a track's:
    ///
    /// - `NoteOn` plays the voice, with the note number as semitones from
    ///   middle C. There is one voice, so the channel is ignored.
    /// - `NoteOff` closes the gate.
    /// - `Nrpn` / `NrpnStep` address a parameter by `(group, index)`.
    /// - `ControlChange` 7 writes the master level — into the same parameter
    ///   the master fader writes, so there is one master and not two.
    /// - `Start` / `Continue` / `Stop` drive the transport, and `Clock`
    ///   advances the sequence when `CLK.SRC` is external. This is the one
    ///   device in the suite that is played by transport messages rather than
    ///   only by notes.
    /// - `Panic` silences the voice.
    pub fn handle_event(&mut self, event: MidiEvent) {
        match event {
            MidiEvent::NoteOn { note, velocity, .. } => self.trigger(note as f32 - 60.0, velocity),
            MidiEvent::NoteOff { .. } => self.release(),
            MidiEvent::ControlChange {
                controller, value, ..
            } => {
                if controller == CC_MASTER_GAIN {
                    self.set_param(P_MASTER, value);
                }
            }
            MidiEvent::Clock => self.seq.clock_pulse(&self.params),
            MidiEvent::Start => self.seq.start(),
            MidiEvent::Continue => self.seq.continue_playing(),
            MidiEvent::Stop => self.seq.stop(),
            MidiEvent::Nrpn {
                group,
                index,
                value,
                ..
            } => {
                if let Some(flat) = self.resolve(group, index) {
                    let v = device_core::midi::nrpn_value(&PARAMS[flat], value);
                    self.set_param(flat, v);
                }
            }
            MidiEvent::NrpnStep {
                group, index, step, ..
            } => {
                if let Some(flat) = self.resolve(group, index) {
                    let v = step_from(&PARAMS[flat], self.params[flat], step);
                    self.set_param(flat, v);
                }
            }
            MidiEvent::Panic => self.reset(),
        }
    }

    /// Flat index of the parameter a wire `(group, index)` addresses.
    ///
    /// `None` for a group this build has no identifier for, an index past the
    /// end of that group, or a reserved row — a hole in the address space is
    /// not a target.
    pub fn resolve(&self, group: u8, index: u8) -> Option<usize> {
        let group = ParamGroup::from_u8(group)?;
        resolve(&PARAMS[..], ParamId { group, index })
    }
}

/// Snap a value onto a discrete row's option grid, or clamp a continuous one.
fn quantise(idx: usize, value: f32) -> f32 {
    let v = value.clamp(0.0, 1.0);
    match PARAMS[idx].option_count() {
        Some(count) => {
            let steps = (count - 1) as f32;
            let k = (v * steps + 0.5) as i32;
            k.clamp(0, count as i32 - 1) as f32 / steps
        }
        None => v,
    }
}

/// Move a parameter by a relative step, in the units the row's kind implies.
///
/// A discrete row moves one option whatever the magnitude, because a step
/// sized in 14-bit LSBs is either invisible inside an option or an arbitrary
/// jump once a controller's acceleration engages. A continuous row moves by
/// the LSBs the message carried, quantised onto the 14-bit grid so a burst of
/// small steps accumulates instead of rounding away.
fn step_from(info: &ParamInfo, current: f32, step: i16) -> f32 {
    match info.option_count() {
        Some(count) => {
            let steps = (count - 1) as i32;
            let k = (current * steps as f32 + 0.5) as i32 + step.signum() as i32;
            k.clamp(0, steps) as f32 / steps as f32
        }
        None => {
            let raw = (current * NRPN_MAX as f32 + 0.5) as i32 + step as i32;
            raw.clamp(0, NRPN_MAX as i32) as f32 / NRPN_MAX as f32
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::params::*;

    /// Render `seconds` of the instrument, returning the peak output.
    fn render(s: &mut StepSynth, seconds: f32) -> f32 {
        let (mut l, mut r) = ([0.0f32; BLOCK], [0.0f32; BLOCK]);
        let mut fx = SendFx::new();
        let mut peak = 0.0f32;
        let blocks = (seconds * SAMPLE_RATE) as usize / BLOCK;
        for _ in 0..blocks {
            s.process(&mut fx, &mut l, &mut r);
            peak = peak.max(l.iter().fold(0.0f32, |m, &x| m.max(libm::fabsf(x))));
        }
        peak
    }

    #[test]
    fn a_new_instrument_starts_on_the_factory_patch() {
        let s = StepSynth::new();
        assert_eq!(s.params(), &default_params());
    }

    #[test]
    fn silent_until_something_plays_it() {
        let mut s = StepSynth::new();
        let (mut l, mut r) = ([0.0f32; BLOCK], [0.0f32; BLOCK]);
        let mut fx = SendFx::new();
        for _ in 0..100 {
            s.process(&mut fx, &mut l, &mut r);
            assert!(
                l.iter().all(|&x| x == 0.0),
                "an unplayed instrument made sound"
            );
        }
    }

    #[test]
    fn a_note_on_makes_sound_and_a_note_off_closes_the_gate() {
        let mut s = StepSynth::new();
        s.set_param(P_GATE_MODE, 1.0);
        let (mut l, mut r) = ([0.0f32; BLOCK], [0.0f32; BLOCK]);
        let mut fx = SendFx::new();

        s.handle_event(MidiEvent::NoteOn {
            channel: 0,
            note: 60,
            velocity: 1.0,
        });
        let mut peak = 0.0f32;
        for _ in 0..50 {
            s.process(&mut fx, &mut l, &mut r);
            peak = peak.max(l.iter().fold(0.0f32, |m, &x| m.max(libm::fabsf(x))));
        }
        assert!(peak > 0.0, "a note-on produced silence");

        s.handle_event(MidiEvent::NoteOff {
            channel: 0,
            note: 60,
        });
        for _ in 0..(SAMPLE_RATE as usize / BLOCK * 6) {
            s.process(&mut fx, &mut l, &mut r);
        }
        assert!(!s.is_active(), "the gate never closed");
    }

    #[test]
    fn every_addressable_parameter_round_trips_over_nrpn() {
        // The wire contract, end to end: for each row, build the NRPN message
        // its own address would carry and check the engine moves that row.
        for (flat, info) in PARAMS.iter().enumerate() {
            let Some(id) = address_of(flat) else {
                continue; // reserved rows are holes on purpose
            };
            let mut s = StepSynth::new();
            let before = s.param(flat);
            // A value that is not the default, so a message that goes nowhere
            // cannot pass by accident.
            let target = if before < 0.5 { NRPN_MAX } else { 0 };
            s.handle_event(MidiEvent::Nrpn {
                channel: 0,
                group: id.group as u8,
                index: id.index,
                value: target,
            });
            assert_ne!(
                s.param(flat),
                before,
                "{flat} ({}) did not move over NRPN at {:?}",
                info.name,
                id
            );
            assert_eq!(
                s.resolve(id.group as u8, id.index),
                Some(flat),
                "{flat} ({}) does not resolve from its own address",
                info.name
            );
        }
    }

    #[test]
    fn an_unknown_address_changes_nothing() {
        let mut s = StepSynth::new();
        let before = *s.params();
        s.handle_event(MidiEvent::Nrpn {
            channel: 0,
            group: 200,
            index: 0,
            value: 1234,
        });
        s.handle_event(MidiEvent::Nrpn {
            channel: 0,
            group: ParamGroup::Seq as u8,
            index: 250,
            value: 1234,
        });
        assert_eq!(s.params(), &before);
    }

    #[test]
    fn a_relative_step_moves_a_discrete_parameter_one_option() {
        let mut s = StepSynth::new();
        let flat = step_param(0, F_PITCH);
        // 73 options over ±36 semitones: one option is 1/72 of the range, and
        // a step of 4096 LSBs must still move exactly one semitone.
        let before = s.param(flat);
        s.handle_event(MidiEvent::NrpnStep {
            channel: 0,
            group: ParamGroup::Seq as u8,
            index: address_of(flat).unwrap().index,
            step: 4096,
        });
        let after = s.param(flat);
        assert!(
            ((after - before) * 72.0 - 1.0).abs() < 1e-3,
            "a step moved {} options, not one",
            (after - before) * 72.0
        );
    }

    #[test]
    fn a_relative_step_on_a_continuous_parameter_moves_by_the_lsbs_sent() {
        let mut s = StepSynth::new();
        let before = s.param(P_CUTOFF);
        s.handle_event(MidiEvent::NrpnStep {
            channel: 0,
            group: ParamGroup::Filter as u8,
            index: address_of(P_CUTOFF).unwrap().index,
            step: 819,
        });
        let moved = (s.param(P_CUTOFF) - before) * NRPN_MAX as f32;
        assert!((moved - 819.0).abs() < 1.5, "moved {moved} LSBs, not 819");
    }

    #[test]
    fn cc7_writes_the_master_parameter() {
        let mut s = StepSynth::new();
        s.handle_event(MidiEvent::ControlChange {
            channel: 0,
            controller: CC_MASTER_GAIN,
            value: 0.25,
        });
        assert!((s.param(P_MASTER) - 0.25).abs() < 1e-6);
    }

    #[test]
    fn a_discrete_parameter_never_lands_between_two_options() {
        let mut s = StepSynth::new();
        let flat = step_param(3, F_RATCHET);
        for raw in [0u16, 1000, 4096, 8192, 12_000, NRPN_MAX] {
            s.handle_event(MidiEvent::Nrpn {
                channel: 0,
                group: ParamGroup::Seq as u8,
                index: address_of(flat).unwrap().index,
                value: raw,
            });
            let scaled = s.param(flat) * (RATCHET_COUNT - 1) as f32;
            assert!(
                (scaled - scaled.round()).abs() < 1e-4,
                "raw {raw} landed between options: {scaled}"
            );
        }
    }

    #[test]
    fn an_out_of_range_index_is_ignored() {
        let mut s = StepSynth::new();
        let before = *s.params();
        s.set_param(NUM_PARAMS + 10, 0.5);
        assert_eq!(s.params(), &before);
    }

    #[test]
    fn output_stays_bounded_over_a_long_render() {
        let mut s = StepSynth::new();
        // Everything at maximum, including the modulators and the drive.
        for i in 0..NUM_PARAMS {
            s.set_param(i, 1.0);
        }
        s.trigger(36.0, 1.0);
        let (mut l, mut r) = ([0.0f32; BLOCK], [0.0f32; BLOCK]);
        let mut fx = SendFx::new();
        let mut peak = 0.0f32;
        for _ in 0..(SAMPLE_RATE as usize / BLOCK) {
            s.process(&mut fx, &mut l, &mut r);
            for &x in l.iter() {
                assert!(x.is_finite(), "non-finite sample");
                peak = peak.max(libm::fabsf(x));
            }
        }
        assert!(peak <= 1.0, "output escaped unity: {peak}");
    }

    #[test]
    fn a_start_message_plays_the_sequence() {
        let mut s = StepSynth::new();
        s.set_param(P_TEMPO, 0.4);
        assert_eq!(s.sequencer().trigger_count(), 0);

        s.handle_event(MidiEvent::Start);
        let peak = render(&mut s, 1.0);

        assert!(peak > 0.0, "a started sequence was silent");
        assert!(
            s.sequencer().trigger_count() >= 4,
            "a second of 8th notes at 120 BPM fired {} triggers",
            s.sequencer().trigger_count()
        );
        assert!(s.playhead() > 0, "the playhead never moved");
    }

    #[test]
    fn stop_holds_the_playhead_and_continue_resumes_it() {
        let mut s = StepSynth::new();
        s.set_param(P_TEMPO, 0.4);
        s.handle_event(MidiEvent::Start);
        render(&mut s, 0.6);

        s.handle_event(MidiEvent::Stop);
        let frozen = s.playhead();
        let fired = s.sequencer().trigger_count();
        render(&mut s, 1.0);
        assert_eq!(s.playhead(), frozen, "a stopped sequence kept advancing");
        assert_eq!(
            s.sequencer().trigger_count(),
            fired,
            "a stopped sequence fired"
        );

        s.handle_event(MidiEvent::Continue);
        render(&mut s, 0.6);
        assert!(
            s.playhead() != frozen,
            "Continue did not resume the sequence"
        );
    }

    #[test]
    fn free_run_plays_with_no_transport_at_all() {
        let mut s = StepSynth::new();
        s.set_param(P_TEMPO, 0.4);
        s.set_param(P_FREERUN, 1.0);
        let peak = render(&mut s, 1.0);
        assert!(peak > 0.0, "a free-running sequence was silent");
        assert!(!s.sequencer().running(), "free-run started the transport");
    }

    #[test]
    fn an_external_clock_drives_the_sequence_over_midi() {
        let mut s = StepSynth::new();
        s.set_param(P_CLOCK_SRC, 1.0);
        // One step per quarter note: 24 pulses.
        s.set_param(P_RATE, 2.0 / 7.0);
        s.handle_event(MidiEvent::Start);
        render(&mut s, 0.05);
        assert_eq!(s.playhead(), 0, "the sequence moved without a clock");

        for _ in 0..24 {
            s.handle_event(MidiEvent::Clock);
        }
        render(&mut s, 0.05);
        assert_eq!(s.playhead(), 1, "24 clock pulses did not advance one step");

        for _ in 0..24 {
            s.handle_event(MidiEvent::Clock);
        }
        render(&mut s, 0.05);
        assert_eq!(s.playhead(), 2);
    }

    #[test]
    fn clock_messages_are_ignored_under_the_internal_clock() {
        // The engine is on its own tempo; a clock on the wire is not a
        // second transport.
        let mut s = StepSynth::new();
        s.set_param(P_TEMPO, 0.4);
        s.handle_event(MidiEvent::Start);
        for _ in 0..200 {
            s.handle_event(MidiEvent::Clock);
        }
        render(&mut s, 0.3);
        // 0.3 s of 8th notes at 120 BPM is one step, whatever the pulses said.
        assert_eq!(s.playhead(), 1, "the clock messages moved the playhead");
    }

    #[test]
    fn writing_the_reset_parameter_rewinds_the_playhead() {
        let mut s = StepSynth::new();
        s.set_param(P_TEMPO, 0.4);
        s.handle_event(MidiEvent::Start);
        render(&mut s, 0.6);
        assert!(s.playhead() > 0);

        s.set_param(P_RESET, 1.0);
        assert_eq!(s.playhead(), 0, "SEQ.RESET did not rewind");
        assert!(s.sequencer().running(), "SEQ.RESET stopped the transport");
    }

    #[test]
    fn a_rewind_over_the_wire_reaches_the_sequencer() {
        // The panel has no other way in: NRPN is the whole control surface.
        let mut s = StepSynth::new();
        s.set_param(P_TEMPO, 0.4);
        s.handle_event(MidiEvent::Start);
        render(&mut s, 0.6);
        assert!(s.playhead() > 0);

        let id = address_of(P_RESET).expect("SEQ.RESET has no address");
        s.handle_event(MidiEvent::Nrpn {
            channel: 0,
            group: id.group as u8,
            index: id.index,
            value: NRPN_MAX,
        });
        assert_eq!(s.playhead(), 0, "the reset did not arrive over NRPN");
    }

    #[test]
    fn the_engine_does_not_own_the_fx() {
        // The ~256 KB `SendFx` lives with the caller, so the engine struct
        // stays small enough to place anywhere. This is the guard on that: if
        // the FX ever move inside, this fails and the placement question — and
        // the `unsafe` in-place constructor that goes with it — is back.
        let size = core::mem::size_of::<StepSynth>();
        assert!(size < 4096, "the engine grew to {size} bytes");
    }

    #[test]
    fn a_delay_tail_keeps_the_instrument_active() {
        // The voice runs out long before a delay does. `is_active` reports the
        // instrument, not the voice, or a caller that stops rendering on it
        // cuts the tail off.
        let mut s = StepSynth::new();
        s.set_param(P_DLY_MIX, 0.9);
        s.set_param(P_DLY_FB, 0.9);
        let mut fx = SendFx::new();
        let (mut l, mut r) = ([0.0f32; BLOCK], [0.0f32; BLOCK]);

        s.trigger(0.0, 1.0);
        for _ in 0..(SAMPLE_RATE as usize / BLOCK * 2) {
            s.process(&mut fx, &mut l, &mut r);
        }
        assert!(!s.voice.is_active(), "the voice was still sounding");
        assert!(s.is_active(), "a ringing delay was reported as silence");
    }

    #[test]
    fn a_tail_ends() {
        let mut s = StepSynth::new();
        s.set_param(P_DLY_MIX, 0.9);
        s.set_param(P_DLY_FB, 0.9);
        let mut fx = SendFx::new();
        let (mut l, mut r) = ([0.0f32; BLOCK], [0.0f32; BLOCK]);

        s.trigger(0.0, 1.0);
        // 0.9 feedback on a 48 ms line is under -140 dB after about seven
        // seconds; twelve is comfortably past it.
        for _ in 0..(SAMPLE_RATE as usize / BLOCK * 12) {
            s.process(&mut fx, &mut l, &mut r);
        }
        assert!(!s.is_active(), "the tail never ended");
    }

    #[test]
    fn a_panic_flushes_the_fx() {
        let mut s = StepSynth::new();
        s.set_param(P_DLY_MIX, 0.9);
        s.set_param(P_DLY_FB, 0.9);
        let mut fx = SendFx::new();
        let (mut l, mut r) = ([0.0f32; BLOCK], [0.0f32; BLOCK]);

        s.trigger(0.0, 1.0);
        for _ in 0..200 {
            s.process(&mut fx, &mut l, &mut r);
        }
        assert!(s.is_active(), "nothing was sounding before the panic");

        s.handle_event(MidiEvent::Panic);
        s.process(&mut fx, &mut l, &mut r);
        assert!(!s.is_active(), "the panic left a tail ringing");
    }

    #[test]
    fn the_master_shaper_changes_the_bus_when_its_mix_is_up() {
        let mut dry = StepSynth::new();
        let mut wet = StepSynth::new();
        wet.set_param(P_OUT_MIX, 1.0);
        let mut dry_fx = SendFx::new();
        let mut wet_fx = SendFx::new();
        let (mut l, mut r) = ([0.0f32; BLOCK], [0.0f32; BLOCK]);

        dry.trigger(0.0, 1.0);
        wet.trigger(0.0, 1.0);
        let mut differs = false;
        for _ in 0..100 {
            dry.process(&mut dry_fx, &mut l, &mut r);
            let a = l;
            wet.process(&mut wet_fx, &mut l, &mut r);
            if a != l {
                differs = true;
            }
        }
        assert!(differs, "the master shaper at full mix changed nothing");
    }

    #[test]
    fn the_fx_drive_row_maps_onto_the_bus() {
        // The mapping, pinned: unity at zero, four times at full — which is
        // where `soft_clip`'s ±3 input clamp makes more travel pointless.
        let mut s = StepSynth::new();
        let mut fx = SendFx::new();
        let (mut l, mut r) = ([0.0f32; BLOCK], [0.0f32; BLOCK]);

        s.process(&mut fx, &mut l, &mut r);
        assert_eq!(fx.drive, 1.0, "the default row left the bus off unity");

        s.set_param(P_FX_DRV, 1.0);
        s.process(&mut fx, &mut l, &mut r);
        assert_eq!(fx.drive, FX_DRIVE_MAX, "a full row missed the top");
    }

    #[test]
    fn the_fx_drive_saturates_the_wet_bus() {
        let patch = |drive: f32| {
            let mut s = StepSynth::new();
            s.set_param(P_DLY_MIX, 0.9);
            s.set_param(P_RVB_MIX, 0.9);
            s.set_param(P_FX_DRV, drive);
            s
        };
        let mut clean_fx = SendFx::new();
        let mut driven_fx = SendFx::new();
        let (mut l, mut r) = ([0.0f32; BLOCK], [0.0f32; BLOCK]);

        let mut clean = patch(0.0);
        let mut driven = patch(1.0);
        clean.trigger(0.0, 1.0);
        driven.trigger(0.0, 1.0);
        let mut differs = false;
        for _ in 0..200 {
            clean.process(&mut clean_fx, &mut l, &mut r);
            let a = l;
            driven.process(&mut driven_fx, &mut l, &mut r);
            if a != l {
                differs = true;
            }
        }
        assert!(differs, "driving the wet bus changed nothing");
    }

    #[test]
    fn the_fx_drive_has_no_step_at_its_first_turn() {
        // The wet bus is clipped whether or not the row moved. If clipping
        // were gated on `drive > 1`, the first step off zero would jump by the
        // clip's whole colouring at full-scale wet — an audible click under
        // the knob. A tiny turn must move the output only a tiny amount.
        let render = |drive: f32| -> [f32; BLOCK] {
            let mut s = StepSynth::new();
            s.set_param(P_DLY_MIX, 0.9);
            s.set_param(P_RVB_MIX, 0.9);
            s.set_param(P_FX_DRV, drive);
            s.trigger(0.0, 1.0);
            let mut fx = SendFx::new();
            let (mut l, mut r) = ([0.0f32; BLOCK], [0.0f32; BLOCK]);
            for _ in 0..100 {
                s.process(&mut fx, &mut l, &mut r);
            }
            l
        };

        let still = render(0.0);
        let nudged = render(0.001);
        let diff = still
            .iter()
            .zip(nudged.iter())
            .fold(0.0f32, |m, (&a, &b)| m.max(libm::fabsf(a - b)));
        assert!(diff < 0.02, "a hair of drive moved the bus by {diff}");
    }

    #[test]
    fn a_driven_bus_stays_bounded() {
        // Everything the FX can be asked for at once, driven hard, with a note
        // behind it.
        let mut s = StepSynth::new();
        for idx in [P_DLY_MIX, P_DLY_FB, P_RVB_MIX, P_RVB_FB, P_FX_DRV, P_MASTER] {
            s.set_param(idx, 1.0);
        }
        let mut fx = SendFx::new();
        let (mut l, mut r) = ([0.0f32; BLOCK], [0.0f32; BLOCK]);

        s.trigger(0.0, 1.0);
        let mut peak = 0.0f32;
        for _ in 0..(SAMPLE_RATE as usize / BLOCK) {
            s.process(&mut fx, &mut l, &mut r);
            for &x in l.iter() {
                assert!(x.is_finite(), "non-finite sample");
                peak = peak.max(libm::fabsf(x));
            }
        }
        // `soft_clip` overshoots by ~2 ulp at its ±3 clamp, which is -200 dB and
        // converts to exactly full scale in 24 bits rather than wrapping — the
        // same tolerance mi-drum's bound uses.
        assert!(
            peak <= 1.0 + 4.0 * 1.19e-7,
            "a driven bus escaped unity: {peak}"
        );
    }
}

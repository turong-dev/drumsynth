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

use device_core::params::resolve;
use params::{P_MASTER, P_RESET};

/// The instrument.
///
/// Owns its parameter array, the voice and the sequencer. `process` renders
/// one [`BLOCK`] of stereo, both channels the same, because the voice is
/// mono. The effects section is not wired yet.
pub struct StepSynth {
    params: [f32; NUM_PARAMS],
    /// Set when a parameter changed, cleared by the control pass. Without it
    /// the voice would recompute every `powf` mapping on every block, which
    /// is 1,500 times a second of work for parameters that did not move.
    dirty: bool,
    voice: Voice,
    seq: Sequencer,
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
    pub fn reset(&mut self) {
        self.voice.reset();
    }

    /// True while the voice can still make sound.
    pub fn is_active(&self) -> bool {
        self.voice.is_active()
    }

    /// Render one block of stereo.
    ///
    /// The control pass runs first if anything changed, then the modulators
    /// advance one block, then the per-sample path runs — with the sequencer
    /// ticking *inside* that loop, so a trigger lands on the sample it was
    /// scheduled for rather than at the top of the block. Master level and
    /// the final soft clip are applied here rather than in the voice, so the
    /// voice stays a voice.
    pub fn process(&mut self, out_l: &mut [f32; BLOCK], out_r: &mut [f32; BLOCK]) {
        if self.dirty {
            self.voice.control(&self.params);
            self.dirty = false;
        }
        self.voice.tick_block();

        let master = self.params[P_MASTER].clamp(0.0, 1.0);
        for i in 0..BLOCK {
            self.seq.tick(&self.params, &mut self.voice);
            let s = self.voice.tick();
            let out = dsp::fast::soft_clip(s * master);
            out_l[i] = out;
            out_r[i] = out;
        }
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
        let mut peak = 0.0f32;
        let blocks = (seconds * SAMPLE_RATE) as usize / BLOCK;
        for _ in 0..blocks {
            s.process(&mut l, &mut r);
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
        for _ in 0..100 {
            s.process(&mut l, &mut r);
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

        s.handle_event(MidiEvent::NoteOn {
            channel: 0,
            note: 60,
            velocity: 1.0,
        });
        let mut peak = 0.0f32;
        for _ in 0..50 {
            s.process(&mut l, &mut r);
            peak = peak.max(l.iter().fold(0.0f32, |m, &x| m.max(libm::fabsf(x))));
        }
        assert!(peak > 0.0, "a note-on produced silence");

        s.handle_event(MidiEvent::NoteOff {
            channel: 0,
            note: 60,
        });
        for _ in 0..(SAMPLE_RATE as usize / BLOCK * 6) {
            s.process(&mut l, &mut r);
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
        let mut peak = 0.0f32;
        for _ in 0..(SAMPLE_RATE as usize / BLOCK) {
            s.process(&mut l, &mut r);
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
}

//! The step sequencer and its clock.
//!
//! Eight steps, each with a pitch, a gate length, a timing offset, a velocity,
//! an enable, a solo and a ratchet count, driven by either an internal tempo
//! or incoming MIDI clock.
//!
//! # Timing model
//!
//! Every step owns a *window* of `len` samples starting at its boundary.
//! Inside that window:
//!
//! - the first trigger lands at `boundary + shift`, where `shift` is the
//!   step's offset (bipolar, ±45% of a step) plus the swing delay on odd
//!   steps;
//! - a ratchet of *n* fires *n* triggers evenly across the window, spaced from
//!   the first trigger's *scheduled* time rather than from whenever the last
//!   one happened to fire, so a late trigger cannot make the rest of the
//!   ratchet drift;
//! - each trigger holds its gate for `gate × len / n`.
//!
//! ## Windows are scheduled a step ahead
//!
//! A negative offset means a step lands *early* — before its own boundary —
//! and a sequencer that only ever looks at the step it is standing on cannot
//! do that: by the time the playhead arrives, the moment has passed and the
//! trigger can only be fired late. So under the internal clock the *next*
//! step's window is scheduled as soon as the current one is entered, and both
//! windows are live at once. Whichever is due first fires, which is also what
//! makes an early step interleave correctly with the tail of the previous
//! step's ratchets.
//!
//! The playhead still moves at the boundary. An early trigger is a trigger
//! that belongs to the next step, not a playhead that jumped, and a surface
//! that lights the step the playhead is on should not flicker because a step
//! is nudged a few milliseconds early.
//!
//! Two things follow from scheduling ahead, and both are deliberate:
//!
//! - **A step's gate, ratchet and offset are read when its window is
//!   scheduled**, a step early. Pitch, velocity, enable and solo are read when
//!   the trigger fires, so muting a step mid-window still works.
//! - **A tempo change takes effect from the next step**, not the current one:
//!   the current window's length is already fixed.
//!
//! Under an external clock the next boundary is not known until the pulses
//! arrive, so there is no lookahead window and an early offset lands on the
//! boundary instead. That is the honest limit of following someone else's
//! clock: the timestamps live on the wire, not in the device.
//!
//! A trigger that would land in the past is fired immediately rather than
//! dropped: on a live instrument a slightly late step is a musical event, a
//! missing one is a bug.
//!
//! # Two clocks
//!
//! The internal clock derives a step's length from the tempo parameter and
//! the rate division. The external clock counts incoming MIDI clock pulses —
//! 24 per quarter note — and advances a step every `pulses_per_step` of them.
//! Under an external clock the step *length* is still needed for gate lengths,
//! ratchets and offsets, so it is estimated from the interval between the last
//! two pulses, falling back to the internal tempo until two pulses have
//! arrived.
//!
//! External triggers land wherever the host applies the clock event, which is
//! between blocks. The sequencer is sample-accurate under its own clock and
//! block-accurate under someone else's, and no amount of arithmetic in here
//! changes that.
//!
//! # Transport
//!
//! `Start` rewinds to step 1 and plays, `Continue` plays from where it
//! stopped, `Stop` stops. The `SEQ.FREE` parameter plays regardless, which is
//! what makes the instrument self-running with nothing else driving it.

use device_core::SAMPLE_RATE;

use crate::params::{
    step_param, DIV_COUNT, F_ENABLE, F_GATE, F_OFFSET, F_PITCH, F_RATCHET, F_SOLO, F_VEL,
    NUM_PARAMS, PITCH_COUNT, P_CLOCK_SRC, P_DLY_DIV, P_FREERUN, P_RATE, P_SWING, P_TEMPO,
    RATCHET_COUNT, RATE_COUNT, STEPS,
};
use crate::voice::Voice;

/// MIDI clock pulses per quarter note.
pub const PPQN: u32 = 24;

/// Step length in MIDI-clock pulses, indexed by the `SEQ.RATE` option.
///
/// Written as pulses rather than as note names because that is the unit both
/// clocks share: the internal one divides a beat by 24 and multiplies back,
/// and the external one counts them.
pub const RATE_PULSES: [u32; RATE_COUNT as usize] = [96, 48, 24, 18, 12, 8, 6, 3];

/// Delay divisions the `DLY.DIV` parameter selects between, in MIDI-clock
/// pulses.
///
/// Pulses for the same reason [`RATE_PULSES`] is: it is the unit both clocks
/// share, so a synced delay stays in time whether the tempo comes from the
/// `TEMPO` knob or from pulses on the wire. 24 is a quarter note, so this runs
/// from a 32nd (3) to a half (48), with the triplets a step sequencer reaches
/// for.
pub const DIV_PULSES: [u32; DIV_COUNT as usize] = [3, 4, 6, 8, 12, 16, 24, 48];

/// The shortest division a synced delay falls back to: a 32nd note.
///
/// The floor of the halving in [`synced_delay_s`]. A 32nd fits the delay line
/// at every tempo the instrument can be set to, so a fallback that stops here
/// is always a delay that is still in time.
const MIN_DIV_PULSES: u32 = 3;

/// How far a step's offset can move it, as a fraction of a step.
///
/// ±45% rather than ±50% so that a step at maximum late offset and the next
/// at maximum early offset cannot land on the same sample.
const MAX_OFFSET: f32 = 0.45;

/// How far swing pushes an odd step, at full scale, as a fraction of a step.
///
/// A third, which is the triplet feel: at 1.0 the off-beat steps sit exactly
/// where a triplet would put them.
const MAX_SWING: f32 = 1.0 / 3.0;

/// Tempo at the bottom and top of the `TEMPO` parameter, in BPM.
const BPM_MIN: f32 = 40.0;
const BPM_MAX: f32 = 240.0;

/// Sentinel for "no event scheduled".
const NEVER: u64 = u64::MAX;

/// One step's scheduled window: when its triggers land and how long each one
/// holds its gate.
///
/// Two of these are live at once under the internal clock — the step the
/// playhead is on and the one after it — which is what lets a step with a
/// negative offset fire before its own boundary.
#[derive(Clone, Copy)]
struct Window {
    /// The step this window plays.
    step: usize,
    /// Absolute sample where the step's grid boundary falls.
    boundary: u64,
    /// The window's length in samples, fixed when it was scheduled.
    len: u64,
    /// Absolute sample of the next trigger to fire.
    next: u64,
    /// Triggers still to fire in this window.
    left: u32,
    /// Samples between ratchet triggers.
    interval: u64,
    /// Samples each trigger holds its gate.
    gate_len: u64,
}

impl Window {
    /// A window with nothing scheduled in it.
    const EMPTY: Window = Window {
        step: 0,
        boundary: 0,
        len: 1,
        next: NEVER,
        left: 0,
        interval: 1,
        gate_len: 0,
    };

    /// Is a trigger due at `pos`?
    fn due(&self, pos: u64) -> bool {
        self.left > 0 && pos >= self.next
    }
}

/// Schedule `step`'s window at `boundary`, `len` samples long.
///
/// `earliest` is the earliest sample a trigger may be scheduled at: a trigger
/// that would land before it is fired as soon as possible rather than dropped.
fn schedule(p: &[f32; NUM_PARAMS], step: usize, boundary: u64, len: u64, earliest: u64) -> Window {
    let len = len.max(1);
    let ratchets = ratchet_count(p, step);
    let interval = (len / ratchets as u64).max(1);
    // At least one sample, so a gate of zero is a very short note rather than
    // a note that is over before it starts.
    let gate_len = (((p[step_param(step, F_GATE)].clamp(0.0, 1.0) * len as f32) / ratchets as f32)
        as u64)
        .max(1);

    // Offset first, then swing on the off-beat steps. Swing only ever pushes
    // late, so it is the offset alone that can move a trigger before the
    // boundary — and that is what the lookahead window exists for.
    let offset = (p[step_param(step, F_OFFSET)].clamp(0.0, 1.0) * 2.0 - 1.0) * MAX_OFFSET;
    let swing = if step % 2 == 1 {
        p[P_SWING].clamp(0.0, 1.0) * MAX_SWING
    } else {
        0.0
    };
    let shift = ((offset + swing) * len as f32) as i64;
    let first = (boundary as i64 + shift).max(earliest as i64) as u64;

    Window {
        step,
        boundary,
        len,
        next: first,
        left: ratchets,
        interval,
        gate_len,
    }
}

/// The step sequencer.
///
/// `tick` is called once per sample, before the voice's own sample, so a
/// trigger lands on the sample it was scheduled for rather than at the top of
/// the block.
pub struct Sequencer {
    /// Absolute sample position. Monotonic; never reset, so a rewind does not
    /// make scheduled times ambiguous.
    pos: u64,
    /// The transport is running.
    running: bool,
    /// The step the playhead is on.
    step: usize,
    /// Whether a window has been entered since the last rewind.
    entered: bool,
    /// The window the playhead has entered.
    cur: Window,
    /// The next step's window, scheduled a step ahead. `None` under an
    /// external clock, whose next boundary is not known in advance, and after
    /// a rewind.
    next: Option<Window>,
    /// Absolute sample at which to close the gate.
    next_gate_close: u64,
    /// Clock pulses counted in the current step, for the external clock.
    pulses_in_step: u32,
    /// Sample position of the previous clock pulse, for measuring the tempo.
    last_pulse: u64,
    /// Measured samples per clock pulse. Zero until two pulses have arrived.
    samples_per_pulse: f32,
    /// The last trigger fired: `(step, semitones, velocity)`.
    last_trigger: Option<(u8, f32, f32)>,
    /// How many triggers have fired since power-on. Wraps.
    trigger_count: u32,
    /// Absolute sample at which the gate was last closed by the sequencer.
    last_release: Option<u64>,
    /// How many times the sequencer has closed the gate. Wraps.
    release_count: u32,
}

impl Default for Sequencer {
    fn default() -> Self {
        Self::new()
    }
}

impl Sequencer {
    /// A stopped sequencer at step 1.
    pub const fn new() -> Self {
        Self {
            pos: 0,
            running: false,
            step: 0,
            entered: false,
            cur: Window::EMPTY,
            next: None,
            next_gate_close: NEVER,
            pulses_in_step: 0,
            last_pulse: NEVER,
            samples_per_pulse: 0.0,
            last_trigger: None,
            trigger_count: 0,
            last_release: None,
            release_count: 0,
        }
    }

    /// The step the playhead is on, `0..STEPS`.
    pub fn step(&self) -> usize {
        self.step
    }

    /// True when the transport is running.
    pub fn running(&self) -> bool {
        self.running
    }

    /// Absolute sample position.
    pub fn position(&self) -> u64 {
        self.pos
    }

    /// Absolute sample where the current step's window started.
    ///
    /// Only meaningful while a window is live: zero before the first one is
    /// entered, and stale from the moment the transport stops, because a
    /// window is re-anchored when the sequence starts again.
    pub fn boundary(&self) -> u64 {
        self.cur.boundary
    }

    /// The last trigger fired: `(step, semitones, velocity)`.
    pub fn last_trigger(&self) -> Option<(u8, f32, f32)> {
        self.last_trigger
    }

    /// The measured interval between the last two external clock pulses, in
    /// samples, or `None` until two pulses have arrived.
    pub fn samples_per_pulse(&self) -> Option<f32> {
        if self.samples_per_pulse > 0.0 {
            Some(self.samples_per_pulse)
        } else {
            None
        }
    }

    /// How many triggers have fired since power-on.
    pub fn trigger_count(&self) -> u32 {
        self.trigger_count
    }

    /// Absolute sample at which the sequencer last closed the gate.
    ///
    /// A sequencer-driven release only: the release a new trigger applies to
    /// the note before it, and a `Panic`, are the voice's business.
    pub fn last_release(&self) -> Option<u64> {
        self.last_release
    }

    /// How many times the sequencer has closed the gate since power-on.
    pub fn release_count(&self) -> u32 {
        self.release_count
    }

    /// MIDI `Start`: rewind to step 1 and play.
    pub fn start(&mut self) {
        self.running = true;
        self.rewind();
    }

    /// MIDI `Continue`: play from where it stopped.
    pub fn continue_playing(&mut self) {
        self.running = true;
    }

    /// MIDI `Stop`.
    ///
    /// A note already sounding keeps its scheduled gate length: stopping the
    /// transport stops the sequence, it does not cut the note off mid-air.
    pub fn stop(&mut self) {
        self.running = false;
    }

    /// Rewind to step 1 without changing the transport.
    ///
    /// Also what writing the `SEQ.RESET` parameter does. A note held at the
    /// moment of the rewind is released: the gate it was holding belongs to a
    /// step the playhead is no longer on. A gate that is not open is left
    /// alone, so a rewind with nothing sounding releases nothing.
    pub fn rewind(&mut self) {
        self.step = 0;
        self.entered = false;
        self.cur = Window::EMPTY;
        self.next = None;
        self.pulses_in_step = 0;
        self.last_pulse = NEVER;
        if self.next_gate_close != NEVER {
            self.next_gate_close = self.pos;
        }
    }

    /// One MIDI clock pulse.
    ///
    /// Advances a step every `pulses_per_step` pulses, and measures the
    /// interval between pulses so gate lengths and ratchets have a step
    /// length to work from.
    ///
    /// Ignored unless the transport is running *and* `CLK.SRC` is external.
    /// Counting pulses under the internal clock would advance the playhead
    /// twice — once here and once from the tempo — so a device that is not
    /// following a clock does not read one.
    pub fn clock_pulse(&mut self, p: &[f32; NUM_PARAMS]) {
        if !self.running || !external(p) {
            return;
        }
        if self.last_pulse != NEVER {
            let delta = self.pos.saturating_sub(self.last_pulse);
            if delta > 0 {
                self.samples_per_pulse = delta as f32;
            }
        }
        self.last_pulse = self.pos;

        self.pulses_in_step += 1;
        if self.pulses_in_step >= rate_pulses(p) {
            self.pulses_in_step = 0;
            self.step = (self.step + 1) % STEPS;
            // No lookahead: the boundary is now, and an early offset has
            // nowhere earlier to go.
            let len = step_len_samples(p, self.samples_per_pulse, true);
            self.cur = schedule(p, self.step, self.pos, len, self.pos);
            self.next = None;
            self.entered = true;
        }
    }

    /// Advance one sample, firing whatever is due.
    pub fn tick(&mut self, p: &[f32; NUM_PARAMS], voice: &mut Voice) {
        // A gate closes whether or not the transport is still running: a
        // `Stop` in the middle of a note must not leave it hanging.
        if self.pos >= self.next_gate_close {
            voice.release();
            self.next_gate_close = NEVER;
            self.last_release = Some(self.pos);
            self.release_count = self.release_count.wrapping_add(1);
        }

        let free = p[P_FREERUN] > 0.5;
        if !(self.running || free) {
            // Nothing is driving the sequence, so any window still held is
            // stale. Dropping it means the next start re-anchors the step at
            // the sample it starts on, rather than replaying every step that
            // went by while the transport was stopped — which is a burst of
            // triggers, one per sample, for as long as the stop lasted. The
            // playhead is untouched: `Continue` picks up on the step it left.
            self.entered = false;
            self.next = None;
        } else {
            let ext = external(p);
            if ext {
                // A lookahead window belongs to the internal clock. Following
                // someone else's, the next boundary is not known until the
                // pulses arrive, and a window left over from before the
                // switch would fire its step twice.
                self.next = None;
            }

            if !self.entered {
                self.enter(p, self.pos, ext);
            }

            // The internal clock advances the window itself. Under an
            // external clock `clock_pulse` does it, and a window that also
            // timed out would run at the wrong tempo.
            if !ext {
                let end = self.cur.boundary.saturating_add(self.cur.len);
                if self.pos >= end {
                    self.promote(p, end);
                }
            }

            // At most one trigger per sample, earliest first. A second one due
            // on the same sample lands one sample later, which is inaudible
            // and keeps the ordering between the two windows explicit.
            let cur_due = self.cur.due(self.pos);
            let next_due = matches!(self.next, Some(w) if w.due(self.pos));
            if cur_due || next_due {
                let next_time = self.next.map_or(NEVER, |w| w.next);
                if next_due && (!cur_due || next_time < self.cur.next) {
                    if let Some(mut w) = self.next {
                        self.fire(p, &mut w, voice);
                        self.next = Some(w);
                    }
                } else {
                    let mut w = self.cur;
                    self.fire(p, &mut w, voice);
                    self.cur = w;
                }
            }
        }

        self.pos += 1;
    }

    /// Enter the first window since a rewind, at `at`.
    fn enter(&mut self, p: &[f32; NUM_PARAMS], at: u64, ext: bool) {
        let len = step_len_samples(p, self.samples_per_pulse, ext);
        self.cur = schedule(p, self.step, at, len, at);
        self.entered = true;
        self.next = if ext {
            None
        } else {
            let next_len = step_len_samples(p, self.samples_per_pulse, false);
            Some(schedule(
                p,
                (self.step + 1) % STEPS,
                at.saturating_add(len),
                next_len,
                at,
            ))
        };
    }

    /// Move the playhead onto the next step at `boundary`.
    ///
    /// The lookahead window becomes the current one, keeping whatever state
    /// its early triggers already consumed. A missing or stale window — a
    /// rewind, or a clock source that just changed — is scheduled fresh here
    /// rather than left empty.
    fn promote(&mut self, p: &[f32; NUM_PARAMS], boundary: u64) {
        let step = (self.cur.step + 1) % STEPS;
        self.cur = match self.next.take() {
            Some(w) if w.step == step => w,
            _ => {
                let len = step_len_samples(p, self.samples_per_pulse, false);
                schedule(p, step, boundary, len, self.pos)
            }
        };
        self.step = step;

        let next_len = step_len_samples(p, self.samples_per_pulse, false);
        let next_boundary = boundary.saturating_add(self.cur.len);
        self.next = Some(schedule(
            p,
            (step + 1) % STEPS,
            next_boundary,
            next_len,
            self.pos,
        ));
    }

    /// Fire one trigger of `w` and schedule its next ratchet.
    fn fire(&mut self, p: &[f32; NUM_PARAMS], w: &mut Window, voice: &mut Voice) {
        let step = w.step;
        if step_plays(p, step) {
            let semis = step_semitones(p, step);
            let velocity = p[step_param(step, F_VEL)].clamp(0.0, 1.0);
            // Mono voice: a new note ends the last one, whatever the old
            // step's gate said. Without this a long gate followed by an
            // early step would leave two notes' worth of envelope fighting.
            voice.release();
            voice.trigger(semis, velocity);
            self.next_gate_close = self.pos.saturating_add(w.gate_len);
            self.last_trigger = Some((step as u8, semis, velocity));
            self.trigger_count = self.trigger_count.wrapping_add(1);
        }
        // A step that does not play leaves any gate already scheduled alone:
        // its own note is not the one that was sounding, and a muted step in
        // the middle of a long gate should not cut it short.

        w.left -= 1;
        // Anchored to the scheduled time, not to when this trigger happened to
        // fire, so one late trigger does not push the rest of the ratchet
        // late as well.
        w.next = if w.left > 0 {
            w.next.saturating_add(w.interval)
        } else {
            NEVER
        };
    }
}

/// Is this device following an external clock?
///
/// Public because the delay sync has to answer the same question the sequencer
/// does: it follows the active clock, and free-run wins over an external one.
pub fn external(p: &[f32; NUM_PARAMS]) -> bool {
    // Free-run wins: it is the "play with nothing driving you" control, and a
    // sequence that both free-runs and waits for clock pulses would do
    // neither.
    p[P_CLOCK_SRC] > 0.5 && p[P_FREERUN] <= 0.5
}

/// Clock pulses per step, from the `SEQ.RATE` parameter.
pub fn rate_pulses(p: &[f32; NUM_PARAMS]) -> u32 {
    let i = (p[P_RATE].clamp(0.0, 1.0) * (RATE_COUNT - 1) as f32 + 0.5) as usize;
    RATE_PULSES[i.min(RATE_COUNT as usize - 1)]
}

/// Delay division, in MIDI-clock pulses, from the `DLY.DIV` parameter.
pub fn div_pulses(p: &[f32; NUM_PARAMS]) -> u32 {
    let i = (p[P_DLY_DIV].clamp(0.0, 1.0) * (DIV_COUNT - 1) as f32 + 0.5) as usize;
    DIV_PULSES[i.min(DIV_COUNT as usize - 1)]
}

/// Seconds a delay synced to `pulses` should last.
///
/// Follows the active clock: `samples_per_pulse` is the sequencer's measured
/// interval under an external clock and `None` under the internal tempo, which
/// is the same choice the sequencer makes about what is driving it.
///
/// The division halves until it fits `max_s`, so a slow tempo plays a shorter
/// division rather than one that drifts against the sequence — the alternative
/// being a longer delay line, which is a memory decision rather than a musical
/// one. It never goes below a 32nd note; past that the result is clamped, which
/// is the honest answer for a clock slower than the line can follow.
pub fn synced_delay_s(
    p: &[f32; NUM_PARAMS],
    pulses: u32,
    samples_per_pulse: Option<f32>,
    max_s: f32,
) -> f32 {
    let seconds_per_pulse = match samples_per_pulse {
        Some(spp) if spp > 0.0 => spp / SAMPLE_RATE,
        _ => 60.0 / tempo_bpm(p) / PPQN as f32,
    };
    let mut pulses = pulses.max(1);
    let mut seconds = pulses as f32 * seconds_per_pulse;
    while seconds > max_s && pulses > MIN_DIV_PULSES {
        pulses /= 2;
        seconds = pulses as f32 * seconds_per_pulse;
    }
    seconds.min(max_s)
}

/// Tempo in BPM, from the `TEMPO` parameter.
pub fn tempo_bpm(p: &[f32; NUM_PARAMS]) -> f32 {
    BPM_MIN + (BPM_MAX - BPM_MIN) * p[P_TEMPO].clamp(0.0, 1.0)
}

/// A step's length in samples.
///
/// Under an external clock with at least two pulses measured, the length is
/// the measured pulse interval times the rate; otherwise it is the internal
/// tempo's, which is also what a stopped or free-running device uses.
pub fn step_len_samples(p: &[f32; NUM_PARAMS], samples_per_pulse: f32, external: bool) -> u64 {
    let pulses = rate_pulses(p) as f32;
    let samples = if external && samples_per_pulse > 0.0 {
        samples_per_pulse * pulses
    } else {
        (pulses / PPQN as f32) * (60.0 / tempo_bpm(p)) * SAMPLE_RATE
    };
    (samples as u64).max(1)
}

/// Semitones a step plays, from its `STEP.PITCH` parameter.
///
/// 73 options over ±36 semitones, so one option is exactly one semitone.
pub fn step_semitones(p: &[f32; NUM_PARAMS], step: usize) -> f32 {
    let v = p[step_param(step, F_PITCH)].clamp(0.0, 1.0);
    let options = (PITCH_COUNT - 1) as f32;
    ((v * options + 0.5) as i32 - (options as i32 / 2)) as f32
}

/// How many times a step retriggers, from its `STEP.RATCH` parameter.
pub fn ratchet_count(p: &[f32; NUM_PARAMS], step: usize) -> u32 {
    let v = p[step_param(step, F_RATCHET)].clamp(0.0, 1.0);
    let options = (RATCHET_COUNT - 1) as f32;
    (((v * options + 0.5) as u32) + 1).clamp(1, RATCHET_COUNT as u32)
}

/// Does this step make sound?
///
/// Disabled steps never play. A soloed step silences every step that is not
/// soloed — so with no solo anywhere, every enabled step plays.
pub fn step_plays(p: &[f32; NUM_PARAMS], step: usize) -> bool {
    if p[step_param(step, F_ENABLE)] <= 0.5 {
        return false;
    }
    let any_solo = (0..STEPS).any(|s| p[step_param(s, F_SOLO)] > 0.5);
    !any_solo || p[step_param(step, F_SOLO)] > 0.5
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::params::{default_params, P_DLY_DIV, P_GATE_MODE, P_RESET, P_TEMPO};
    use std::vec;
    use std::vec::Vec;

    /// A parameter array with the factory patch plus overrides.
    fn params(overrides: &[(usize, f32)]) -> [f32; NUM_PARAMS] {
        let mut p = default_params();
        for (i, v) in overrides {
            p[*i] = *v;
        }
        p
    }

    /// One trigger, as seen from outside the sequencer.
    #[derive(Clone, Copy, Debug, PartialEq)]
    struct Fired {
        /// The sample the trigger fired on.
        pos: u64,
        /// The step whose trigger it was.
        step: u8,
        /// The step the playhead was on when it fired.
        playhead: usize,
        /// Semitones the step played.
        semis: f32,
    }

    /// Run `seconds` of a started sequencer over a silent voice, returning
    /// every trigger it fired.
    fn run(p: &[f32; NUM_PARAMS], seconds: f32) -> Vec<Fired> {
        let mut seq = Sequencer::new();
        let mut voice = Voice::new();
        voice.control(p);
        seq.start();

        let mut fired = Vec::new();
        let mut last = 0u32;
        let n = (seconds * SAMPLE_RATE) as usize;
        for _ in 0..n {
            seq.tick(p, &mut voice);
            if seq.trigger_count() != last {
                last = seq.trigger_count();
                let (step, semis, _) = seq.last_trigger().expect("a trigger was counted");
                fired.push(Fired {
                    // `position` has already advanced past the sample the
                    // trigger fired on.
                    pos: seq.position() - 1,
                    step,
                    playhead: seq.step(),
                    semis,
                });
            }
        }
        fired
    }

    /// The sample the first trigger of `step` fired on.
    fn first_of(fired: &[Fired], step: u8) -> u64 {
        fired
            .iter()
            .find(|f| f.step == step)
            .unwrap_or_else(|| panic!("step {step} never fired: {fired:?}"))
            .pos
    }

    /// Every step disabled except the ones named.
    fn only(steps: &[usize]) -> Vec<(usize, f32)> {
        (0..STEPS)
            .filter(|s| !steps.contains(s))
            .map(|s| (step_param(s, F_ENABLE), 0.0))
            .collect()
    }

    /// A 16th note at 120 BPM: 6 pulses, 0.125 s.
    fn sixteenths() -> (usize, f32) {
        (P_RATE, 6.0 / 7.0)
    }

    #[test]
    fn a_stopped_sequencer_fires_nothing() {
        let p = params(&[]);
        let mut seq = Sequencer::new();
        let mut voice = Voice::new();
        for _ in 0..(SAMPLE_RATE as usize) {
            seq.tick(&p, &mut voice);
        }
        assert_eq!(seq.trigger_count(), 0);
        assert!(!seq.running());
    }

    #[test]
    fn free_run_plays_without_a_transport() {
        let p = params(&[(P_FREERUN, 1.0)]);
        let mut seq = Sequencer::new();
        let mut voice = Voice::new();
        voice.control(&p);
        for _ in 0..(SAMPLE_RATE as usize) {
            seq.tick(&p, &mut voice);
        }
        assert!(seq.trigger_count() > 0, "free-run never played");
    }

    #[test]
    fn steps_advance_in_order_and_wrap() {
        // One step per 16th at 120 BPM is 0.125 s; sixteen of them is two
        // bars, so the playhead wraps twice.
        let p = params(&[(P_TEMPO, 0.4), sixteenths()]);
        let fired = run(&p, 2.0);
        assert!(fired.len() >= 16, "only {} steps fired", fired.len());
        for (i, f) in fired.iter().enumerate() {
            assert_eq!(
                f.step as usize,
                i % STEPS,
                "step {i} fired step {}, expected {}",
                f.step,
                i % STEPS
            );
        }
    }

    #[test]
    fn the_first_trigger_lands_on_the_first_step() {
        let p = params(&[(P_TEMPO, 0.4), sixteenths()]);
        let fired = run(&p, 0.5);
        assert_eq!(fired[0].step, 0, "the sequence did not start on step 1");
    }

    #[test]
    fn a_disabled_step_makes_no_sound_but_the_clock_still_advances() {
        let p = params(&[(P_TEMPO, 0.4), (step_param(2, F_ENABLE), 0.0)]);
        let fired = run(&p, 1.2);
        assert!(fired.iter().all(|f| f.step != 2), "a disabled step fired");
        // And the playhead still went past it: step 3 must appear.
        assert!(fired.iter().any(|f| f.step == 3));
    }

    #[test]
    fn a_solo_silences_every_step_that_is_not() {
        let p = params(&[(P_TEMPO, 0.4), (step_param(5, F_SOLO), 1.0)]);
        let fired = run(&p, 2.0);
        assert!(!fired.is_empty(), "the soloed step never fired");
        assert!(
            fired.iter().all(|f| f.step == 5),
            "a solo let another step through: {fired:?}"
        );
    }

    #[test]
    fn a_solo_still_respects_enable() {
        let p = params(&[
            (P_TEMPO, 0.4),
            (step_param(5, F_SOLO), 1.0),
            (step_param(5, F_ENABLE), 0.0),
        ]);
        let fired = run(&p, 1.0);
        assert!(fired.is_empty(), "a disabled soloed step fired");
    }

    #[test]
    fn step_pitch_is_whole_semitones_around_zero() {
        let mut p = params(&[]);
        p[step_param(0, F_PITCH)] = 0.5;
        assert_eq!(step_semitones(&p, 0), 0.0);
        p[step_param(0, F_PITCH)] = 1.0;
        assert_eq!(step_semitones(&p, 0), 36.0);
        p[step_param(0, F_PITCH)] = 0.0;
        assert_eq!(step_semitones(&p, 0), -36.0);
        p[step_param(0, F_PITCH)] = 0.5 + 1.0 / 72.0;
        assert_eq!(step_semitones(&p, 0), 1.0);
    }

    #[test]
    fn a_negative_offset_fires_early_and_a_positive_one_late() {
        // Measured on step 2, not step 1: the first step's boundary is the
        // moment the transport started, so there is nothing before it to fire
        // early into.
        let base = params(&[(P_TEMPO, 0.4), sixteenths()]);
        let early = params(&[(P_TEMPO, 0.4), sixteenths(), (step_param(1, F_OFFSET), 0.0)]);
        let late = params(&[(P_TEMPO, 0.4), sixteenths(), (step_param(1, F_OFFSET), 1.0)]);

        let t0 = first_of(&run(&base, 0.5), 1);
        let te = first_of(&run(&early, 0.5), 1);
        let tl = first_of(&run(&late, 0.5), 1);

        let len = step_len_samples(&base, 0.0, false);
        let expected = (0.45 * len as f32) as u64;
        assert!(
            te < t0,
            "a negative offset did not fire early: {te} vs {t0}"
        );
        assert!(tl > t0, "a positive offset did not fire late: {tl} vs {t0}");
        assert!(
            t0 - te >= expected - 2 && t0 - te <= expected + 2,
            "an early step moved {0} samples, expected about {expected}",
            t0 - te
        );
    }

    #[test]
    fn an_early_step_fires_before_the_playhead_reaches_it() {
        // The lookahead window: step 2's trigger belongs to step 2 and fires
        // while the playhead is still on step 1 — and the playhead then moves
        // at the boundary, after the trigger.
        let p = params(&[(P_TEMPO, 0.4), sixteenths(), (step_param(1, F_OFFSET), 0.0)]);
        let mut seq = Sequencer::new();
        let mut voice = Voice::new();
        voice.control(&p);
        seq.start();

        let mut fired_at = None;
        let mut playhead_at = None;
        let mut last = 0u32;
        for _ in 0..(SAMPLE_RATE as usize / 2) {
            seq.tick(&p, &mut voice);
            let pos = seq.position() - 1;
            if fired_at.is_none() && seq.trigger_count() != last {
                last = seq.trigger_count();
                let (step, _, _) = seq.last_trigger().expect("a trigger was counted");
                if step == 1 {
                    fired_at = Some((pos, seq.step()));
                }
            }
            if playhead_at.is_none() && seq.step() == 1 {
                playhead_at = Some(pos);
            }
        }

        let (pos, playhead) = fired_at.expect("step 2 never fired");
        assert_eq!(
            playhead, 0,
            "the playhead had already moved when an early step fired"
        );
        let playhead_at = playhead_at.expect("the playhead never reached step 2");
        assert!(
            pos < playhead_at,
            "the early trigger at {pos} did not precede the playhead at {playhead_at}"
        );
    }

    #[test]
    fn an_early_step_does_not_swallow_the_previous_steps_ratchets() {
        // Step 1 ratchets eight times; step 2 is as early as it can be. Both
        // windows are live, so every trigger of both must still arrive.
        let p = params(&[
            (P_TEMPO, 0.4),
            sixteenths(),
            (step_param(0, F_RATCHET), 1.0),
            (step_param(1, F_OFFSET), 0.0),
        ]);
        let fired = run(&p, 0.3);
        let step0 = fired.iter().filter(|f| f.step == 0).count();
        let step1 = fired.iter().filter(|f| f.step == 1).count();
        assert_eq!(step0, 8, "step 1 fired {step0} ratchets, not 8");
        assert!(step1 >= 1, "the early step never fired");
    }

    #[test]
    fn swing_delays_only_the_off_beat_steps() {
        let straight = params(&[(P_TEMPO, 0.4), sixteenths()]);
        let swung = params(&[(P_TEMPO, 0.4), sixteenths(), (P_SWING, 1.0)]);

        let a = run(&straight, 1.0);
        let b = run(&swung, 1.0);

        assert_eq!(
            first_of(&a, 0),
            first_of(&b, 0),
            "swing moved an on-beat step"
        );
        assert!(
            first_of(&b, 1) > first_of(&a, 1),
            "swing did not delay the off-beat step"
        );
    }

    #[test]
    fn a_ratchet_fires_its_step_more_than_once() {
        let plain = params(&[(P_TEMPO, 0.4), sixteenths()]);
        let ratcheted = params(&[
            (P_TEMPO, 0.4),
            sixteenths(),
            (step_param(0, F_RATCHET), 1.0),
        ]);

        let a = run(&plain, 0.3).len();
        let b = run(&ratcheted, 0.3).len();
        assert_eq!(b, a + 7, "an 8-ratchet step fired {b} times, not {}", a + 7);
    }

    #[test]
    fn ratchets_are_evenly_spaced() {
        // Spaced from the scheduled time, so the interval between triggers is
        // the step length over the ratchet count and nothing drifts.
        let p = params(&[
            (P_TEMPO, 0.4),
            sixteenths(),
            (step_param(0, F_RATCHET), 1.0),
        ]);
        let fired: Vec<u64> = run(&p, 0.2)
            .iter()
            .filter(|f| f.step == 0)
            .map(|f| f.pos)
            .collect();
        assert_eq!(fired.len(), 8, "expected eight ratchets, got {fired:?}");
        let len = step_len_samples(&p, 0.0, false);
        let expected = len / 8;
        for pair in fired.windows(2) {
            let gap = pair[1] - pair[0];
            assert!(
                gap.abs_diff(expected) <= 1,
                "ratchet gap {gap} is not the expected {expected}"
            );
        }
    }

    #[test]
    fn ratchet_counts_quantise_onto_one_to_eight() {
        let mut p = params(&[]);
        p[step_param(0, F_RATCHET)] = 0.0;
        assert_eq!(ratchet_count(&p, 0), 1);
        p[step_param(0, F_RATCHET)] = 1.0;
        assert_eq!(ratchet_count(&p, 0), 8);
        p[step_param(0, F_RATCHET)] = 0.5;
        assert_eq!(ratchet_count(&p, 0), 5);
    }

    #[test]
    fn the_rate_parameter_selects_a_pulse_count() {
        let mut p = params(&[]);
        p[P_RATE] = 0.0;
        assert_eq!(rate_pulses(&p), 96);
        p[P_RATE] = 1.0;
        assert_eq!(rate_pulses(&p), 3);
        // The default is the fifth option: an 8th note.
        assert_eq!(rate_pulses(&default_params()), 12);
    }

    #[test]
    fn an_external_clock_advances_steps_by_pulse_count() {
        let mut p = params(&[(P_CLOCK_SRC, 1.0)]);
        p[P_RATE] = 2.0 / 7.0; // 24 pulses: one step per quarter note
        let mut seq = Sequencer::new();
        let mut voice = Voice::new();
        voice.control(&p);
        seq.start();

        // 24 pulses should move the playhead exactly one step.
        for _ in 0..24 {
            seq.clock_pulse(&p);
        }
        assert_eq!(seq.step(), 1, "24 pulses did not advance one step");
        for _ in 0..24 {
            seq.clock_pulse(&p);
        }
        assert_eq!(seq.step(), 2);
    }

    #[test]
    fn an_external_clock_does_nothing_while_stopped() {
        let p = params(&[(P_CLOCK_SRC, 1.0)]);
        let mut seq = Sequencer::new();
        for _ in 0..100 {
            seq.clock_pulse(&p);
        }
        assert_eq!(seq.step(), 0);
    }

    #[test]
    fn clock_pulses_are_ignored_under_the_internal_clock() {
        // A device that is not following a clock does not read one: counting
        // pulses here as well would advance the playhead twice. Two runs of
        // the same patch, one fed a pulse on every sample, must be identical.
        let p = params(&[(P_TEMPO, 0.4), sixteenths()]);

        let mut with_pulses = Sequencer::new();
        let mut without = Sequencer::new();
        let mut voice = Voice::new();
        voice.control(&p);
        with_pulses.start();
        without.start();

        for _ in 0..(SAMPLE_RATE as usize) {
            with_pulses.clock_pulse(&p);
            with_pulses.tick(&p, &mut voice);
            without.tick(&p, &mut voice);
            assert_eq!(
                with_pulses.step(),
                without.step(),
                "a pulse moved the playhead"
            );
        }
        assert_eq!(with_pulses.trigger_count(), without.trigger_count());
        assert!(without.trigger_count() > 0, "the sequence never played");
    }

    #[test]
    fn an_early_offset_under_an_external_clock_lands_on_the_boundary() {
        // No lookahead under someone else's clock: the next boundary is not
        // known until the pulses arrive, so an early step fires on it.
        let p = params(&[
            (P_CLOCK_SRC, 1.0),
            (P_RATE, 2.0 / 7.0),
            (step_param(1, F_OFFSET), 0.0),
        ]);
        let mut seq = Sequencer::new();
        let mut voice = Voice::new();
        voice.control(&p);
        seq.start();

        let mut fired = Vec::new();
        let mut last = 0u32;
        for _ in 0..(SAMPLE_RATE as usize) {
            seq.tick(&p, &mut voice);
            if seq.step() == 1 && seq.trigger_count() != last {
                last = seq.trigger_count();
                let (step, _, _) = seq.last_trigger().expect("a trigger was counted");
                fired.push((step, seq.step()));
            }
            // One pulse every 500 samples is 24 pulses in 12,000 samples, so
            // the playhead reaches step 2 inside the loop.
            if seq.position().is_multiple_of(500) {
                seq.clock_pulse(&p);
            }
        }
        assert!(!fired.is_empty(), "step 2 never fired");
        assert!(
            fired
                .iter()
                .all(|(step, playhead)| *step as usize == *playhead),
            "an early step fired ahead of the playhead under an external clock: {fired:?}"
        );
    }

    #[test]
    fn start_rewinds_and_stop_holds() {
        let p = params(&[(P_TEMPO, 0.4), sixteenths()]);
        let mut seq = Sequencer::new();
        let mut voice = Voice::new();
        voice.control(&p);
        seq.start();
        for _ in 0..(SAMPLE_RATE as usize / 2) {
            seq.tick(&p, &mut voice);
        }
        assert!(seq.step() > 0, "the playhead never moved");

        seq.stop();
        let frozen = seq.step();
        for _ in 0..(SAMPLE_RATE as usize) {
            seq.tick(&p, &mut voice);
        }
        assert_eq!(seq.step(), frozen, "a stopped sequencer kept advancing");

        seq.start();
        assert_eq!(seq.step(), 0, "Start did not rewind");
    }

    #[test]
    fn the_gate_closes_on_the_sample_it_was_scheduled_for() {
        // Gate mode, one step, half a step of gate: the release must land
        // half a step after the trigger.
        let mut overrides = vec![
            (P_TEMPO, 0.4),
            sixteenths(),
            (P_GATE_MODE, 1.0),
            (step_param(0, F_GATE), 0.5),
        ];
        overrides.extend(only(&[0]));
        let p = params(&overrides);

        let mut seq = Sequencer::new();
        let mut voice = Voice::new();
        voice.control(&p);
        seq.start();

        let len = step_len_samples(&p, 0.0, false);
        let gate_len = (0.5 * len as f32) as u64;
        let mut triggered_at = None;
        for _ in 0..(len as usize * 2) {
            seq.tick(&p, &mut voice);
            if triggered_at.is_none() && seq.trigger_count() == 1 {
                triggered_at = Some(seq.position() - 1);
            }
        }

        let triggered_at = triggered_at.expect("the step never fired");
        assert_eq!(
            seq.last_release(),
            Some(triggered_at + gate_len),
            "the gate did not close half a step after the trigger"
        );
        assert_eq!(seq.release_count(), 1);
    }

    #[test]
    fn a_disabled_step_does_not_cut_the_previous_note_short() {
        // Step 1 holds its gate for a whole step and step 2 is muted: the
        // note must still be released on step 1's schedule.
        let mut overrides = vec![
            (P_TEMPO, 0.4),
            sixteenths(),
            (P_GATE_MODE, 1.0),
            (step_param(0, F_GATE), 1.0),
        ];
        overrides.extend(only(&[0]));
        let p = params(&overrides);

        let mut seq = Sequencer::new();
        let mut voice = Voice::new();
        voice.control(&p);
        seq.start();

        let len = step_len_samples(&p, 0.0, false);
        let mut triggered_at = None;
        for _ in 0..(len as usize * 3) {
            seq.tick(&p, &mut voice);
            if triggered_at.is_none() && seq.trigger_count() == 1 {
                triggered_at = Some(seq.position() - 1);
            }
        }
        let triggered_at = triggered_at.expect("the step never fired");
        assert_eq!(
            seq.last_release(),
            Some(triggered_at + len),
            "the muted step cancelled the gate"
        );
    }

    #[test]
    fn a_stop_in_the_middle_of_a_note_still_closes_the_gate() {
        let mut overrides = vec![
            (P_TEMPO, 0.4),
            sixteenths(),
            (P_GATE_MODE, 1.0),
            (step_param(0, F_GATE), 1.0),
        ];
        overrides.extend(only(&[0]));
        let p = params(&overrides);

        let mut seq = Sequencer::new();
        let mut voice = Voice::new();
        voice.control(&p);
        seq.start();

        let len = step_len_samples(&p, 0.0, false);
        for _ in 0..(len as usize / 4) {
            seq.tick(&p, &mut voice);
        }
        assert_eq!(seq.release_count(), 0, "the gate closed too early");
        seq.stop();
        for _ in 0..(len as usize * 2) {
            seq.tick(&p, &mut voice);
        }
        assert_eq!(seq.release_count(), 1, "a Stop left the gate hanging");
    }

    #[test]
    fn a_rewind_closes_the_gate_it_interrupted() {
        let mut overrides = vec![
            (P_TEMPO, 0.4),
            sixteenths(),
            (P_GATE_MODE, 1.0),
            (step_param(0, F_GATE), 1.0),
        ];
        overrides.extend(only(&[0]));
        let p = params(&overrides);

        let mut seq = Sequencer::new();
        let mut voice = Voice::new();
        voice.control(&p);
        seq.start();

        let len = step_len_samples(&p, 0.0, false);
        for _ in 0..(len as usize / 4) {
            seq.tick(&p, &mut voice);
        }
        seq.rewind();
        seq.tick(&p, &mut voice);
        assert_eq!(seq.release_count(), 1, "the rewind left a note held");
        assert_eq!(seq.step(), 0);
    }

    #[test]
    fn reset_rewinds_without_touching_the_transport() {
        let p = params(&[(P_TEMPO, 0.4), sixteenths()]);
        let mut seq = Sequencer::new();
        let mut voice = Voice::new();
        voice.control(&p);
        seq.start();
        for _ in 0..(SAMPLE_RATE as usize / 2) {
            seq.tick(&p, &mut voice);
        }
        assert!(seq.step() > 0);
        seq.rewind();
        assert_eq!(seq.step(), 0);
        assert!(seq.running(), "rewind stopped the transport");
        // And the reset parameter is what the engine calls it through.
        assert_eq!(P_RESET, crate::params::CLOCK_BASE + 4);
    }

    #[test]
    fn a_tempo_change_applies_from_the_next_step() {
        // The current window's length is fixed when it is scheduled, so a
        // tempo change is heard one step later rather than mid-step.
        let slow = params(&[(P_TEMPO, 0.0), sixteenths()]);
        let fast = params(&[(P_TEMPO, 1.0), sixteenths()]);
        let mut seq = Sequencer::new();
        let mut voice = Voice::new();
        voice.control(&slow);
        seq.start();

        for _ in 0..1000 {
            seq.tick(&slow, &mut voice);
        }
        let boundary = seq.boundary();
        let len = step_len_samples(&slow, 0.0, false);
        // Switch to the fast tempo and run past the current window's end.
        for _ in 0..(len as usize) {
            seq.tick(&fast, &mut voice);
        }
        assert!(seq.step() >= 1, "the playhead never advanced");
        // The first step still lasted its scheduled length, so the second
        // boundary is one slow step after the first.
        let expected = boundary + len;
        assert!(
            seq.boundary() >= expected,
            "the current step was shortened by a tempo change: {} < {expected}",
            seq.boundary()
        );
    }

    #[test]
    fn a_continue_after_a_long_stop_does_not_catch_up() {
        // Two seconds of stop at 16ths is sixteen steps that went by. They
        // are gone, not owed: `Continue` plays the step it stopped on.
        let p = params(&[(P_TEMPO, 0.4), sixteenths()]);
        let mut seq = Sequencer::new();
        let mut voice = Voice::new();
        voice.control(&p);
        seq.start();
        for _ in 0..(SAMPLE_RATE as usize / 4) {
            seq.tick(&p, &mut voice);
        }
        let step = seq.step();

        seq.stop();
        for _ in 0..(SAMPLE_RATE as usize * 2) {
            seq.tick(&p, &mut voice);
        }
        assert_eq!(seq.step(), step, "a stopped sequencer moved the playhead");

        seq.continue_playing();
        let before = seq.trigger_count();
        // Well under one step, so the only trigger that can fire is the step
        // the sequence resumed on.
        let len = step_len_samples(&p, 0.0, false);
        for _ in 0..(len as usize / 2) {
            seq.tick(&p, &mut voice);
        }
        assert_eq!(
            seq.trigger_count() - before,
            1,
            "the sequencer replayed the steps it missed"
        );
        assert_eq!(
            seq.step(),
            step,
            "Continue did not pick up where it stopped"
        );
    }

    #[test]
    fn switching_to_an_external_clock_drops_the_lookahead_window() {
        // A lookahead window belongs to the internal clock. Once the device
        // follows someone else's, step 2 must not fire early off a window
        // scheduled before the switch.
        let mut p = params(&[(P_TEMPO, 0.4), sixteenths(), (step_param(1, F_OFFSET), 0.0)]);
        let mut seq = Sequencer::new();
        let mut voice = Voice::new();
        voice.control(&p);
        seq.start();

        let len = step_len_samples(&p, 0.0, false);
        // Far enough in that step 2's early trigger is scheduled but not due.
        for _ in 0..(len as usize / 4) {
            seq.tick(&p, &mut voice);
        }
        p[P_CLOCK_SRC] = 1.0;
        let before = seq.trigger_count();
        // No pulses arrive, so the playhead cannot move.
        for _ in 0..(len as usize) {
            seq.tick(&p, &mut voice);
        }
        assert_eq!(seq.step(), 0);
        assert_eq!(
            seq.trigger_count(),
            before,
            "a stale lookahead window fired under an external clock"
        );
    }

    #[test]
    fn a_step_length_is_never_zero() {
        let mut p = params(&[]);
        p[P_TEMPO] = 1.0;
        p[P_RATE] = 1.0;
        assert!(step_len_samples(&p, 0.0, false) >= 1);
        assert!(step_len_samples(&p, 0.0, true) >= 1);
    }

    #[test]
    fn two_runs_of_the_same_sequence_agree() {
        let p = params(&[
            (P_TEMPO, 0.4),
            sixteenths(),
            (step_param(1, F_RATCHET), 0.5),
            (step_param(2, F_OFFSET), 0.0),
        ]);
        assert_eq!(run(&p, 1.0), run(&p, 1.0));
    }

    #[test]
    fn the_division_parameter_selects_a_pulse_count() {
        let mut p = default_params();
        for (i, pulses) in DIV_PULSES.iter().enumerate() {
            p[P_DLY_DIV] = i as f32 / (DIV_COUNT - 1) as f32;
            assert_eq!(div_pulses(&p), *pulses, "option {i}");
        }
    }

    #[test]
    fn a_synced_delay_follows_the_internal_tempo() {
        let mut p = default_params();
        p[P_TEMPO] = 0.4; // 120 BPM
                          // A quarter note at 120 BPM is half a second, which is the whole line.
        let s = synced_delay_s(&p, 24, None, 0.5);
        assert!((s - 0.5).abs() < 1.0e-4, "a quarter at 120 BPM was {s}");
    }

    #[test]
    fn a_synced_delay_halves_until_it_fits() {
        let mut p = default_params();
        p[P_TEMPO] = 0.0; // 40 BPM: a beat is 1.5 s
                          // A half note is 3 s, which a half-second line cannot hold. It halves
                          // to a 16th — 6 pulses, 0.375 s — rather than drifting out of time.
        let s = synced_delay_s(&p, 48, None, 0.5);
        assert!((s - 0.375).abs() < 1.0e-4, "the fallback landed on {s}");
        // And it never goes below a 32nd, whatever the clock.
        let slowest = synced_delay_s(&p, 3, None, 0.5);
        assert!((slowest - 0.1875).abs() < 1.0e-4, "a 32nd was {slowest}");
    }

    #[test]
    fn a_synced_delay_follows_a_measured_external_clock() {
        let p = default_params();
        // 500 samples a pulse is 240 BPM, so a quarter is 24 pulses = 12,000
        // samples = 0.25 s — and the `TEMPO` knob, which says 120, is ignored.
        let s = synced_delay_s(&p, 24, Some(500.0), 0.5);
        assert!(
            (s - 0.25).abs() < 1.0e-6,
            "the measured clock was ignored: {s}"
        );
    }
}

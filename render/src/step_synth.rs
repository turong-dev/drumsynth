//! Host-side audition of the step-synth instrument.
//!
//! What `render step-synth` writes: a short piece that exercises the voice the
//! way a player would, then the sequencer the way the instrument plays itself.
//! Four passes — the factory patch, a held gate, a patch with the modulators
//! opened up, and eight steps on the internal clock — each with a printed
//! timeline.
//!
//! The notes in the first three passes are fired on block boundaries here.
//! That is a limitation of this harness rather than of the instrument: it
//! applies events between blocks, where the sequencer places its own triggers
//! to the sample. The fourth pass is the one that hears the sequencer do that.

use step_synth_engine::{
    dsp::SendFx, MidiEvent, StepSynth, BLOCK, NUM_PARAMS, PARAMS, SAMPLE_RATE,
};

use crate::wav::append_block;

/// One scheduled event, in seconds from the start of a pass.
enum Event {
    /// Start a note: semitones from base pitch, velocity.
    Note(f32, f32),
    /// Close the gate.
    Release,
    /// Set a parameter by flat index.
    Param(usize, f32),
    /// MIDI `Start`: rewind to step 1 and play.
    Start,
    /// MIDI `Stop`.
    Stop,
}

/// Render the demo, with any `NAME=VALUE` overrides applied first.
///
/// Returns interleaved stereo and a `(seconds, what)` timeline for printing.
pub fn render_demo(overrides: &[(usize, f32)]) -> (Vec<f32>, Vec<(f32, String)>) {
    let mut engine = StepSynth::new();
    for (idx, value) in overrides {
        engine.set_param(*idx, *value);
    }

    let mut out: Vec<f32> = Vec::new();
    let mut marks: Vec<(f32, String)> = Vec::new();
    let mut at = 0.0f32;

    // --- pass 1: the factory patch, eight notes -------------------------
    marks.push((at, "factory patch, trigger mode, eight notes".into()));
    let pitches = [0.0, 0.0, 7.0, 12.0, 0.0, 3.0, 7.0, -12.0];
    let mut events = Vec::new();
    for (i, semis) in pitches.iter().enumerate() {
        let t = at + i as f32 * 0.3;
        events.push((t, Event::Note(*semis, 0.6 + 0.4 * (i % 3) as f32 / 2.0)));
    }
    run(
        &mut engine,
        &mut out,
        at,
        &events,
        at + pitches.len() as f32 * 0.3 + 1.0,
    );
    at = out.len() as f32 / 2.0 / SAMPLE_RATE;

    // --- pass 2: a held gate --------------------------------------------
    marks.push((
        at,
        "gate mode: one note held for 1.2 s, then released".into(),
    ));
    let events = vec![
        (
            at,
            Event::Param(step_synth_engine::params::P_GATE_MODE, 1.0),
        ),
        (at + 0.05, Event::Note(0.0, 1.0)),
        (at + 1.25, Event::Release),
    ];
    let end = at + 3.0;
    run(&mut engine, &mut out, at, &events, end);
    at = out.len() as f32 / 2.0 / SAMPLE_RATE;

    // --- pass 3: the modulators -----------------------------------------
    marks.push((
        at,
        "trigger mode again, with LFO 1 on the cutoff and the slope on the pitch".into(),
    ));
    use step_synth_engine::params::{
        P_GATE_MODE, P_LFO1_DEP, P_LFO1_DST, P_LFO1_RATE, P_SLP_DEP, P_SLP_DST, P_SLP_RATE,
    };
    let events = vec![
        (at, Event::Param(P_GATE_MODE, 0.0)),
        (at, Event::Param(P_LFO1_RATE, 0.7)),
        (at, Event::Param(P_LFO1_DEP, 1.0)),
        (at, Event::Param(P_LFO1_DST, 0.0)),
        (at, Event::Param(P_SLP_RATE, 0.8)),
        (at, Event::Param(P_SLP_DEP, 1.0)),
        (at, Event::Param(P_SLP_DST, 1.0 / 3.0)),
    ];
    let mut notes = events;
    for i in 0..8 {
        notes.push((at + i as f32 * 0.25, Event::Note(0.0, 0.9)));
    }
    let end = at + 3.0;
    run(&mut engine, &mut out, at, &notes, end);
    at = out.len() as f32 / 2.0 / SAMPLE_RATE;

    // --- pass 4: the sequencer -----------------------------------------
    marks.push((
        at,
        "the sequencer: eight steps on the internal clock, gate mode, with a \
         ratchet, an early step and a muted one"
            .into(),
    ));
    let events = sequence_events(at);
    run(&mut engine, &mut out, at, &events, at + SEQUENCE_SECONDS);

    (out, marks)
}

/// How long the sequencer pass runs.
///
/// Two cycles of eight 8th-note steps at 120 BPM, which is 2 s a cycle.
const SEQUENCE_SECONDS: f32 = 4.0;

/// The sequencer pass: eight steps on the instrument's own clock.
///
/// Factored out of [`render_demo`] so a test can drive exactly what the demo
/// drives and assert that the sequencer fired, rather than inferring it from a
/// digest. The modulators go back to no effect first, so what is heard is the
/// sequencing and not the patch pass 3 left behind.
fn sequence_events(at: f32) -> Vec<(f32, Event)> {
    use step_synth_engine::params::{
        step_param, F_ENABLE, F_OFFSET, F_PITCH, F_RATCHET, P_GATE_MODE, P_LFO1_DEP, P_RATE,
        P_SLP_DEP, P_TEMPO,
    };

    let mut events = vec![
        // A bipolar depth at centre is no effect — the factory patch's own
        // default, and what pass 3 moved away from.
        (at, Event::Param(P_LFO1_DEP, 0.5)),
        (at, Event::Param(P_SLP_DEP, 0.5)),
        // Gate mode, so a step's gate length and a ratchet's retriggers are
        // both audible; in trigger mode the gate parameter does nothing at all.
        (at, Event::Param(P_GATE_MODE, 1.0)),
        // 120 BPM in 8th notes. Both are the factory values, stated here so
        // the pass does not silently depend on them.
        (at, Event::Param(P_TEMPO, 0.4)),
        (at, Event::Param(P_RATE, 4.0 / 7.0)),
    ];

    // One option per semitone over ±36, so a semitone is 1/72 of the row.
    let pitches = [0.0, 0.0, 7.0, 12.0, 0.0, 3.0, 7.0, -12.0];
    for (step, semis) in pitches.iter().enumerate() {
        events.push((
            at,
            Event::Param(step_param(step, F_PITCH), (semis + 36.0) / 72.0),
        ));
    }

    // Step 3 retriggers three times inside its window; step 5 lands early, half
    // of the offset range below centre; step 6 is muted, so the clock advances
    // over it in silence.
    events.push((at, Event::Param(step_param(3, F_RATCHET), 2.0 / 7.0)));
    events.push((at, Event::Param(step_param(5, F_OFFSET), 0.25)));
    events.push((at, Event::Param(step_param(6, F_ENABLE), 0.0)));

    events.push((at + 0.05, Event::Start));
    events.push((at + SEQUENCE_SECONDS - 0.1, Event::Stop));
    events
}

/// Render `events` (absolute seconds) into `out`, from `start` up to `until`.
///
/// `start` and the event times are both absolute, so a pass can begin
/// wherever the previous one ended.
fn run(
    engine: &mut StepSynth,
    out: &mut Vec<f32>,
    start: f32,
    events: &[(f32, Event)],
    until: f32,
) {
    let mut l = [0.0f32; BLOCK];
    let mut r = [0.0f32; BLOCK];
    // Each pass gets a fresh bus, so a tail from one patch cannot bleed into
    // the next.
    let mut fx = SendFx::new();
    let mut next = 0usize;
    let mut clock = 0usize;

    while start + (clock as f32) / SAMPLE_RATE < until {
        // Events scheduled on block boundaries, applied before the block they
        // fall in. Anything already due fires now.
        let block_start = start + (clock as f32) / SAMPLE_RATE;
        while next < events.len() && events[next].0 <= block_start + BLOCK as f32 / SAMPLE_RATE {
            match &events[next].1 {
                Event::Note(semis, velocity) => engine.trigger(*semis, *velocity),
                Event::Release => engine.release(),
                Event::Param(idx, value) => engine.set_param(*idx, *value),
                Event::Start => engine.handle_event(MidiEvent::Start),
                Event::Stop => engine.handle_event(MidiEvent::Stop),
            }
            next += 1;
        }
        engine.process(&mut fx, &mut l, &mut r);
        append_block(out, &l, &r);
        clock += BLOCK;
    }
}

/// Flat index of the row named `name`, case-insensitively.
pub fn param_index(name: &str) -> Option<usize> {
    (0..NUM_PARAMS).find(|&i| PARAMS[i].name.eq_ignore_ascii_case(name))
}

/// Parse `NAME=VALUE` against the instrument's parameter table.
pub fn apply_param_arg(
    engine: &mut StepSynth,
    spec: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let (name, val) = spec
        .split_once('=')
        .ok_or_else(|| format!("bad --param '{spec}', expected NAME=VALUE"))?;

    let idx = param_index(name).ok_or_else(|| {
        format!(
            "no parameter named '{name}'. The table has {NUM_PARAMS} rows; `render step-synth --list` prints them"
        )
    })?;

    let value: f32 = val.parse()?;
    if !value.is_finite() {
        return Err(format!("--param {name} must be a finite number, got {value}").into());
    }
    engine.set_param(idx, value);
    Ok(())
}

/// Print the parameter table: flat index, `(group, index)` address, name.
pub fn print_table() {
    println!("{:<5} {:<12} {:<10} default", "flat", "address", "name");
    for (flat, info) in PARAMS.iter().enumerate() {
        let address = match step_synth_engine::address_of(flat) {
            Some(id) => format!("{} {}", id.group.name(), id.index),
            None => "—".to_string(),
        };
        println!(
            "{:<5} {:<12} {:<10} {}",
            flat, address, info.name, info.default
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_demo_renders_finite_bounded_audio() {
        let (samples, marks) = render_demo(&[]);
        assert!(!samples.is_empty());
        assert_eq!(marks.len(), 4, "the demo should print a timeline");
        for (i, s) in samples.iter().enumerate() {
            assert!(s.is_finite(), "non-finite sample at {i}");
            assert!(s.abs() <= 1.0, "sample {i} escaped unity: {s}");
        }
        // And it is not silence.
        let peak = samples.iter().fold(0.0f32, |m, s| m.max(s.abs()));
        assert!(peak > 0.01, "the demo rendered silence (peak {peak})");
    }

    #[test]
    fn the_demo_is_deterministic() {
        let (a, _) = render_demo(&[]);
        let (b, _) = render_demo(&[]);
        assert_eq!(a, b, "two renders of the same demo disagree");
    }

    #[test]
    fn a_param_arg_names_a_row() {
        let mut engine = StepSynth::new();
        apply_param_arg(&mut engine, "CUTOFF=0.9").unwrap();
        assert!(engine.param(step_synth_engine::params::P_CUTOFF) > 0.85);

        assert!(apply_param_arg(&mut engine, "NOT.A.PARAM=1").is_err());
        assert!(apply_param_arg(&mut engine, "CUTOFF").is_err());
    }

    #[test]
    fn the_sequence_pass_fires_the_sequencer() {
        let mut engine = StepSynth::new();
        let mut out = Vec::new();
        run(
            &mut engine,
            &mut out,
            0.0,
            &sequence_events(0.0),
            SEQUENCE_SECONDS,
        );

        // Two cycles of eight steps, less the muted one, plus the two extra
        // triggers step 3's ratchet adds. The last window may not have fired
        // before the Stop, so this is a floor rather than an exact count.
        let fired = engine.sequencer().trigger_count();
        assert!(fired >= 12, "the sequencer fired {fired} triggers");
        assert!(
            !engine.sequencer().running(),
            "the pass left the transport running"
        );
        assert!(
            out.iter().any(|&s| s != 0.0),
            "a running sequence rendered silence"
        );
    }

    /// The demo render, pinned — the step-synth device's bit-identity gate.
    ///
    /// The same tripwire the drum and mi-drum devices have, and for the same
    /// reason: rendered WAVs are gitignored, so a committed digest is how a
    /// baseline gets into the repo. It covers all four passes, which is what
    /// makes it worth pinning now rather than after the effects land — the
    /// sequencer's sample-accurate triggers are in it.
    ///
    /// The engine has no RNG seeded from outside: the voice's noise is a
    /// xorshift with a fixed seed, so unlike mi-drum there is no shared
    /// generator for two renders to interleave and the digest should be stable
    /// across processes. Check that before trusting a re-pin, because a digest
    /// that drifts between runs is a digest that gates nothing:
    ///
    /// ```text
    /// for i in $(seq 1 20); do
    ///   cargo test -q -p render step_synth 2>&1 | grep -oE "got 0x[0-9a-f]+"
    /// done | sort | uniq -c
    /// ```
    ///
    /// If a change is intentional, re-pin the constant; do not silently move
    /// it. Reproduce the audio with `cargo run -p render -- step-synth`.
    ///
    /// Re-pinned when the voice's post-filter saturator became the
    /// oscillator-level shaper's drive. `DRIVE` moved from a `soft_clip`
    /// after the filter to the shaper's input gain, and with `SHAPE.MIX` at its
    /// factory zero the stage is bypassed — so the factory patch lost its
    /// drive and the clip after the filter is a limiter at unity. The shaper
    /// itself contributes nothing until `SHAPE.MIX` is raised.
    ///
    /// Re-pinned again when the FX were wired in, for a reason worth stating
    /// because it is not a sound: the engine now sums a wet bus onto the dry
    /// one, and `-0.0 + 0.0` is `+0.0`. A silent voice emits `-0.0` — a
    /// negative sample times a closed envelope — and this digest hashes raw
    /// bits, so every silent sample moved. Nothing else moved: a render with
    /// the delay, the reverb and the master shaper disabled produces this same
    /// digest, which is also the proof that the FX contribute exactly nothing
    /// at the factory patch.
    ///
    /// Verified identical across 20 separate processes before each pin.
    const DEMO_DIGEST: u64 = 0xd74b_4501_d815_e469;

    #[test]
    fn demo_render_is_unchanged() {
        let (samples, _) = render_demo(&[]);

        // The gate has to exercise the instrument, or it would happily pin
        // silence.
        let peak = samples.iter().fold(0.0f32, |m, s| m.max(s.abs()));
        assert!(peak > 0.01, "demo render is near-silent: peak={peak}");
        assert!(
            samples.iter().all(|s| s.is_finite()),
            "demo render contains non-finite samples"
        );

        let actual = crate::digest(&samples);
        assert_eq!(
            actual, DEMO_DIGEST,
            "step-synth demo render moved: expected {DEMO_DIGEST:#018x}, got {actual:#018x}. \
             If the change is intentional, re-pin the constant; if not, a render path regressed."
        );
    }
}

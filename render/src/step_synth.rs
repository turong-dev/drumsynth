//! Host-side audition of the step-synth instrument.
//!
//! What `render step-synth` writes: a short piece that exercises the voice the
//! way a player would, with the transport stopped and the sequencer left out
//! of it. Three passes — the factory patch, a held gate, and a patch with the
//! modulators opened up — each with a printed timeline.
//!
//! Notes are fired on block boundaries here. That is a limitation of this
//! harness rather than of the instrument: it applies events between blocks,
//! where the sequencer places its own triggers to the sample. Auditioning a
//! running sequence is a separate pass.

use step_synth_engine::{StepSynth, BLOCK, NUM_PARAMS, PARAMS, SAMPLE_RATE};

use crate::wav::append_block;

/// One scheduled event, in seconds from the start of a pass.
enum Event {
    /// Start a note: semitones from base pitch, velocity.
    Note(f32, f32),
    /// Close the gate.
    Release,
    /// Set a parameter by flat index.
    Param(usize, f32),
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

    (out, marks)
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
            }
            next += 1;
        }
        engine.process(&mut l, &mut r);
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
        assert_eq!(marks.len(), 3, "the demo should print a timeline");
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
}

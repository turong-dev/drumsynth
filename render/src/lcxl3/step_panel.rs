//! Step-synth panel: static control maps and page state.
//!
//! I/O-free, fixed arrays, no alloc — matches `surface.rs`'s discipline so it
//! can move to `core` for the firmware later. This slice carries the page
//! state and the `(page, row, column) -> flat param` tables from
//! `docs/step-synth.md`.

#![cfg(feature = "live")]

use step_synth_engine::params::*;
use step_synth_engine::params::step_param;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Page {
    Sequencer,
    Synth,
    Fx,
}

/// Flat param index for an encoder on the sequencer page, or `None` when dark.
pub fn sequencer_encoder(row: usize, col: usize) -> Option<usize> {
    match (row, col) {
        (0, c) if c < 8 => Some(step_param(c, F_PITCH)),
        (1, c) if c < 8 => Some(step_param(c, F_GATE)),
        (2, c) if c < 8 => Some(step_param(c, F_OFFSET)),
        _ => None,
    }
}

pub fn synth_encoder(row: usize, col: usize) -> Option<usize> {
    match (row, col) {
        (0, 0) => Some(P_OSC1_FRQ),
        (0, 1) => Some(P_OSC2_FRQ),
        (0, 2) => Some(P_DETUNE),
        (0, 3) => Some(P_FM_AMT),
        (0, 4) => Some(P_OSC1_WAV),
        (0, 5) => Some(P_OSC2_WAV),
        (0, 6) => Some(P_PITCH_ENV),
        (0, 7) => None, // spare
        (1, 0) => Some(P_CUTOFF),
        (1, 1) => Some(P_RESO),
        (1, 2) => Some(P_ENV_AMT),
        (1, 3) => Some(P_DRIVE),
        (1, 4) => Some(P_LFO1_RATE),
        (1, 5) => Some(P_LFO1_DEP),
        (1, 6) => Some(P_LFO1_DST),
        (1, 7) => Some(P_LFO1_MODE),
        (2, 0) => Some(P_LFO2_RATE),
        (2, 1) => Some(P_LFO2_DEP),
        (2, 2) => Some(P_LFO2_DST),
        (2, 3) => Some(P_LFO2_MODE),
        (2, 4) => Some(P_SLP_RATE),
        (2, 5) => Some(P_SLP_DEP),
        (2, 6) => Some(P_SLP_DST),
        (2, 7) => Some(P_GATE_MODE),
        _ => None,
    }
}

pub fn synth_fader(col: usize) -> Option<usize> {
    match col {
        0 => Some(P_OSC1_LVL),
        1 => Some(P_OSC2_LVL),
        2 => Some(P_NOISE_LVL),
        3 => Some(P_FLT_ATT),
        4 => Some(P_FLT_DEC),
        5 => Some(P_VCA_ATT),
        6 => Some(P_VCA_DEC),
        7 => Some(P_SPARE),
        _ => None,
    }
}

pub fn fx_encoder(row: usize, col: usize) -> Option<usize> {
    // Page 3: OUT (col0), delay (col1), reverb (col2), clock (col3), dark 5-7, master 8
    match (row, col) {
        (0, 0) => Some(P_OUT_ALG),
        (0, 1) => Some(P_DLY_TIME),
        (0, 2) => Some(P_RVB_PRE),
        (0, 3) => Some(P_TEMPO),
        (1, 0) => Some(P_OUT_TIM),
        (1, 1) => Some(P_DLY_FB),
        (1, 2) => Some(P_RVB_FB),
        (1, 3) => Some(P_SWING),
        (2, 0) => Some(P_OUT_DRV),
        (2, 1) => Some(P_DLY_TONE),
        (2, 2) => Some(P_RVB_DAMP),
        (2, 3) => Some(P_CLOCK_SRC),
        _ => None,
    }
}

pub fn fx_encoder_extra(row: usize, col: usize) -> Option<usize> {
    // extra row 3 col 3 fields? clock has RESET/FREE too; keep simple: none
    let _ = (row, col);
    None
}

pub fn fx_fader(col: usize) -> Option<usize> {
    match col {
        0 => Some(P_OUT_MIX),
        1 => Some(P_DLY_MIX),
        2 => Some(P_RVB_MIX),
        3 => None,
        7 => Some(P_MASTER),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_mapped_params_in_range() {
        for p in (0..3).flat_map(|r| (0..8).map(move |c| synth_encoder(r, c)))
            .chain((0..8).map(synth_fader))
            .chain((0..3).flat_map(|r| (0..8).map(move |c| fx_encoder(r, c))))
            .chain((0..8).map(fx_fader))
            .chain((0..3).flat_map(|r| (0..8).map(move |c| sequencer_encoder(r, c))))
            .flatten()
        {
            assert!(p < NUM_PARAMS);
        }
    }

    #[test]
    fn sequencer_page_covers_all_steps() {
        for step in 0..8 {
            assert_eq!(sequencer_encoder(0, step), Some(step_param(step, F_PITCH)));
        }
    }
}
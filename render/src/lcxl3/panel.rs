//! The `Panel` trait: the narrow surface the driver talks to.
//!
//! Extracted so a second instrument (the step synth) can reuse all of
//! `driver.rs`'s DAW-mode, LED and OLED plumbing with a different state
//! machine behind it. `Surface<N>` is the first implementation; the
//! step-synth panel will be the second.

#![cfg(feature = "live")]

use super::surface::{Addr, Input, Outcome, Readout, Rgb, Surface, Title, COLUMNS, ENCODERS};
use super::wire;

pub trait Panel {
    type Outcome;
    type Addr: Copy;

    fn handle(&mut self, input: Input, now_ms: u32) -> Self::Outcome;

    fn encoder_addr(&self, row: u8, column: u8) -> Option<Self::Addr>;
    fn fader_addr(&self, column: u8) -> Option<Self::Addr>;

    fn title(&self) -> Title;
    fn encoder_names(&self) -> [Option<&'static str>; ENCODERS];
    fn encoder_leds(&self) -> [Rgb; ENCODERS];
    fn track_leds(&self) -> [Rgb; COLUMNS];
    fn group_leds(&self) -> [Rgb; COLUMNS];

    fn readout(&self, addr: Self::Addr) -> Option<Readout>;
}

impl<const N: usize> Panel for Surface<N> {
    type Outcome = Outcome;
    type Addr = Addr;

    fn handle(&mut self, input: Input, now_ms: u32) -> Self::Outcome {
        Surface::handle(self, input, now_ms)
    }

    fn encoder_addr(&self, row: u8, column: u8) -> Option<Self::Addr> {
        Surface::encoder_addr(self, row, column)
    }

    fn fader_addr(&self, column: u8) -> Option<Self::Addr> {
        Surface::fader_addr(self, column)
    }

    fn title(&self) -> Title {
        Surface::title(self)
    }

    fn encoder_names(&self) -> [Option<&'static str>; ENCODERS] {
        Surface::encoder_names(self)
    }

    fn encoder_leds(&self) -> [Rgb; ENCODERS] {
        Surface::encoder_leds(self)
    }

    fn track_leds(&self) -> [Rgb; COLUMNS] {
        Surface::track_leds(self)
    }

    fn group_leds(&self) -> [Rgb; COLUMNS] {
        Surface::group_leds(self)
    }

    fn readout(&self, addr: Self::Addr) -> Option<Readout> {
        Surface::readout(self, addr)
    }
}

// Keep `wire` referenced so the module's imports stay meaningful to tooling.
#[allow(dead_code)]
fn _touch_wire() {
    let _ = wire::MODE_DAW_CONTROL;
}
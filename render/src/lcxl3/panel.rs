//! The `Panel` trait: the narrow surface the driver talks to.
//!
//! Extracted so a second instrument (the step synth) can reuse all of
//! `driver.rs`'s DAW-mode, LED and OLED plumbing with a different state
//! machine behind it. `Surface<N>` is the drum device's implementation;
//! [`super::step_panel::StepPanel`] is the step-synth's.
//!
//! Both panels are I/O-free and obey the same discipline as `surface.rs`:
//! fixed arrays, no `std`, no `alloc`, `f32`. Only the driver formats strings
//! for the OLED.

#![cfg(feature = "live")]

use drum_engine::midi::MidiEvent;

use super::surface::{Addr, Input, Readout, Rgb, Surface, Title, COLUMNS, ENCODERS};
use super::wire::Control;

/// What one input produced, from a panel's point of view.
///
/// A panel supplies the engine events, whether the appearance changed, and
/// which address's readout should be raised. The address type is the panel's
/// own — `Addr` for the drum surface, a flat parameter index for the step
/// synth — so the driver never has to know how a panel names a parameter.
pub trait Outcome<Addr> {
    /// Visit the engine events this input produced, in order.
    fn for_each_event(&self, f: impl FnMut(MidiEvent));
    /// Whether the panel's appearance changed and needs repainting.
    fn repaint(&self) -> bool;
    /// The parameter whose per-control readout should be raised, if any.
    fn touched(&self) -> Option<Addr>;
}

impl Outcome<Addr> for super::surface::Outcome {
    fn for_each_event(&self, f: impl FnMut(MidiEvent)) {
        self.events().for_each(f);
    }

    fn repaint(&self) -> bool {
        self.repaint
    }

    fn touched(&self) -> Option<Addr> {
        self.touched
    }
}

/// The narrow surface the driver talks to.
pub trait Panel {
    type Outcome: Outcome<Self::Addr>;
    type Addr: Copy + PartialEq;

    fn handle(&mut self, input: Input, now_ms: u32) -> Self::Outcome;
    fn set_detent_lsb(&mut self, lsbs: i32);

    fn encoder_addr(&self, row: u8, column: u8) -> Option<Self::Addr>;
    fn fader_addr(&self, column: u8) -> Option<Self::Addr>;

    fn title(&self) -> Title;
    fn encoder_names(&self) -> [Option<&'static str>; ENCODERS];
    fn encoder_leds(&self) -> [Rgb; ENCODERS];
    fn track_leds(&self) -> [Rgb; COLUMNS];
    fn group_leds(&self) -> [Rgb; COLUMNS];

    fn readout(&self, addr: Self::Addr) -> Option<Readout>;

    /// The physical control an address is currently under, if any — needed
    /// to aim a per-control display at the right encoder or fader.
    ///
    /// Scans the encoder and fader maps, which are the only controls with
    /// per-control display targets (5..=36). A panel with button-driven
    /// parameters can override [`Self::readout_control`] to give those a
    /// display too.
    fn control_for(&self, addr: Self::Addr) -> Option<Control> {
        for row in 0..super::surface::ROWS as u8 {
            for column in 0..COLUMNS as u8 {
                if self.encoder_addr(row, column) == Some(addr) {
                    return Some(Control::Encoder { row, column });
                }
            }
        }
        for column in 0..COLUMNS as u8 {
            if self.fader_addr(column) == Some(addr) {
                return Some(Control::Fader { column });
            }
        }
        None
    }

    /// Where to aim the readout for an address that has no encoder or fader
    /// of its own — a button-driven parameter, for instance.
    fn readout_control(&self, _addr: Self::Addr) -> Option<Control> {
        None
    }
}

impl<const N: usize> Panel for Surface<N> {
    type Outcome = super::surface::Outcome;
    type Addr = Addr;

    fn handle(&mut self, input: Input, now_ms: u32) -> Self::Outcome {
        Surface::handle(self, input, now_ms)
    }

    fn set_detent_lsb(&mut self, lsbs: i32) {
        Surface::set_detent_lsb(self, lsbs)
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

/// The screen's title line.
///
/// The state's own name plus the page, and — because the eight names below
/// it are one row of three — which row they are. A modal UI that does not
/// show its mode is a worse MIDI mapping, and on a group screen the row is
/// part of the mode.
pub fn format_title(title: Title, row: u8) -> String {
    match title {
        Title::Macros { page, pages } => {
            if pages > 1 {
                format!("MACRO {}/{} R{}", page + 1, pages, row + 1)
            } else {
                format!("MACRO R{}", row + 1)
            }
        }
        Title::Group { group, page, pages } => {
            if pages > 1 {
                format!("{} {}/{} R{}", group.name(), page + 1, pages, row + 1)
            } else {
                format!("{} R{}", group.name(), row + 1)
            }
        }
        Title::Named { name, page, pages } => {
            if pages > 1 {
                format!("{name} {}/{} R{}", page + 1, pages, row + 1)
            } else {
                format!("{name} R{}", row + 1)
            }
        }
    }
}

//! Step-synth panel: the I/O-free UI state machine.
//!
//! Three fixed pages — `Sequencer`, `Synth`, `Fx` — with static control maps
//! from `docs/step-synth.md`, a shadow of every one of the engine's 113
//! parameters, and a readout for every control. It knows nothing about midir,
//! SysEx or the Launch Control XL 3: it speaks [`Input`] and emits
//! [`MidiEvent`]s, exactly like `surface.rs` does for the drum devices, so it
//! can move to `core` for the firmware later (fixed arrays, no `alloc`, no
//! `std`, `f32`).
//!
//! Because the driver is the only writer of parameters while it runs, the
//! shadow is seeded once from the engine and then tracks its own NRPN writes.
//! There is no reverse channel: the one piece of engine state the panel needs
//! that is not a parameter — the sequencer's playhead — arrives as
//! [`Input::Playhead`] from the host loop.

#![cfg(feature = "live")]

use step_synth_engine::params::*;
use step_synth_engine::{MidiEvent, ParamGroup, ParamId, ParamInfo, ParamKind, NRPN_MAX};

use super::panel;
use super::surface::{
    step_lsbs, Button, Input, Reading, Readout, Rgb, Title, COLUMNS, ENCODERS, ROWS,
};

/// The three pages, in the order Page ▲/▼ and Track ◀/▶ step through them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Page {
    Sequencer,
    Synth,
    Fx,
}

impl Page {
    pub const ALL: [Page; 3] = [Page::Sequencer, Page::Synth, Page::Fx];

    fn name(self) -> &'static str {
        match self {
            Page::Sequencer => "SEQ",
            Page::Synth => "SYNTH",
            Page::Fx => "FX",
        }
    }

    fn index(self) -> usize {
        match self {
            Page::Sequencer => 0,
            Page::Synth => 1,
            Page::Fx => 2,
        }
    }
}

/// Synth page, Shift held, encoder row 3 columns 5–8: the oscillator-level
/// shaper rows appended to the parameter table after the control-surface
/// layout was written. Shift swaps them with the four slope encoders in those
/// positions rather than taking a page away from the documented map.
pub const SHIFT_SYNTH_SHAPER: [usize; 4] = [P_SHAPE_ALG, P_SHAPE_TIM, P_SHAPE_MIX, P_SHAPE_SRC];

/// Synth page, upper button row: one discrete setting per column, cycling on
/// press. These duplicate the discrete encoder rows as fast toggles/cycles.
pub const SYNTH_BUTTONS: [usize; 8] = [
    P_OSC1_WAV,
    P_OSC2_WAV,
    P_LFO1_DST,
    P_LFO1_MODE,
    P_LFO2_DST,
    P_LFO2_MODE,
    P_SLP_DST,
    P_GATE_MODE,
];

/// FX page, upper button row: the discrete clock and delay settings that do
/// not have room in the three-row, four-column encoder grid.
pub const FX_BUTTONS: [usize; 6] = [
    P_DLY_SYNC,
    P_DLY_DIV,
    P_CLOCK_SRC,
    P_RATE,
    P_FREERUN,
    P_RESET,
];

/// Flat param index for an encoder on the sequencer page, or `None` when dark.
pub fn sequencer_encoder(row: usize, col: usize) -> Option<usize> {
    match (row, col) {
        (0, c) if c < STEPS => Some(step_param(c, F_PITCH)),
        (1, c) if c < STEPS => Some(step_param(c, F_GATE)),
        (2, c) if c < STEPS => Some(step_param(c, F_OFFSET)),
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
        7 => Some(P_PITCH_DEC),
        _ => None,
    }
}

pub fn fx_encoder(row: usize, col: usize) -> Option<usize> {
    // Page 3: OUT (col0), delay (col1), reverb (col2), clock (col3), dark 5-7.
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

pub fn fx_fader(col: usize) -> Option<usize> {
    match col {
        0 => Some(P_OUT_MIX),
        1 => Some(P_DLY_MIX),
        2 => Some(P_RVB_MIX),
        // The wet-bus drive is continuous, so it belongs on a fader rather
        // than one of the discrete button slots; column 4 was otherwise dark.
        3 => Some(P_FX_DRV),
        7 => Some(P_MASTER),
        _ => None,
    }
}

/// Colour of a step-parameter group. `ParamGroup::Seq` and `Global` are not
/// on the drum surface's eight group buttons, so they get their own colours.
const SEQ_COLOUR: Rgb = Rgb::new(127, 127, 0); // yellow
const GLOBAL_COLOUR: Rgb = Rgb::new(127, 127, 127); // white
const PLAYHEAD_COLOUR: Rgb = Rgb::new(127, 127, 127); // white
const DIM: (u8, u8) = (1, 5);

fn group_colour(group: ParamGroup) -> Rgb {
    match group {
        ParamGroup::Seq => SEQ_COLOUR,
        ParamGroup::Global => GLOBAL_COLOUR,
        other => super::surface::group_colour(other),
    }
}

/// Brighten an LED with the playhead without losing the state colour it
/// carries, so the current step is lit on both button rows on every page.
fn with_playhead(rgb: Rgb, on_playhead: bool) -> Rgb {
    if !on_playhead {
        return rgb;
    }
    Rgb {
        r: (rgb.r + PLAYHEAD_COLOUR.r) / 2,
        g: (rgb.g + PLAYHEAD_COLOUR.g) / 2,
        b: (rgb.b + PLAYHEAD_COLOUR.b) / 2,
    }
}

/// What one input produced. At most one engine event leaves any input.
pub struct Outcome {
    event: Option<MidiEvent>,
    pub repaint: bool,
    /// Flat parameter index whose readout should be raised.
    pub touched: Option<usize>,
}

impl Outcome {
    const EMPTY: Outcome = Outcome {
        event: None,
        repaint: false,
        touched: None,
    };

    fn push(&mut self, ev: MidiEvent) {
        debug_assert!(self.event.is_none(), "one input produces at most one event");
        self.event = Some(ev);
    }
}

impl panel::Outcome<usize> for Outcome {
    fn for_each_event(&self, mut f: impl FnMut(MidiEvent)) {
        if let Some(ev) = self.event {
            f(ev);
        }
    }

    fn repaint(&self) -> bool {
        self.repaint
    }

    fn touched(&self) -> Option<usize> {
        self.touched
    }
}

/// The step-synth's UI state machine.
pub struct StepPanel {
    page: Page,
    shift: bool,
    playing: bool,
    playhead: usize,
    /// What one detent of a slow turn is worth, in 14-bit NRPN LSBs.
    detent_lsb: i32,
    /// Per encoder, the flat parameter a turn in progress is anchored to.
    anchor: [Option<usize>; ENCODERS],
    /// The driver's copy of every parameter's value, seeded from the engine.
    values: [f32; NUM_PARAMS],
}

impl StepPanel {
    /// Build a panel over the instrument's current parameter values.
    pub fn new(values: &[f32; NUM_PARAMS]) -> Self {
        StepPanel {
            page: Page::Sequencer,
            shift: false,
            playing: false,
            playhead: 0,
            detent_lsb: super::surface::DETENT_LSB,
            anchor: [None; ENCODERS],
            values: *values,
        }
    }

    /// The driver's shadow of one parameter's value.
    #[allow(dead_code)]
    pub fn value(&self, flat: usize) -> f32 {
        self.values[flat]
    }

    /// The current page.
    #[allow(dead_code)]
    pub fn page(&self) -> Page {
        self.page
    }

    /// Whether the transport is running, as far as the panel's Play toggle is
    /// concerned.
    #[allow(dead_code)]
    pub fn is_playing(&self) -> bool {
        self.playing
    }

    /// The step the playhead is on, as reported by the host loop.
    #[allow(dead_code)]
    pub fn playhead(&self) -> usize {
        self.playhead
    }

    fn set_detent_lsb(&mut self, lsbs: i32) {
        self.detent_lsb = lsbs.max(1);
    }

    // -- addressing --------------------------------------------------------

    /// The base (unshifted) encoder map for `page`.
    fn primary_encoder(page: Page, row: u8, col: u8) -> Option<usize> {
        let (row, col) = (row as usize, col as usize);
        match page {
            Page::Sequencer => sequencer_encoder(row, col),
            Page::Synth => synth_encoder(row, col),
            Page::Fx => fx_encoder(row, col),
        }
    }

    /// What Shift swaps into an encoder position, if anything.
    fn shift_encoder(page: Page, row: u8, col: u8) -> Option<usize> {
        if page == Page::Synth && row == 2 && (4..8).contains(&col) {
            Some(SHIFT_SYNTH_SHAPER[col as usize - 4])
        } else {
            None
        }
    }

    fn encoder_flat(&self, row: u8, col: u8) -> Option<usize> {
        let primary = Self::primary_encoder(self.page, row, col);
        if self.shift {
            Self::shift_encoder(self.page, row, col).or(primary)
        } else {
            primary
        }
    }

    fn fader_flat(&self, col: u8) -> Option<usize> {
        let col = col as usize;
        match self.page {
            Page::Sequencer => (col < STEPS).then(|| step_param(col, F_VEL)),
            Page::Synth => synth_fader(col),
            Page::Fx => fx_fader(col),
        }
    }

    /// The discrete parameter a button edits on the current page, if any.
    ///
    /// On the sequencer page the two button rows are step enable and solo;
    /// everywhere else the upper row cycles page-specific discrete settings,
    /// and Shift turns the lower row into ratchet selection on every page.
    fn button_flat(&self, button: Button) -> Option<usize> {
        match (self.page, button) {
            (Page::Sequencer, Button::Track(c)) if (c as usize) < STEPS => {
                Some(step_param(c as usize, F_ENABLE))
            }
            (Page::Sequencer, Button::Group(c)) if (c as usize) < STEPS => {
                let field = if self.shift { F_RATCHET } else { F_SOLO };
                Some(step_param(c as usize, field))
            }
            (Page::Synth, Button::Track(c)) => SYNTH_BUTTONS.get(c as usize).copied(),
            (Page::Fx, Button::Track(c)) => FX_BUTTONS.get(c as usize).copied(),
            (_, Button::Group(c)) if self.shift && (c as usize) < STEPS => {
                Some(step_param(c as usize, F_RATCHET))
            }
            _ => None,
        }
    }

    // -- input -------------------------------------------------------------

    pub fn handle(&mut self, input: Input, _now_ms: u32) -> Outcome {
        match input {
            Input::Encoder { row, column, delta } => self.on_encoder(row, column, delta),
            Input::Fader { column, value } => self.on_fader(column, value),
            Input::Button { button, down } => self.on_button(button, down),
            Input::Shift(down) => {
                self.shift = down;
                Outcome {
                    repaint: true,
                    ..Outcome::EMPTY
                }
            }
            Input::EncoderTouch {
                row,
                column,
                touched,
            } => {
                let slot = encoder_slot(row, column);
                self.anchor[slot] = if touched {
                    self.encoder_flat(row, column)
                } else {
                    None
                };
                // Touching a control raises its readout on a panel with no
                // printed labels, whether or not a turn follows.
                Outcome {
                    touched: if touched { self.anchor[slot] } else { None },
                    ..Outcome::EMPTY
                }
            }
            Input::FaderTouch { column, touched } => Outcome {
                touched: if touched {
                    self.fader_flat(column)
                } else {
                    None
                },
                ..Outcome::EMPTY
            },
            Input::Playhead(step) => {
                if step < STEPS && step != self.playhead {
                    self.playhead = step;
                    Outcome {
                        repaint: true,
                        ..Outcome::EMPTY
                    }
                } else {
                    Outcome::EMPTY
                }
            }
        }
    }

    fn on_encoder(&mut self, row: u8, column: u8, delta: i8) -> Outcome {
        let mut out = Outcome::EMPTY;
        if row as usize >= ROWS || column as usize >= COLUMNS {
            return out;
        }
        let slot = encoder_slot(row, column);
        let Some(flat) = self.anchor[slot].or_else(|| self.encoder_flat(row, column)) else {
            return out;
        };
        let step = step_lsbs(delta, self.detent_lsb);
        self.apply_step(flat, step);
        if let Some(ev) = self.nrpn_step(flat, step) {
            out.push(ev);
        }
        out.touched = Some(flat);
        out.repaint = true;
        out
    }

    fn on_fader(&mut self, column: u8, value: u8) -> Outcome {
        let mut out = Outcome::EMPTY;
        let Some(flat) = self.fader_flat(column) else {
            return out;
        };
        // 7 bits widened to 14 by replicating the MSB, as on the drum surface.
        let raw = ((value as u16) << 7) | value as u16;
        self.apply_absolute(flat, raw);
        if let Some(ev) = self.nrpn(flat, raw) {
            out.push(ev);
        }
        out.touched = Some(flat);
        out.repaint = true;
        out
    }

    fn on_button(&mut self, button: Button, down: bool) -> Outcome {
        let mut out = Outcome::EMPTY;
        if !down {
            return out;
        }
        match button {
            Button::PageUp | Button::TrackLeft => {
                let next = self.page.index().saturating_sub(1);
                self.page = Page::ALL[next];
                out.repaint = true;
            }
            Button::PageDown | Button::TrackRight => {
                let next = (self.page.index() + 1).min(Page::ALL.len() - 1);
                self.page = Page::ALL[next];
                out.repaint = true;
            }
            Button::Play => {
                self.playing = !self.playing;
                out.push(if self.playing {
                    MidiEvent::Start
                } else {
                    MidiEvent::Stop
                });
                out.repaint = true;
            }
            Button::Record => {
                // Reserved for parameter locks.
            }
            Button::Track(_) | Button::Group(_) => {
                let Some(flat) = self.button_flat(button) else {
                    return out;
                };
                let count = PARAMS[flat].option_count().unwrap_or(2).max(2);
                let option = (self.option(flat, count) + 1) % count;
                let raw = option_to_raw(option, count);
                self.apply_absolute(flat, raw);
                if let Some(ev) = self.nrpn(flat, raw) {
                    out.push(ev);
                }
                out.touched = Some(flat);
                out.repaint = true;
            }
        }
        out
    }

    // -- the shadow --------------------------------------------------------

    fn option(&self, flat: usize, count: u8) -> u8 {
        let steps = (count - 1) as f32;
        ((self.values[flat] * steps) + 0.5) as u8
    }

    /// Mirror an absolute NRPN write into the shadow — `nrpn_value`'s arithmetic.
    fn apply_absolute(&mut self, flat: usize, raw: u16) {
        self.values[flat] = nrpn_value(&PARAMS[flat], raw);
    }

    /// Mirror a relative NRPN step into the shadow — `step_from`'s arithmetic.
    fn apply_step(&mut self, flat: usize, step: i16) {
        let info = &PARAMS[flat];
        let current = self.values[flat];
        self.values[flat] = match info.option_count() {
            Some(count) => {
                let steps = (count - 1) as i32;
                let k = (current * steps as f32 + 0.5) as i32 + step.signum() as i32;
                k.clamp(0, steps) as f32 / steps as f32
            }
            None => {
                let raw = (current * NRPN_MAX as f32 + 0.5) as i32 + step as i32;
                raw.clamp(0, NRPN_MAX as i32) as f32 / NRPN_MAX as f32
            }
        };
    }

    /// The NRPN address of a mapped flat index, straight from the engine's
    /// table rather than a second count that could drift from it.
    fn id(flat: usize) -> Option<ParamId> {
        address_of(flat)
    }

    fn nrpn(&self, flat: usize, raw: u16) -> Option<MidiEvent> {
        let id = Self::id(flat)?;
        Some(MidiEvent::Nrpn {
            channel: 0,
            group: id.group as u8,
            index: id.index,
            value: raw,
        })
    }

    fn nrpn_step(&self, flat: usize, step: i16) -> Option<MidiEvent> {
        let id = Self::id(flat)?;
        Some(MidiEvent::NrpnStep {
            channel: 0,
            group: id.group as u8,
            index: id.index,
            step,
        })
    }

    // -- rendering ---------------------------------------------------------

    fn title(&self) -> Title {
        Title::Named {
            name: self.page.name(),
            page: self.page.index() as u8,
            pages: Page::ALL.len() as u8,
        }
    }

    fn encoder_names(&self) -> [Option<&'static str>; ENCODERS] {
        let mut out = [None; ENCODERS];
        for row in 0..ROWS as u8 {
            for column in 0..COLUMNS as u8 {
                if let Some(flat) = self.encoder_flat(row, column) {
                    out[encoder_slot(row, column)] = Some(PARAMS[flat].abbrev);
                }
            }
        }
        out
    }

    fn encoder_leds(&self) -> [Rgb; ENCODERS] {
        let mut out = [Rgb::DARK; ENCODERS];
        for row in 0..ROWS as u8 {
            for column in 0..COLUMNS as u8 {
                let primary = Self::primary_encoder(self.page, row, column);
                let shifted = Self::shift_encoder(self.page, row, column);
                let (flat, inactive) = if self.shift && self.page == Page::Synth {
                    (shifted.or(primary), shifted.is_none())
                } else {
                    (primary, false)
                };
                let Some(flat) = flat else { continue };
                let colour = group_colour(PARAMS[flat].group);
                out[encoder_slot(row, column)] = if inactive {
                    colour.scaled(DIM.0, DIM.1)
                } else {
                    colour
                };
            }
        }
        out
    }

    /// LED colour for a discrete button parameter: dark at option 0, full
    /// group colour at the top option, steps in between for multi-option
    /// settings such as ratchet count and delay division.
    fn button_led(&self, flat: Option<usize>) -> Rgb {
        let Some(flat) = flat else {
            return Rgb::DARK;
        };
        let colour = group_colour(PARAMS[flat].group);
        match PARAMS[flat].option_count() {
            Some(2) => {
                if self.option(flat, 2) == 0 {
                    Rgb::DARK
                } else {
                    colour
                }
            }
            Some(count) if count > 2 => {
                let option = self.option(flat, count) as u16;
                let steps = (count - 1) as u16;
                colour.scaled((steps + 4 * option) as u8, (5 * steps) as u8)
            }
            _ => colour,
        }
    }

    fn track_leds(&self) -> [Rgb; COLUMNS] {
        let mut out = [Rgb::DARK; COLUMNS];
        for (c, led) in out.iter_mut().enumerate() {
            let flat = self.button_flat(Button::Track(c as u8));
            *led = with_playhead(self.button_led(flat), c == self.playhead);
        }
        out
    }

    fn group_leds(&self) -> [Rgb; COLUMNS] {
        let mut out = [Rgb::DARK; COLUMNS];
        for (c, led) in out.iter_mut().enumerate() {
            let flat = self.button_flat(Button::Group(c as u8));
            *led = with_playhead(self.button_led(flat), c == self.playhead);
        }
        out
    }

    fn readout(&self, flat: usize) -> Option<Readout> {
        let info = PARAMS.get(flat)?;
        let v = self.values[flat];
        let reading = match info.kind {
            ParamKind::Discrete { count } if count > 1 => Reading::Discrete {
                option: self.option(flat, count),
                count,
            },
            ParamKind::Bipolar => Reading::Bipolar(v * 2.0 - 1.0),
            _ => Reading::Continuous(v),
        };
        Some(Readout {
            name: info.name,
            reading,
            machine_label: None,
        })
    }
}

impl panel::Panel for StepPanel {
    type Outcome = Outcome;
    type Addr = usize;

    fn handle(&mut self, input: Input, now_ms: u32) -> Self::Outcome {
        StepPanel::handle(self, input, now_ms)
    }

    fn set_detent_lsb(&mut self, lsbs: i32) {
        StepPanel::set_detent_lsb(self, lsbs)
    }

    fn encoder_addr(&self, row: u8, column: u8) -> Option<Self::Addr> {
        self.encoder_flat(row, column)
    }

    fn fader_addr(&self, column: u8) -> Option<Self::Addr> {
        self.fader_flat(column)
    }

    fn title(&self) -> Title {
        StepPanel::title(self)
    }

    fn encoder_names(&self) -> [Option<&'static str>; ENCODERS] {
        StepPanel::encoder_names(self)
    }

    fn encoder_leds(&self) -> [Rgb; ENCODERS] {
        StepPanel::encoder_leds(self)
    }

    fn track_leds(&self) -> [Rgb; COLUMNS] {
        StepPanel::track_leds(self)
    }

    fn group_leds(&self) -> [Rgb; COLUMNS] {
        StepPanel::group_leds(self)
    }

    fn readout(&self, addr: Self::Addr) -> Option<Readout> {
        StepPanel::readout(self, addr)
    }

    fn readout_control(&self, addr: Self::Addr) -> Option<super::wire::Control> {
        // The controller's temporary display targets are faders and
        // encoders only, so a button-driven parameter borrows the temporary
        // display of the fader in its own column.
        for column in 0..COLUMNS as u8 {
            if self.button_flat(Button::Track(column)) == Some(addr)
                || self.button_flat(Button::Group(column)) == Some(addr)
            {
                return Some(super::wire::Control::Fader { column });
            }
        }
        None
    }
}

/// Reading-order slot of an encoder.
fn encoder_slot(row: u8, column: u8) -> usize {
    row as usize * COLUMNS + column as usize
}

/// Inverse of `nrpn_value`: the raw 14-bit value that reads back as `option`.
fn option_to_raw(option: u8, count: u8) -> u16 {
    let steps = (count - 1) as u32;
    let raw = (option as u32 * NRPN_MAX as u32 + steps / 2) / steps;
    raw.min(NRPN_MAX as u32) as u16
}

/// `device_core::midi::nrpn_value`, mirrored so the shadow tracks the engine.
fn nrpn_value(info: &ParamInfo, raw: u16) -> f32 {
    match info.kind {
        ParamKind::Discrete { count } if count > 1 => {
            let steps = (count - 1) as u32;
            let k = (raw as u32 * steps + NRPN_MAX as u32 / 2) / NRPN_MAX as u32;
            k.min(steps) as f32 / steps as f32
        }
        _ => raw.min(NRPN_MAX) as f32 / NRPN_MAX as f32,
    }
}

/// The `Title` formatting used by the driver needs to know about `Named` too.
#[cfg(test)]
mod tests {
    use super::*;
    use panel::{Outcome as _, Panel};
    use step_synth_engine::StepSynth;

    fn panel() -> StepPanel {
        StepPanel::new(&default_params())
    }

    fn press(p: &mut StepPanel, button: Button) -> Outcome {
        p.handle(Input::Button { button, down: true }, 0)
    }

    fn step(p: &mut StepPanel, row: u8, col: u8, delta: i8) -> Outcome {
        p.handle(
            Input::Encoder {
                row,
                column: col,
                delta,
            },
            0,
        )
    }

    fn apply(out: &Outcome, engine: &mut StepSynth) {
        out.for_each_event(|ev| engine.handle_event(ev));
    }

    #[test]
    fn all_mapped_params_in_range_and_addressable() {
        let mut p = panel();
        for page in Page::ALL {
            p.page = page;
            for shift in [false, true] {
                p.shift = shift;
                for row in 0..ROWS as u8 {
                    for col in 0..COLUMNS as u8 {
                        if let Some(flat) = p.encoder_flat(row, col) {
                            assert!(flat < NUM_PARAMS);
                            assert!(
                                StepPanel::id(flat).is_some(),
                                "flat {flat} has no NRPN address"
                            );
                        }
                    }
                }
                for col in 0..COLUMNS as u8 {
                    if let Some(flat) = p.fader_flat(col) {
                        assert!(flat < NUM_PARAMS);
                        assert!(
                            StepPanel::id(flat).is_some(),
                            "flat {flat} has no NRPN address"
                        );
                    }
                }
                for c in 0..COLUMNS as u8 {
                    for button in [Button::Track(c), Button::Group(c)] {
                        if let Some(flat) = p.button_flat(button) {
                            assert!(flat < NUM_PARAMS);
                            assert!(StepPanel::id(flat).is_some());
                            assert!(PARAMS[flat].option_count().is_some());
                        }
                    }
                }
            }
        }
    }

    /// Every addressable row has a reachable control on some page/layer —
    /// the panel is a complete front panel, not a partial map.
    #[test]
    fn every_addressable_parameter_has_a_control() {
        let mut p = panel();
        let mut seen = [false; NUM_PARAMS];
        for page in Page::ALL {
            p.page = page;
            for shift in [false, true] {
                p.shift = shift;
                for row in 0..ROWS as u8 {
                    for col in 0..COLUMNS as u8 {
                        if let Some(flat) = p.encoder_flat(row, col) {
                            seen[flat] = true;
                        }
                    }
                }
                for col in 0..COLUMNS as u8 {
                    if let Some(flat) = p.fader_flat(col) {
                        seen[flat] = true;
                    }
                }
                for c in 0..COLUMNS as u8 {
                    for button in [Button::Track(c), Button::Group(c)] {
                        if let Some(flat) = p.button_flat(button) {
                            seen[flat] = true;
                        }
                    }
                }
            }
        }
        for (flat, found) in seen.iter().enumerate() {
            assert!(
                *found,
                "{} (flat {flat}) is unreachable from the panel",
                PARAMS[flat].name
            );
        }
    }

    #[test]
    fn sequencer_page_covers_all_steps() {
        for step in 0..STEPS {
            assert_eq!(sequencer_encoder(0, step), Some(step_param(step, F_PITCH)));
            assert_eq!(sequencer_encoder(1, step), Some(step_param(step, F_GATE)));
            assert_eq!(sequencer_encoder(2, step), Some(step_param(step, F_OFFSET)));
        }
    }

    #[test]
    fn pages_switch_with_both_button_pairs() {
        let mut p = panel();
        assert_eq!(p.page(), Page::Sequencer);
        for button in [Button::PageDown, Button::TrackRight] {
            press(&mut p, button);
            assert_eq!(p.page(), Page::Synth);
            press(&mut p, Button::PageUp);
            assert_eq!(p.page(), Page::Sequencer);
        }
        press(&mut p, Button::PageDown);
        press(&mut p, Button::PageDown);
        assert_eq!(p.page(), Page::Fx);
        press(&mut p, Button::PageDown);
        assert_eq!(p.page(), Page::Fx, "page clamps at the last page");
        for button in [Button::PageUp, Button::TrackLeft] {
            press(&mut p, button);
            assert_eq!(p.page(), Page::Synth);
            press(&mut p, Button::PageDown);
            assert_eq!(p.page(), Page::Fx);
        }
        press(&mut p, Button::PageUp);
        press(&mut p, Button::PageUp);
        assert_eq!(p.page(), Page::Sequencer);
        press(&mut p, Button::PageUp);
        assert_eq!(p.page(), Page::Sequencer, "page clamps at the first page");
    }

    /// The shadow tracks a real `StepSynth` through encoders, faders and
    /// button cycles, with no reverse channel from the engine.
    #[test]
    fn shadow_tracks_the_engine() {
        let mut p = panel();
        let mut engine = StepSynth::new();

        // Encoder turn on the sequencer page.
        let out = step(&mut p, 0, 3, 2);
        apply(&out, &mut engine);
        assert_eq!(
            p.value(step_param(3, F_PITCH)),
            engine.param(step_param(3, F_PITCH))
        );

        // Fader on the sequencer page.
        let out = p.handle(
            Input::Fader {
                column: 5,
                value: 96,
            },
            0,
        );
        apply(&out, &mut engine);
        assert_eq!(
            p.value(step_param(5, F_VEL)),
            engine.param(step_param(5, F_VEL))
        );

        // Enable toggle, solo toggle, and Shift+ratchet cycle.
        let out = press(&mut p, Button::Track(0));
        apply(&out, &mut engine);
        let out = press(&mut p, Button::Group(1));
        apply(&out, &mut engine);
        let _ = p.handle(Input::Shift(true), 0);
        let out = press(&mut p, Button::Group(2));
        apply(&out, &mut engine);
        let _ = p.handle(Input::Shift(false), 0);

        // Discrete button cycle on the FX page.
        press(&mut p, Button::PageDown);
        press(&mut p, Button::PageDown);
        for c in 0..6 {
            let out = press(&mut p, Button::Track(c));
            apply(&out, &mut engine);
        }
        // Continuous fader on the FX page.
        let out = p.handle(
            Input::Fader {
                column: 3,
                value: 64,
            },
            0,
        );
        apply(&out, &mut engine);

        // Shift + encoder on the Synth page, for the shaper rows.
        press(&mut p, Button::PageUp);
        let _ = p.handle(Input::Shift(true), 0);
        assert_eq!(p.encoder_addr(2, 4), Some(P_SHAPE_ALG));
        let out = step(&mut p, 2, 4, 1);
        apply(&out, &mut engine);
        let _ = p.handle(Input::Shift(false), 0);
        assert_eq!(p.encoder_addr(2, 4), Some(P_SLP_RATE));

        for (flat, info) in PARAMS.iter().enumerate() {
            assert_eq!(
                p.value(flat),
                engine.param(flat),
                "shadow disagreed on {} (flat {flat})",
                info.name
            );
        }
    }

    /// Drive every encoder, fader and button on all three pages and both
    /// shift layers, and check the shadow never drifts from the engine.
    #[test]
    fn shadow_stays_in_lockstep_across_all_pages() {
        let mut p = panel();
        let mut engine = StepSynth::new();
        for page in Page::ALL {
            p.page = page;
            for shift in [false, true] {
                let _ = p.handle(Input::Shift(shift), 0);
                for row in 0..ROWS as u8 {
                    for col in 0..COLUMNS as u8 {
                        for delta in [-4i8, 4] {
                            let out = step(&mut p, row, col, delta);
                            apply(&out, &mut engine);
                        }
                    }
                }
                for col in 0..COLUMNS as u8 {
                    for value in [0u8, 127] {
                        let out = p.handle(Input::Fader { column: col, value }, 0);
                        apply(&out, &mut engine);
                    }
                }
                for c in 0..COLUMNS as u8 {
                    for button in [Button::Track(c), Button::Group(c)] {
                        let out = press(&mut p, button);
                        apply(&out, &mut engine);
                    }
                }
                for (flat, info) in PARAMS.iter().enumerate() {
                    assert_eq!(
                        p.value(flat),
                        engine.param(flat),
                        "shadow drifted on {} (flat {flat}, {page:?}, shift {shift})",
                        info.name
                    );
                }
            }
        }
    }

    /// Touch raises the readout for any control, including faders, and
    /// anchors an encoder turn in progress.
    #[test]
    fn touch_raises_readout_and_anchors_encoder() {
        use super::super::surface::Reading;

        let mut p = panel();
        let out = p.handle(
            Input::FaderTouch {
                column: 2,
                touched: true,
            },
            0,
        );
        assert_eq!(out.touched(), Some(step_param(2, F_VEL)));
        assert_eq!(
            p.readout(step_param(2, F_VEL)).unwrap().reading,
            Reading::Continuous(0.8)
        );

        let out = p.handle(
            Input::EncoderTouch {
                row: 0,
                column: 0,
                touched: true,
            },
            0,
        );
        assert_eq!(out.touched(), Some(step_param(0, F_PITCH)));
        // Even if the page changes mid-turn, the anchored encoder keeps its
        // original target until released.
        press(&mut p, Button::PageDown);
        let out = step(&mut p, 0, 0, 1);
        assert_eq!(out.touched(), Some(step_param(0, F_PITCH)));
        let _ = p.handle(
            Input::EncoderTouch {
                row: 0,
                column: 0,
                touched: false,
            },
            0,
        );
        let out = step(&mut p, 0, 0, 1);
        assert_eq!(out.touched(), Some(P_OSC1_FRQ));
    }

    #[test]
    fn play_toggles_transport() {
        let mut p = panel();
        let mut engine = StepSynth::new();
        let out = press(&mut p, Button::Play);
        let mut events = Vec::new();
        out.for_each_event(|ev| events.push(ev));
        assert_eq!(events, vec![MidiEvent::Start]);
        apply(&out, &mut engine);
        assert!(engine.sequencer().running());
        let out = press(&mut p, Button::Play);
        let mut events = Vec::new();
        out.for_each_event(|ev| events.push(ev));
        assert_eq!(events, vec![MidiEvent::Stop]);
        apply(&out, &mut engine);
        assert!(!engine.sequencer().running());
    }

    #[test]
    fn shift_turns_lower_buttons_into_ratchet_cycle() {
        let mut p = panel();
        let _ = p.handle(Input::Shift(true), 0);
        let flat = step_param(4, F_RATCHET);
        // Factory ratchet is 1 of 8; each press cycles to the next count.
        let mut engine = StepSynth::new();
        for count in 2..=8 {
            let out = press(&mut p, Button::Group(4));
            apply(&out, &mut engine);
            assert_eq!(p.value(flat), (count - 1) as f32 / 7.0);
        }
        let out = press(&mut p, Button::Group(4));
        apply(&out, &mut engine);
        assert_eq!(p.value(flat), 0.0, "ratchet wraps back to 1");
    }

    /// The driver asks for all of a panel's LED arrays on every repaint, so
    /// a shift or a page change can reach discrete LED scaling on any page.
    #[test]
    fn painting_leds_never_overflows_across_pages_and_shift() {
        let mut p = panel();
        for page in Page::ALL {
            p.page = page;
            for shift in [false, true] {
                p.shift = shift;
                for step in [0, 7] {
                    p.playhead = step;
                    let _ = p.encoder_names();
                    let _ = p.title();
                    for led in p.encoder_leds() {
                        assert!(led.r <= 127 && led.g <= 127 && led.b <= 127);
                    }
                    for row in [p.track_leds(), p.group_leds()] {
                        for led in row {
                            assert!(led.r <= 127 && led.g <= 127 && led.b <= 127);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn playhead_lights_both_button_rows() {
        let mut p = panel();
        let out = p.handle(Input::Playhead(3), 0);
        assert!(out.repaint);
        // Default patch: every step enabled, none soloed, so the upper row
        // is full SEQ yellow and the lower row is dark.
        assert_eq!(p.track_leds()[2], SEQ_COLOUR);
        assert_eq!(p.group_leds()[2], Rgb::DARK);
        for row in [p.track_leds(), p.group_leds()] {
            assert_ne!(row[3], Rgb::DARK, "playhead step must be lit");
            assert_ne!(row[3], SEQ_COLOUR, "playhead must stand out from the state");
        }
    }

    /// Every control's parameter can be shown in a per-control readout —
    /// including the button-only settings, which borrow their column's fader
    /// display target because the controller has none for buttons.
    #[test]
    fn every_mapped_parameter_has_a_readout_target() {
        use super::panel::Panel;

        let mut p = panel();
        for page in Page::ALL {
            p.page = page;
            for shift in [false, true] {
                p.shift = shift;
                for row in 0..ROWS as u8 {
                    for col in 0..COLUMNS as u8 {
                        if let Some(flat) = p.encoder_addr(row, col) {
                            assert!(p.control_for(flat).is_some());
                            assert!(p.readout(flat).is_some());
                        }
                    }
                }
                for col in 0..COLUMNS as u8 {
                    if let Some(flat) = p.fader_addr(col) {
                        assert!(p.control_for(flat).is_some());
                        assert!(p.readout(flat).is_some());
                    }
                }
                for c in 0..COLUMNS as u8 {
                    for button in [Button::Track(c), Button::Group(c)] {
                        if let Some(flat) = p.button_flat(button) {
                            assert!(
                                p.control_for(flat).is_some() || p.readout_control(flat).is_some(),
                                "{} ({page:?}, shift {shift}) has no display target",
                                PARAMS[flat].name
                            );
                            assert!(p.readout(flat).is_some());
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn titles_and_names_fit_the_display() {
        use super::super::driver::format_title;
        use super::super::wire::MAX_TEXT;

        let mut p = panel();
        for page in Page::ALL {
            p.page = page;
            let title = format_title(p.title(), 2);
            assert!(title.len() <= MAX_TEXT, "{title}");
            for name in p.encoder_names().iter().flatten() {
                assert!(name.len() <= MAX_TEXT, "{name}");
            }
        }
    }
}

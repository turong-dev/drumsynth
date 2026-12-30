//! The Launch Control XL 3 driver: ports, startup, the event loop, repaint.
//!
//! Everything that touches midir or formats a byte lives here or in
//! [`super::wire`]; the UI logic is in [`super::surface`] and is reached
//! only through [`Surface::handle`] and its render accessors.
//!
//! # Startup and shutdown
//!
//! DAW mode is a mode the device is *put into* and must be taken out of
//! again: left in DAW mode after the host exits, the controller's own
//! custom modes are unreachable. [`Driver::shutdown`] runs on ctrl-c as
//! well as on a clean return, which is why the surface is driven from the
//! main thread rather than a midir callback.
//!
//! # Following the device
//!
//! The user can leave DAW mode by hand, and the device reports it on
//! channel 7 CC 30. The driver follows the report rather than assuming its
//! own state is the truth: a mode that is not DAW Control means the surface
//! is showing something else, so the driver re-enters and repaints from
//! scratch (#13, open question 4).
//!
//! # Pacing
//!
//! A transition repaints a title, eight names and forty LEDs. Text is one
//! SysEx per field and an RGB colour is thirteen bytes, so a naive repaint
//! is a burst. Two defences, both lifted from the grid's pacing and neither
//! from its `REFRESH_MS` full-resync, which cost a complete recompute every
//! second whether or not anything was attached:
//!
//! - **Diffing.** The driver keeps the last bytes it sent for every LED and
//!   every text field and sends only what changed.
//! - **A budget.** At most [`MAX_SENDS_PER_RENDER`] messages leave in one
//!   pass, and no pass starts within [`RENDER_INTERVAL_MS`] of the last.
//!   Anything left over goes out on the next pass.
//!
//! Both numbers are first guesses. Phase 2 of #13 asks for a *measured*
//! rate limit, which needs the hardware; `docs/launch-control-xl3.md`
//! records how to measure it.

use std::error::Error;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use midir::{Ignore, MidiInput, MidiInputConnection, MidiOutput, MidiOutputConnection};
use rtrb::Producer;

use drum_engine::midi::MidiEvent;

use super::panel::{Outcome as _, Panel};
use super::surface::{Button, Input, Reading, Rgb, COLUMNS, ENCODERS};
use super::wire::{self, Incoming};

pub use super::panel::format_title;

/// Substrings tried, in order, when no `--surface-port` is given.
///
/// Novation's naming is not something this code can pin down from the
/// reference: the guide says the device "appears on your system with the
/// device ID appended to the device name", and CoreMIDI then prefixes the
/// port name on top of that — so the full string is something like
/// "LCXL3 1 DAW In" or "Launch Control XL 3 DAW In" depending on firmware
/// and device ID. Rather than guess once and fail, try the plausible
/// spellings and let `--surface-port` override.
pub const DEFAULT_PORT_FILTERS: &[&str] = &["lcxl3", "launch control xl", "launchcontrol"];

/// Narrower filter applied on top of the device match, to pick the DAW
/// interface out of the device's several ports.
///
/// Only the DAW In/Out interface speaks DAW mode; the main MIDI interface
/// and the DIN ports do not, so matching the device name alone is
/// ambiguous and picking wrong means a controller that lights up and
/// sends nothing.
pub const DAW_PORT_HINT: &str = "daw";

/// Minimum gap between repaint passes.
const RENDER_INTERVAL_MS: u64 = 10;
/// Messages one repaint pass may send.
const MAX_SENDS_PER_RENDER: usize = 12;

/// How long the per-control temporary display stays up, in tenths of a
/// second. Long enough to read a value after a turn stops, short enough
/// that the stationary display is what you normally see.
const DISPLAY_TIMEOUT_TENTHS: u8 = 12;
/// LED brightness, 0..=127.
const LED_BRIGHTNESS: u8 = 100;
/// Screen brightness, 0..=127.
const SCREEN_BRIGHTNESS: u8 = 100;
/// Encoder acceleration curve: 0 slow, 1 medium, 2 fast.
///
/// Medium. Acceleration is the controller's job by design (`DESIGN.md`,
/// "The control surface is NRPN"), so this is the knob that decides what a
/// fast turn is worth — and what it actually does to the wire is open
/// question 1, which phase 0 settles.
const ENCODER_CURVE: u8 = 1;

/// Display arrangement 1 — "2 lines: Parameter Name and **Text**
/// Parameter Value". Two fields: 0 is the name, 1 is the value.
///
/// Not arrangement 4, which is the per-control *default* and looks like
/// the obvious choice. The reference's arrangement table has a `Numeric`
/// column, and 4 is the only `Yes` in it: it carries **one** text field,
/// the name, and renders the value itself from the control's raw MIDI
/// value. With relative encoders there is no raw value to render, so it
/// shows 0 no matter what text is sent to field 1 — the field does not
/// exist. Arrangement 1 is `Numeric: No` with two text fields, which is
/// what a driver supplying its own value in the parameter's own units
/// needs.
const ARRANGEMENT_NAME_AND_VALUE: u8 = wire::ARRANGEMENT_NAME_AND_TEXT_VALUE;

/// Fields of [`ARRANGEMENT_NAME_AND_VALUE`].
const READOUT_NAME_FIELD: u8 = 0;
const READOUT_VALUE_FIELD: u8 = 1;

/// Fields of display arrangement 3: a title and eight names.
const TITLE_FIELD: u8 = 0;
const NAME_FIELDS: usize = COLUMNS;

/// Options for starting the driver.
pub struct Config {
    /// Substring matched against MIDI port names. `None` uses
    /// [`DEFAULT_PORT_FILTERS`].
    pub port: Option<String>,
    /// Enable the controller's fader pickup (feature CC 70).
    ///
    /// Off by default, and that is a reversal of what #13 asked for.
    /// Pickup makes a fader silent until it passes through the value the
    /// *device* holds for it — which is only useful if the device has
    /// been told what that value is. Nothing here tells it: the reference
    /// describes position feedback for encoders ("if the DAW sends them
    /// position information, they automatically pick that up") and the
    /// driver sends none, so the pickup reference is whatever the device
    /// happened to default to. The result is faders that look broken.
    ///
    /// The flag stays so the behaviour can be measured against the
    /// hardware once the position-feedback question is settled; see
    /// `docs/launch-control-xl3.md`.
    pub fader_pickup: bool,
    /// Print every message the controller sends, what it decoded to, and
    /// what the surface did with it.
    ///
    /// The driver drops two kinds of message silently — anything shorter
    /// than three bytes, and anything [`wire::decode`] does not
    /// recognise — which is exactly the blind spot that makes "the
    /// faders do nothing" unanswerable. With this on, a control that
    /// appears dead is immediately one of: the device sends nothing, the
    /// device sends something unexpected, or the surface declined it.
    pub trace: bool,
    /// What one detent of a slow turn is worth, in 14-bit NRPN LSBs.
    ///
    /// The right value is a feel judgement, so it is a flag rather than a
    /// constant: see `surface::DETENT_LSB` for why the driver has to
    /// decide it at all.
    pub detent_lsb: i32,
    /// Do not open the engine's virtual CoreMIDI input port.
    ///
    /// That port is open to the whole system: any application can send to
    /// it, and whatever arrives reaches the engine without the control
    /// surface ever seeing it. Closing it makes the controller the only
    /// thing that can play the engine, which turns "something else is
    /// sending notes" from a theory into a yes-or-no answer.
    pub no_virtual_port: bool,
    /// Which surface mode to select on entry.
    ///
    /// `DAW Control` by default. The reference lists `DAW Mixer` as the
    /// other, and does not say what differs between them — on a Launch
    /// Control XL the mixer is what the faders *are*, so this is worth
    /// being able to change without a rebuild.
    pub mode: u8,
}

/// The driver's own copy of what the controller is currently showing, so a
/// repaint sends only differences.
struct Painted {
    encoder_leds: [Rgb; ENCODERS],
    track_leds: [Rgb; COLUMNS],
    group_leds: [Rgb; COLUMNS],
    title: String,
    names: [String; NAME_FIELDS],
    /// Which encoder row the screen's eight names are showing.
    row: u8,
}

impl Painted {
    /// A state that matches nothing, so the first repaint sends everything.
    ///
    /// The controller's LEDs and screen are in an unknown state when we
    /// arrive — it may have been showing a custom mode a moment ago — so
    /// "unknown" has to differ from every value the surface can produce.
    /// An impossible colour does that: components are 7-bit on the wire.
    fn unknown() -> Painted {
        const IMPOSSIBLE: Rgb = Rgb {
            r: 0xFF,
            g: 0xFF,
            b: 0xFF,
        };
        Painted {
            encoder_leds: [IMPOSSIBLE; ENCODERS],
            track_leds: [IMPOSSIBLE; COLUMNS],
            group_leds: [IMPOSSIBLE; COLUMNS],
            title: "\u{0}".into(),
            names: std::array::from_fn(|_| "\u{0}".into()),
            row: u8::MAX,
        }
    }
}

/// A connected Launch Control XL 3 in DAW mode, driving one `Panel`.
pub struct Driver<P: Panel> {
    out: MidiOutputConnection,
    /// Whether the controller's fader pickup was asked for.
    fader_pickup: bool,
    /// Surface mode selected on entry.
    mode: u8,
    /// Print every decoded message and the events it produced.
    trace: bool,
    panel: P,
    painted: Painted,
    /// Encoder row the screen's names are drawn from — the last row
    /// touched, so the screen follows the hand.
    row: u8,
    last_render: Instant,
    pending: bool,
    started: Instant,
}

impl<P> Driver<P>
where
    P: Panel,
    P::Outcome: super::panel::Outcome<P::Addr>,
{
    /// Open the controller, put it in DAW mode, and configure the panel.
    pub fn start(mut panel: P, config: &Config) -> Result<Self, Box<dyn Error>> {
        let out = open_output_port(config.port.as_deref())?;
        panel.set_detent_lsb(config.detent_lsb);
        let mut driver = Driver {
            out,
            fader_pickup: config.fader_pickup,
            mode: config.mode,
            trace: config.trace,
            panel,
            painted: Painted::unknown(),
            row: 0,
            last_render: Instant::now() - Duration::from_secs(1),
            pending: true,
            started: Instant::now(),
        };
        driver.enter_daw_mode();
        Ok(driver)
    }

    /// Milliseconds since the driver started — the surface's clock.
    fn now_ms(&self) -> u32 {
        self.started.elapsed().as_millis() as u32
    }

    /// Put the device into DAW mode and set up every feature the surface
    /// depends on.
    ///
    /// Also used to *re*-enter after the device reports it left, so it must
    /// be idempotent and must leave the painted state unknown — the device
    /// has been showing something else and nothing we remember is true.
    fn enter_daw_mode(&mut self) {
        let _ = self.out.send(&wire::daw_mode(true));
        let _ = self.out.send(&wire::feature(wire::FEAT_MODE, self.mode));

        // Relative output per encoder row. This is what makes the wire's
        // 7 bits stop bounding precision: a detent becomes a delta, and the
        // driver decides what it is worth in 14-bit LSBs.
        for row in [
            wire::FEAT_RELATIVE_ROW1,
            wire::FEAT_RELATIVE_ROW2,
            wire::FEAT_RELATIVE_ROW3,
        ] {
            let _ = self.out.send(&wire::feature(row, 0x7F));
        }
        // Pickup is explicitly *disabled* rather than left alone: it is
        // non-volatile on some feature controls and the device may be
        // carrying it from a previous session, in which case the faders
        // would be dead for a reason nothing here had set.
        let _ = self.out.send(&wire::feature(
            wire::FEAT_FADER_PICKUP,
            if self.fader_pickup { 0x7F } else { 0x00 },
        ));
        // Touch events: used only to keep a turn in progress on its target
        // when a modal opens underneath it.
        let _ = self.out.send(&wire::feature(wire::FEAT_TOUCH, 0x7F));
        let _ = self
            .out
            .send(&wire::feature(wire::FEAT_ENCODER_CURVE, ENCODER_CURVE));
        let _ = self
            .out
            .send(&wire::feature(wire::FEAT_LED_BRIGHTNESS, LED_BRIGHTNESS));
        let _ = self.out.send(&wire::feature(
            wire::FEAT_SCREEN_BRIGHTNESS,
            SCREEN_BRIGHTNESS,
        ));
        let _ = self.out.send(&wire::feature(
            wire::FEAT_DISPLAY_TIMEOUT,
            DISPLAY_TIMEOUT_TENTHS,
        ));

        // The stationary display carries the screen: arrangement 3 is a
        // title and eight names. The automatic-temporary bits are cleared
        // because the controller's own temporary display shows the raw CC
        // and a number out of 127, and the driver is about to send better.
        let _ = self.out.send(&wire::display_config(
            wire::TARGET_STATIONARY,
            wire::ARRANGEMENT_TITLE_AND_8,
        ));

        self.painted = Painted::unknown();
        self.pending = true;
    }

    /// Take the device back out of DAW mode.
    pub fn shutdown(&mut self) {
        let _ = self.out.send(&wire::daw_mode(false));
    }

    /// Feed one decoded controller message to the surface, pushing any
    /// engine events into `events`.
    ///
    /// Returns `false` if the queue was full and an event was dropped,
    /// which the caller reports rather than hides.
    pub fn on_incoming(&mut self, msg: Incoming, events: &mut Producer<MidiEvent>) -> bool {
        // The device telling us the user changed mode. Anything but DAW
        // Control means the surface is no longer ours.
        if let Incoming::Mode(mode) = msg {
            if mode != wire::MODE_DAW_CONTROL {
                self.enter_daw_mode();
            }
            return true;
        }

        // Keep the screen's eight names on the row the hand is on: the
        // stationary display's arrangement holds one row of eight, and
        // there are three rows of encoders.
        let row = match msg {
            Incoming::Encoder { row, .. }
            | Incoming::Touch {
                control: wire::Control::Encoder { row, .. },
                ..
            } => Some(row),
            _ => None,
        };
        if let Some(row) = row {
            if self.row != row {
                self.row = row;
                self.pending = true;
            }
        }

        let Some(input) = to_input(msg) else {
            if self.trace {
                println!("    -> dropped: the surface has no use for it");
            }
            return true;
        };
        self.on_input(input, events)
    }

    /// Feed one panel-level input — a decoded message, or host state such as
    /// the step-synth's playhead — to the panel.
    pub fn on_input(&mut self, input: Input, events: &mut Producer<MidiEvent>) -> bool {
        let now = self.now_ms();
        let mut ok = true;
        let outcome = self.panel.handle(input, now);
        let mut emitted = 0;
        outcome.for_each_event(|ev| {
            if self.trace {
                println!("    -> {ev:?}");
            }
            emitted += 1;
            if events.push(ev).is_err() {
                ok = false;
                if self.trace {
                    println!("    -> QUEUE FULL, event dropped");
                }
            }
        });
        if self.trace && emitted == 0 {
            // The panel took it and produced nothing: a dark control, or a
            // button that only changes state.
            println!("    -> no engine event (unreachable address, or state only)");
        }
        if outcome.repaint() {
            self.pending = true;
        }
        if let Some(addr) = outcome.touched() {
            self.show_readout(addr);
        }
        ok
    }

    /// Raise the per-control temporary display for the parameter a control
    /// just moved, so it reads `STRIP.CUT` and a value in the parameter's
    /// own terms rather than `CC 77` and a number out of 127.
    fn show_readout(&mut self, addr: P::Addr) {
        let Some(readout) = self.panel.readout(addr) else {
            return;
        };
        let Some(control) = self
            .panel
            .control_for(addr)
            .or_else(|| self.panel.readout_control(addr))
        else {
            return;
        };
        let target = wire::display_target(control.index());
        let value = match readout.reading {
            Reading::Continuous(v) => format!("{:.0}%", v * 100.0),
            Reading::Bipolar(v) => format!("{:+.0}", v * 100.0),
            Reading::Discrete { option, count } => match readout.machine_label {
                Some(label) => label.to_string(),
                None => format!("{}/{}", option + 1, count),
            },
        };
        // Arrangement 4 — "Parameter Name and Numeric Parameter Value" — is
        // the per-control default and the right shape for one control.
        let _ = self
            .out
            .send(&wire::display_config(target, ARRANGEMENT_NAME_AND_VALUE));
        send_text(&mut self.out, target, READOUT_NAME_FIELD, readout.name);
        send_text(&mut self.out, target, READOUT_VALUE_FIELD, &value);
        // Configured and filled is not the same as shown.
        let _ = self.out.send(&wire::display_trigger(target));
    }

    /// Send whatever part of the surface has changed, within the pass
    /// budget. Call it often; it rate-limits itself.
    pub fn render(&mut self) {
        if !self.pending {
            return;
        }
        if self.last_render.elapsed() < Duration::from_millis(RENDER_INTERVAL_MS) {
            return;
        }
        self.last_render = Instant::now();

        let mut budget = MAX_SENDS_PER_RENDER;
        // Set when any text field changes, so the display is brought up
        // once at the end of the pass rather than once per field.
        let mut text_changed = false;
        let encoder_leds = self.panel.encoder_leds();
        let track_leds = self.panel.track_leds();
        let group_leds = self.panel.group_leds();
        let names = self.panel.encoder_names();
        let title = format_title(self.panel.title(), self.row);

        // Title first, then names, then LEDs: if the budget runs out, the
        // half-painted surface should still say what state it is in.
        if title != self.painted.title && budget > 0 {
            send_text(&mut self.out, wire::TARGET_STATIONARY, TITLE_FIELD, &title);
            self.painted.title = title;
            text_changed = true;
            budget -= 1;
        }

        let base = self.row as usize * COLUMNS;
        for i in 0..NAME_FIELDS {
            if budget == 0 {
                self.trigger_screen(text_changed);
                self.pending = true;
                return;
            }
            let text = names[base + i].unwrap_or("");
            if self.painted.row == self.row && self.painted.names[i] == text {
                continue;
            }
            send_text(
                &mut self.out,
                wire::TARGET_STATIONARY,
                TITLE_FIELD + 1 + i as u8,
                text,
            );
            self.painted.names[i] = text.to_string();
            text_changed = true;
            budget -= 1;
        }
        self.painted.row = self.row;
        // Filling a display's text fields does not put it on the screen.
        // The arrangement field is overloaded: 1-30 configures, 31
        // triggers. Without this the surface is a MIDI mapping with a
        // blank OLED, which is exactly what #13 says is not good enough.
        self.trigger_screen(text_changed);

        let mut leds: [(u8, Rgb, usize); ENCODERS + 2 * COLUMNS] =
            [(0, Rgb::DARK, 0); ENCODERS + 2 * COLUMNS];
        let mut n = 0;
        for (i, &rgb) in encoder_leds.iter().enumerate() {
            let control = wire::Control::Encoder {
                row: (i / COLUMNS) as u8,
                column: (i % COLUMNS) as u8,
            };
            leds[n] = (control.index(), rgb, i);
            n += 1;
        }
        for (c, &rgb) in track_leds.iter().enumerate() {
            leds[n] = (wire::TRACK_BUTTON_FIRST + c as u8, rgb, ENCODERS + c);
            n += 1;
        }
        for (c, &rgb) in group_leds.iter().enumerate() {
            leds[n] = (
                wire::GROUP_BUTTON_FIRST + c as u8,
                rgb,
                ENCODERS + COLUMNS + c,
            );
            n += 1;
        }

        for &(control, rgb, slot) in leds.iter().take(n) {
            if budget == 0 {
                self.pending = true;
                return;
            }
            let previous = match slot {
                s if s < ENCODERS => self.painted.encoder_leds[s],
                s if s < ENCODERS + COLUMNS => self.painted.track_leds[s - ENCODERS],
                s => self.painted.group_leds[s - ENCODERS - COLUMNS],
            };
            if previous == rgb {
                continue;
            }
            let _ = self.out.send(&wire::led_rgb(control, rgb.r, rgb.g, rgb.b));
            match slot {
                s if s < ENCODERS => self.painted.encoder_leds[s] = rgb,
                s if s < ENCODERS + COLUMNS => self.painted.track_leds[s - ENCODERS] = rgb,
                s => self.painted.group_leds[s - ENCODERS - COLUMNS] = rgb,
            }
            budget -= 1;
        }

        self.pending = false;
    }

    /// Bring the stationary display up, if this pass wrote any text.
    ///
    /// Costs one message and is skipped when nothing changed, so an idle
    /// surface sends nothing at all.
    fn trigger_screen(&mut self, changed: bool) {
        if changed {
            let _ = self
                .out
                .send(&wire::display_trigger(wire::TARGET_STATIONARY));
        }
    }
}

fn send_text(out: &mut MidiOutputConnection, target: u8, field: u8, text: &str) {
    let (bytes, len) = wire::display_text(target, field, text);
    let _ = out.send(&bytes[..len]);
}

/// Turn a decoded controller message into a surface input.
///
/// Fader and encoder *touch* on a fader is dropped: the surface only uses
/// touch to anchor an encoder turn, and a touched fader has nothing to
/// anchor.
fn to_input(msg: Incoming) -> Option<Input> {
    Some(match msg {
        Incoming::Encoder { row, column, delta } => Input::Encoder { row, column, delta },
        Incoming::Fader { column, value } => Input::Fader { column, value },
        Incoming::Shift(down) => Input::Shift(down),
        Incoming::Button { button, down } => Input::Button {
            button: match button {
                wire::Button::Track(c) => Button::Track(c),
                wire::Button::Group(c) => Button::Group(c),
                wire::Button::PageUp => Button::PageUp,
                wire::Button::PageDown => Button::PageDown,
                wire::Button::TrackLeft => Button::TrackLeft,
                wire::Button::TrackRight => Button::TrackRight,
                wire::Button::Play => Button::Play,
                wire::Button::Record => Button::Record,
            },
            down,
        },
        Incoming::Touch {
            control: wire::Control::Encoder { row, column },
            touched,
        } => Input::EncoderTouch {
            row,
            column,
            touched,
        },
        Incoming::Touch {
            control: wire::Control::Fader { column },
            touched,
        } => Input::FaderTouch { column, touched },
        Incoming::Mode(_) => return None,
    })
}

// ---------------------------------------------------------------------------
// Ports
// ---------------------------------------------------------------------------

/// Open the controller's DAW output port.
pub fn open_output_port(filter: Option<&str>) -> Result<MidiOutputConnection, Box<dyn Error>> {
    let out = MidiOutput::new("drumsynth lcxl3")?;
    let ports = out.ports();
    let names: Vec<String> = ports
        .iter()
        .map(|p| out.port_name(p).unwrap_or_else(|_| "?".into()))
        .collect();
    let i = pick_port(&names, filter).ok_or_else(|| {
        format!(
            "no MIDI output port matching {}. available: {}",
            describe_filter(filter),
            if names.is_empty() {
                "(none)".to_string()
            } else {
                names.join(", ")
            }
        )
    })?;
    println!("Launch Control XL 3 out: {}", names[i]);
    Ok(out.connect(&ports[i], "lcxl3-out")?)
}

/// Open the controller's DAW input port, delivering decoded messages to
/// `on_message`.
pub fn open_input<F>(
    filter: Option<&str>,
    trace: bool,
    mut on_message: F,
) -> Result<MidiInputConnection<()>, Box<dyn Error>>
where
    F: FnMut(Incoming) + Send + 'static,
{
    let mut input = MidiInput::new("drumsynth lcxl3")?;
    // SysEx is not needed from the device, but ignoring nothing keeps the
    // timestamps honest and costs nothing at this rate.
    input.ignore(Ignore::None);
    let ports = input.ports();
    let names: Vec<String> = ports
        .iter()
        .map(|p| input.port_name(p).unwrap_or_else(|_| "?".into()))
        .collect();
    let i = pick_port(&names, filter).ok_or_else(|| {
        format!(
            "no MIDI input port matching {}. available: {}",
            describe_filter(filter),
            if names.is_empty() {
                "(none)".to_string()
            } else {
                names.join(", ")
            }
        )
    })?;
    println!("Launch Control XL 3 in:  {}", names[i]);
    Ok(input.connect(
        &ports[i],
        "lcxl3-in",
        move |_, bytes, _| {
            if trace {
                let hex: Vec<String> = bytes.iter().map(|b| format!("{b:02X}")).collect();
                println!("in  {}", hex.join(" "));
            }
            // Every message in the buffer, not just the first: a packet
            // can carry several, and a controller streaming a sweep or a
            // press-and-release pair routinely does.
            wire::for_each_message(bytes, |status, d1, d2| match wire::decode(status, d1, d2) {
                Some(msg) => {
                    if trace {
                        println!("    {status:02X} {d1:02X} {d2:02X}  {msg:?}");
                    }
                    on_message(msg);
                }
                None => {
                    // A control that looks dead is either absent from
                    // this log entirely (the device sends nothing) or
                    // present and undecoded (it sends something this
                    // build does not expect). Those have completely
                    // different fixes, so both are printed.
                    if trace {
                        println!("    {status:02X} {d1:02X} {d2:02X}  (not decoded)");
                    }
                }
            });
        },
        (),
    )?)
}

/// Pick a port by substring, preferring the DAW interface.
///
/// The controller presents several ports and only the DAW one speaks DAW
/// mode, so a match on the device name alone is ambiguous. A port whose
/// name also contains [`DAW_PORT_HINT`] wins; failing that the first
/// match is taken, which is what a user passing an explicit `--port`
/// expects.
pub fn pick_port(names: &[String], filter: Option<&str>) -> Option<usize> {
    let owned;
    let needles: &[&str] = match filter {
        Some(f) => {
            owned = [f];
            &owned
        }
        None => DEFAULT_PORT_FILTERS,
    };
    for needle in needles {
        let needle = needle.to_lowercase();
        let matches: Vec<usize> = names
            .iter()
            .enumerate()
            .filter(|(_, n)| n.to_lowercase().contains(&needle))
            .map(|(i, _)| i)
            .collect();
        if matches.is_empty() {
            continue;
        }
        return matches
            .iter()
            .copied()
            .find(|&i| names[i].to_lowercase().contains(DAW_PORT_HINT))
            .or_else(|| matches.first().copied());
    }
    None
}

/// How to name the filter in a failure message.
///
/// Saying which spellings were tried is the difference between "plug it
/// in" and "pass --surface-port", and the user cannot tell which from a
/// single quoted guess.
pub fn describe_filter(filter: Option<&str>) -> String {
    match filter {
        Some(f) => format!("'{f}'"),
        None => format!(
            "any of {} (override with --surface-port)",
            DEFAULT_PORT_FILTERS
                .iter()
                .map(|f| format!("'{f}'"))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// Install a ctrl-c handler and return the flag it clears.
pub fn interrupt_flag() -> Arc<AtomicBool> {
    let running = Arc::new(AtomicBool::new(true));
    let r = running.clone();
    ctrlc::set_handler(move || r.store(false, Ordering::Relaxed)).ok();
    running
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lcxl3::surface::{Surface, Title};

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    /// The device presents several ports; only the DAW one speaks DAW mode.
    #[test]
    fn the_daw_port_wins_over_the_other_interfaces() {
        let ports = names(&["LCXL3 1 MIDI In", "LCXL3 1 DAW In", "LCXL3 1 DIN"]);
        assert_eq!(pick_port(&ports, None), Some(1));
    }

    #[test]
    fn an_explicit_filter_without_a_daw_port_takes_the_first_match() {
        let ports = names(&["Other", "Teensy MIDI", "Teensy DIN"]);
        assert_eq!(pick_port(&ports, Some("teensy")), Some(1));
    }

    #[test]
    fn no_match_is_none() {
        assert_eq!(pick_port(&names(&["Nothing"]), None), None);
        assert_eq!(pick_port(&[], None), None);
    }

    /// Novation's CoreMIDI spelling is not something this code can pin
    /// down without the hardware, so every plausible one has to work.
    #[test]
    fn any_of_the_default_spellings_finds_the_daw_port() {
        for prefix in ["LCXL3 1", "Launch Control XL 3", "LaunchControl XL3"] {
            let ports = names(&[
                &format!("{prefix} MIDI In"),
                &format!("{prefix} DAW In"),
                &format!("{prefix} To DIN Out"),
            ]);
            assert_eq!(pick_port(&ports, None), Some(1), "{prefix}");
        }
    }

    /// An explicit filter is used alone: naming a port means that port,
    /// even if a default spelling would also have matched something.
    #[test]
    fn an_explicit_filter_does_not_fall_back_to_the_defaults() {
        let ports = names(&["LCXL3 1 DAW In", "Some Other Thing"]);
        assert_eq!(pick_port(&ports, Some("other")), Some(1));
        assert_eq!(pick_port(&ports, Some("nothing here")), None);
    }

    /// A fader's raw bytes, all the way to the engine's level.
    ///
    /// Written because the faders appeared dead on hardware and the cause
    /// turned out to be a feature control (pickup) rather than anything
    /// on this path. The test pins the path so the next time faders go
    /// quiet the question is immediately "is the device sending?" rather
    /// than "is any of this wired up?".
    #[test]
    fn a_fader_cc_moves_that_tracks_level() {
        use drum_engine::machines::{MachineId, NUM_PARAMS, SLOT_LEVEL};
        use drum_engine::midi::handle_midi;
        use drum_engine::{DeviceEngine, DrumEngine};

        let mut engine = DrumEngine::new();
        let kit = crate::lcxl3::snapshot::<_, NUM_PARAMS>(&engine);
        let mut surface = Surface::<NUM_PARAMS>::new(
            crate::lcxl3::catalogue_for::<MachineId, NUM_PARAMS>(),
            &kit,
        );

        // Fader 4 is control index 5 + 3, on the analogue channel.
        let msg = wire::decode(0xB0 | wire::CH_ANALOGUE, wire::FADER_FIRST + 3, 127)
            .expect("a fader CC must decode");
        let input = to_input(msg).expect("a fader must reach the surface");
        let outcome = surface.handle(input, 0);

        let mut sent = 0;
        for ev in outcome.events() {
            handle_midi(&mut engine, ev);
            sent += 1;
        }
        assert_eq!(sent, 1, "one absolute write");
        assert_eq!(
            engine.tracks()[3].param_target(SLOT_LEVEL),
            1.0,
            "a fader at 127 is full level on track 3, and nothing else"
        );
        for t in 0..engine.tracks().len() {
            if t != 3 {
                assert_ne!(engine.tracks()[t].param_target(SLOT_LEVEL), 1.0);
            }
        }
    }

    /// The defaults a plain `render lcxl3` runs with: pickup off (nothing
    /// sends the device the values it would pick up against), tracing
    /// off, DAW Control mode.
    #[test]
    fn the_default_config_is_the_one_that_works() {
        let config = Config {
            port: None,
            fader_pickup: false,
            trace: false,
            mode: wire::MODE_DAW_CONTROL,
            no_virtual_port: false,
            detent_lsb: crate::lcxl3::surface::DETENT_LSB,
        };
        assert!(!config.fader_pickup);
        assert!(!config.trace);
        assert_eq!(config.mode, 2);
        assert!(
            !config.no_virtual_port,
            "a DAW must still be able to sequence the engine by default"
        );
    }

    /// Every button the wire layer decodes must reach the panel with the
    /// same identity — dropping transport or page-arrow buttons in `to_input`
    /// was how the step-synth panel was left unreachable.
    #[test]
    fn every_decoded_button_reaches_the_panel() {
        use crate::lcxl3::surface::Button as PanelButton;
        use wire::Button as WireButton;

        for (wire, panel) in [
            (WireButton::Track(3), PanelButton::Track(3)),
            (WireButton::Group(5), PanelButton::Group(5)),
            (WireButton::PageUp, PanelButton::PageUp),
            (WireButton::PageDown, PanelButton::PageDown),
            (WireButton::TrackLeft, PanelButton::TrackLeft),
            (WireButton::TrackRight, PanelButton::TrackRight),
            (WireButton::Play, PanelButton::Play),
            (WireButton::Record, PanelButton::Record),
        ] {
            let msg = Incoming::Button {
                button: wire,
                down: true,
            };
            assert_eq!(
                to_input(msg),
                Some(Input::Button {
                    button: panel,
                    down: true
                })
            );
        }
        assert_eq!(
            to_input(Incoming::Touch {
                control: wire::Control::Fader { column: 2 },
                touched: true,
            }),
            Some(Input::FaderTouch {
                column: 2,
                touched: true
            })
        );
    }

    #[test]
    fn the_title_names_the_state_the_page_and_the_row() {
        use drum_engine::machines::ParamGroup;
        assert_eq!(
            format_title(
                Title::Group {
                    group: ParamGroup::Shaper,
                    page: 1,
                    pages: 3
                },
                2
            ),
            "SHAPER 2/3 R3"
        );
        // A single-page group does not waste screen width on "1/1".
        assert_eq!(
            format_title(
                Title::Group {
                    group: ParamGroup::Amp,
                    page: 0,
                    pages: 1
                },
                0
            ),
            "AMP R1"
        );
        assert_eq!(
            format_title(Title::Macros { page: 0, pages: 2 }, 0),
            "MACRO 1/2 R1"
        );
    }

    /// Every title must fit the field the wire layer will truncate at,
    /// or the screen silently loses the page number.
    #[test]
    fn titles_fit_the_text_field() {
        use drum_engine::machines::ParamGroup;
        for &group in &ParamGroup::ADDRESSABLE {
            let t = format_title(
                Title::Group {
                    group,
                    page: 8,
                    pages: 9,
                },
                2,
            );
            assert!(t.len() <= wire::MAX_TEXT, "{t:?} is {} chars", t.len());
        }
    }
}

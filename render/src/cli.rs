use clap::{Parser, Subcommand, ValueEnum};
use drum_engine::machines::MachineId;

#[derive(Parser)]
#[command(name = "render", about = "Audition the drum engine without hardware")]
pub(crate) struct Cli {
    #[command(subcommand)]
    pub(crate) command: Command,
}

#[derive(Subcommand)]
pub(crate) enum Command {
    /// Render the demo pattern to a WAV file.
    Render {
        /// Output path.
        #[arg(short, long, default_value = "out.wav")]
        output: String,
        /// Tempo in BPM.
        #[arg(short, long, default_value_t = 130.0)]
        bpm: f32,
        /// Number of bars.
        #[arg(long, default_value_t = 2)]
        bars: usize,
    },
    /// Render the step-synth instrument's demo to a WAV file.
    ///
    /// Three passes over the voice — the factory patch, a held gate, and a
    /// patch with the modulators opened up — with a printed timeline. Until
    /// the sequencer exists this is how the instrument is auditioned.
    StepSynth {
        /// Output path.
        #[arg(short, long, default_value = "step-synth.wav")]
        output: String,
        /// `NAME=VALUE` override applied before the demo. Repeatable.
        #[arg(long = "param")]
        params: Vec<String>,
        /// Print the parameter table — flat index, `(group, index)` address,
        /// name and default — and exit without rendering.
        #[arg(long)]
        list: bool,
    },
    /// Render the mi-drum baseline to a WAV file.
    ///
    /// A fixed, deterministic pass over the mi-drum device, in two halves:
    /// one hit per catalogued Plaits machine on track 0, then a six-track
    /// pattern on the default kit with the strip fully exercised (filter on,
    /// drive, pan spread, sends). The second half is the point — Phase 14
    /// replaces the strip stages, and a baseline that left them at their
    /// defaults would not notice.
    ///
    /// This is the reference render for Phase 14.0's bit-identity gate. It
    /// takes no tuning arguments on purpose: a gate you can accidentally
    /// re-parameterise is not a gate.
    MiDrum {
        /// Output path.
        #[arg(short, long, default_value = "mi-drum.baseline.wav")]
        output: String,
        /// Force a strip waveshaper algorithm on every track (`SLOT_FILT_0`).
        ///
        /// `none` is `0.0` — the shipped default, and the only value the
        /// pinned baseline digest covers. The other names are inherited from
        /// the Phase 14 stage spike this selector replaced: they now pick
        /// positions on the shaper's algorithm axis (`lpg` → 0.25,
        /// `overdrive` → 0.5, `resonator` → 0.75), not MI stages. Anything
        /// but `none` changes the sound on purpose and will not match the
        /// baseline.
        #[arg(long, default_value = "none")]
        stage: String,
    },
    /// Render a gate open/close demo: every engine that sustains, one at a
    /// time, each with an explicit note-on, hold, note-off and release.
    ///
    /// This is the listenable version of the note-off work. `mi-drum` buries
    /// its sustain pass between the machine sweep and the carrier pass, two
    /// engines deep; this puts every gated engine in sequence with silence
    /// around it, so a gate that never closes is obvious by ear.
    ///
    /// The one-shot drum machines are in the list on purpose, as a control: a
    /// note-off must not shorten them.
    Gate {
        /// Output path.
        #[arg(short, long, default_value = "gate-demo.wav")]
        output: String,
    },
    /// Render the Warps drive sweep: one held note per drive setting, from the
    /// clean bypass to full destruction.
    ///
    /// This is the listenable version of `SHAPER_DRIVE_INFO`. Warps' own drive
    /// knob is `0.5·drive` blended towards `24·drive⁵`, so its top half covers
    /// 48× of gain and `drive = 0` is silence rather than clean — neither is
    /// visible in a number, and both are the difference between a kit that
    /// sounds like itself and one that does not.
    ///
    /// The stage answering it now is `Shaper`, not Warps. The per-setting
    /// labels on this sweep have been restated for it — see
    /// `render_warps_drive_demo`.
    Warps {
        /// Output path.
        #[arg(short, long, default_value = "warps-drive.wav")]
        output: String,
    },
    /// A/B the ADAA waveshaper against its own bypass.
    ///
    /// Three files. The kit comparison is the musical question — does the cheaper
    /// stage still colour the kit, and by how much. The alias test is the
    /// honest one: first-order ADAA *attenuates* aliasing rather than removing
    /// it, and drums hide aliasing well, so the stage is also put under a
    /// pitched sweep at full drive and full wet, which is where a cheap
    /// antialiasing scheme fails audibly if it is going to. The sine test is
    /// the stage on its own — no strip, no limiter, one partial in the source —
    /// with every algorithm at every drive and then both knobs swept
    /// continuously. See `shaper_probe::render_shaper_sine`.
    Shaper {
        /// Output path.
        #[arg(short, long, default_value = "shaper-ab.wav")]
        output: String,
    },
    /// Render a retrigger/choke stress test to a WAV file.
    ///
    /// Dense rolls on the kick, snare, and closed hat — triggered between
    /// blocks, so they land on the block grid (see `render_pattern`) — plus
    /// an open hat being choked over and over — the "lots of notes quickly"
    /// scenario that used to produce clicks at the tail cuts. Regression
    /// audition: render it, play it, and confirm the cut-off tails are faded
    /// instead of stepped.
    Stress {
        /// Output path.
        #[arg(short, long, default_value = "stress.wav")]
        output: String,
        /// Length in seconds.
        #[arg(short, long, default_value_t = 6.0)]
        seconds: f32,
    },
    /// Render one file per value of a swept param knob.
    ///
    /// `<machine>` is one of `bd-classic`, `sd-natural`, `hat-classic`.
    /// `<param>` is the param's name uppercased (`TUNE`, `SWEEP`, `DEC`, ...).
    ///
    /// Each step logs its integrated RMS in dBFS, so you can see how a knob
    /// changes loudness as well as sound — the Phase 10 tuning workflow.
    /// Add `--lufs` for K-weighted loudness (ITU-R BS.1770), which tracks
    /// perceived level where spectral knobs (filter) understate it.
    Sweep {
        /// Machine to sweep a knob of.
        #[arg(value_enum, default_value = "bd-classic")]
        machine: MachineArg,
        /// Param knob to sweep, by name (case-insensitive).
        #[arg(value_name = "param", default_value = "DEC")]
        param_name: String,
        /// Lowest value.
        #[arg(long, default_value_t = 0.0)]
        from: f32,
        /// Highest value.
        #[arg(long, default_value_t = 1.0)]
        to: f32,
        /// How many steps.
        #[arg(long, default_value_t = 8)]
        steps: usize,
        /// Directory for the output files.
        #[arg(short, long, default_value = "sweep")]
        output_dir: String,
        /// Also log K-weighted loudness (LUFS) per step.
        #[arg(long)]
        lufs: bool,
    },
    /// Sweep a param, measure each step, and derive its loudness trim.
    ///
    /// Prints a per-step table of RMS (dBFS) and the inverse gain that would
    /// flatten loudness across the travel, plus a paste-ready Rust `const`
    /// array you can drop into the machine's `set_params` to compensate.
    /// The reference is the step nearest the param's *default* value: the
    /// factory sound stays exactly as-is (gain 1.0), louder steps are
    /// attenuated safely, and quieter steps report a boost gain so you can
    /// see where compensation would push toward clipping.
    ///
    /// This is the automated half of "params are loudness-compensated along
    /// their travel": the tool derives the numbers, you paste them in.
    Trim {
        /// Machine to sweep a knob of.
        #[arg(value_enum)]
        machine: MachineArg,
        /// Param knob to trim, by name (case-insensitive).
        #[arg(value_name = "param")]
        param_name: String,
        /// Lowest value.
        #[arg(long, default_value_t = 0.0)]
        from: f32,
        /// Highest value.
        #[arg(long, default_value_t = 1.0)]
        to: f32,
        /// How many steps (must be >= 2).
        #[arg(long, default_value_t = 8)]
        steps: usize,
        /// Length of each rendered hit in seconds.
        #[arg(long, default_value_t = 2.0)]
        seconds: f32,
        /// Measure K-weighted loudness (LUFS) instead of plain RMS.
        #[arg(long)]
        lufs: bool,
    },
    /// Sweep every knob on every machine and check monotonicity.
    ///
    /// The design rule is "params are tuned paths, not renamed params — no
    /// dead zones, monotonic, loudness-compensated". This is the automated
    /// form of that: for each machine × voice knob it sweeps 0..1, measures
    /// the hit's integrated RMS and tail length at each step, and flags
    /// non-monotonic travel or dead zones. Exits non-zero if anything fails.
    ///
    /// Spatial/routing knobs (PAN, SEND.*, the MACH selector) are excluded —
    /// they are not loudness paths and mono-sum RMS would read them as dead
    /// zones.
    Verify {
        /// Steps per sweep (>= 2).
        #[arg(long, default_value_t = 9)]
        steps: usize,
        /// Only check these machines (repeatable, by name).
        #[arg(long, value_enum)]
        machines: Vec<MachineArg>,
        /// Print the per-step curve of one machine's knob and exit
        /// (e.g. `--dump rs TUNE`). The Phase 10 tuning view behind a
        /// failing verdict.
        #[arg(long, num_args = 2)]
        dump: Vec<String>,
    },
    /// Render a single one-shot of the given machine with custom params.
    Machine {
        /// Machine to render.
        #[arg(value_enum)]
        machine: MachineArg,
        /// Override params, in the form `TUNE=0.5 DEC=0.2 ...`.
        #[arg(long = "param", value_name = "NAME=VALUE", num_args = 1)]
        params: Vec<String>,
        /// Output WAV path.
        #[arg(short, long, default_value = "out.wav")]
        output: String,
        /// Length in seconds.
        #[arg(long, default_value_t = 2.0)]
        seconds: f32,
    },
    /// Render one hit per machine in the catalogue, in order.
    ///
    /// Each machine gets its own short segment, so you can audition the
    /// whole catalogue in one pass without clicking through individual files.
    Catalog {
        /// Output WAV path.
        #[arg(short, long, default_value = "out.wav")]
        output: String,
        /// Seconds per machine.
        #[arg(long, default_value_t = 1.5)]
        per_machine: f32,
    },
    /// Print a cheat-sheet of every parameter and its NRPN `(group, index)`
    /// address. Generated from the device's own parameter tables, so it
    /// can't drift from the code.
    ///
    /// A device whose machines each have their own table (`drum`) is split
    /// into one table for the rows every machine shares and one per machine
    /// for its own. A device whose machines share one table (`mi-drum`) gets
    /// a single table, with its catalogue listed as the `MACH` options.
    ///
    /// `--format html` produces a self-contained styled HTML page; the
    /// default is markdown.
    Cheatsheet {
        /// Device to document. `drum` (the default) or `mi-drum`.
        #[arg(value_name = "DEVICE", default_value = "drum")]
        device: String,
        /// Output format.
        #[arg(short, long, value_enum, default_value = "markdown")]
        format: CheatsheetFormat,
        /// Output path. If omitted, prints to stdout.
        #[arg(short, long)]
        output: Option<String>,
    },
    /// Render a kit pattern in real time through the sound card.
    #[cfg(feature = "live")]
    Play {
        /// Tempo in BPM.
        #[arg(short, long, default_value_t = 130.0)]
        bpm: f32,
    },
    /// Run the engine as a MIDI-in / audio-out device.
    ///
    /// Exposes a virtual CoreMIDI input port (so any DAW or controller can
    /// sequence it) and renders through the audio device named by `--out` —
    /// BlackHole, your speakers, or an aggregate device you created. The
    /// engine is fixed at 48 kHz, so the device must run at that rate.
    ///
    /// `--multi-out` opens an 18-channel session (8 stereo track pairs +
    /// one stereo wet-FX return) instead of the default stereo sum, so a
    /// DAW can mix each drum on its own channel. Each track's dry signal is
    /// on channels `2*t, 2*t+1`; the shared wet return (delay + reverb sum,
    /// pre-drive/pre-clip) is on channels 16/17. The engine primitive
    /// behind this is `DrumEngine::process_dry_wet`, which the firmware's
    /// future multi-DAC/TDM path will route the same way.
    #[cfg(feature = "live")]
    Device {
        /// Device to run. `drum` (the default) or `mi-drum`.
        #[arg(value_name = "DEVICE", default_value = "drum")]
        device: String,
        /// Substring to match against output device names. Defaults to
        /// "BlackHole" if one is installed, else the system default device.
        #[arg(short, long)]
        out: Option<String>,
        /// Name of the virtual MIDI input port other apps see.
        #[arg(long, default_value = "Drumkit Engine")]
        port: String,
        /// Print available output devices and exit.
        #[arg(long)]
        list: bool,
        /// Per-track multi-out: 18 channels (8 × stereo dry pairs + 1 ×
        /// stereo wet). The device must support 18ch @ 48kHz F32.
        #[arg(long)]
        multi_out: bool,
    },
    /// Read the firmware's headroom report off its USB MIDI port.
    ///
    /// The real measure of whether the engine fits: cycles from a block
    /// boundary to that block's render completing, on the real binary, as a
    /// fraction of the 400,000-cycle block period. `mi-bench` times
    /// `engine.process()` with USB interrupts off, nothing on MIDI and a
    /// warm cache — this includes the SAI ISR preempting the render, the
    /// main loop's polling, and the cache damage all of that does. Those
    /// are exactly what the informal `~70%` ceiling stands in for, and what
    /// nothing has ever measured.
    ///
    /// Drive the board hard while this runs — every track sounding, MIDI
    /// streaming in — and watch the worst case.
    #[cfg(feature = "live")]
    Slack {
        /// Substring of the MIDI input port name. Defaults to "Teensy", then
        /// to the first port available.
        #[arg(short, long)]
        port: Option<String>,
        /// Stop after this many seconds instead of running until Ctrl-C.
        #[arg(short, long)]
        seconds: Option<u64>,
        /// Send the reboot-to-HalfKay command and exit, so the next flash
        /// needs no button press. `mi-drum` has no `autoboot`.
        #[arg(long)]
        reboot: bool,
        /// Retrigger all six tracks at this rate (Hz) while measuring, rather
        /// than waiting for someone to play the board. Worst case has to be
        /// produced, not waited for.
        #[arg(long)]
        drive_hz: Option<f32>,
    },

    /// Monitor a MIDI input port, printing each message with a timestamp.
    ///
    /// Useful for checking what a controller or sequencer is sending before
    /// the bytes reach the engine. `--channel` filters to one MIDI channel
    /// (1–16). `--hex` also shows the raw bytes. `--realtime` shows clock
    /// and transport bytes (hidden by default to keep dense drum streams
    /// readable).
    #[cfg(feature = "live")]
    Monitor {
        /// MIDI input port name (substring match) or numeric index.
        #[arg(short, long)]
        port: Option<String>,
        /// MIDI channel to filter on, 1–16.
        #[arg(short, long, value_parser = clap::value_parser!(u8).range(1..=16))]
        channel: Option<u8>,
        /// Print available input ports and exit.
        #[arg(long)]
        list: bool,
        /// Also print raw message bytes in hex.
        #[arg(long)]
        hex: bool,
        /// Show real-time messages (clock, start, stop, continue).
        #[arg(long)]
        realtime: bool,
        /// Put a Launch Control XL 3 into DAW mode before monitoring, with
        /// relative encoders and touch events on.
        ///
        /// Phase 0 of #13: the programmer's reference is v1.0 and the
        /// relative encoding in particular is documented loosely across
        /// Novation's sources, so what the surface *actually* sends has to
        /// be captured before a driver is written against it. `monitor`
        /// only opens an input, and these messages have to be sent to the
        /// device first — hence a flag here rather than a new mode.
        ///
        /// Opens an output port alongside the input (same `--port` match),
        /// sends the enables, and takes the device back out of DAW mode on
        /// exit. Pair it with `--hex`.
        #[arg(long)]
        daw: bool,
        /// Turn fader pickup **on**, tell the device where the faders are,
        /// then monitor.
        ///
        /// The open question in `docs/launch-control-xl3.md`: the reference
        /// describes position feedback for encoders and says nothing about
        /// faders, so pickup — which keeps a fader silent until it crosses
        /// the value the device holds — has never been usable. This sends
        /// fader positions (`BFh <5..12> <value>`) and watches whether a
        /// fader goes quiet until it reaches the number that was sent.
        ///
        /// Implies `--daw`. Fader 1 is held at 32 and fader 2 at 96, so
        /// moving either from the bottom should produce nothing until it
        /// reaches its own number.
        #[arg(long)]
        pickup_test: bool,
    },

    /// Find out what actually drives the Launch Control XL 3's OLED.
    ///
    /// Phase 0 of #13, narrowed to the screen. The reference numbers the
    /// display targets twice with different numbers, overloads the
    /// arrangement field so 0 cancels / 1-30 configure / 31 triggers, and
    /// does not say whether the stationary display needs triggering at
    /// all. This sends each candidate in turn with its step number on the
    /// screen; the lowest-numbered step that shows its text is the answer.
    ///
    /// Step 0 lights two encoder LEDs first, so "nothing reaches the
    /// device" is distinguishable from "the screen needs something else".
    /// Every step prints the exact bytes it sent.
    #[cfg(feature = "live")]
    ScreenProbe {
        /// Substring matched against the controller's MIDI port names.
        #[arg(long)]
        port: Option<String>,
    },

    /// Drive the engine from a Novation Launch Control XL 3 (#13).
    ///
    /// `render device` with the controller attached as a front panel: the
    /// same engine, the same audio output, the same `handle_midi` router,
    /// plus 24 encoders and 8 faders editing the selected track with the
    /// parameter's name and value on the controller's screen.
    ///
    /// The controller must be on its DAW In/Out USB port; the driver finds
    /// it by name and puts it into DAW mode on start, then returns it to
    /// standalone mode on exit.
    #[cfg(feature = "live")]
    Lcxl3 {
        /// Device to run. `drum` (the default) or `mi-drum`.
        #[arg(value_name = "DEVICE", default_value = "drum")]
        device: String,
        /// Substring to match against output device names.
        #[arg(short, long)]
        out: Option<String>,
        /// Substring matched against the controller's MIDI port names.
        /// Defaults to the Launch Control XL 3's own name.
        #[arg(long)]
        surface_port: Option<String>,
        /// Name of the virtual MIDI input port other apps see, so a DAW can
        /// sequence the engine while you play the surface.
        #[arg(long, default_value = "Drumkit Engine")]
        port: String,
        /// Per-track multi-out: 18 channels. See `device --multi-out`.
        #[arg(long)]
        multi_out: bool,
        /// Enable the controller's fader pickup (feature CC 70).
        ///
        /// Off by default. Pickup keeps a fader silent until it passes
        /// through the value the *device* holds for it, and nothing sends
        /// the device those values yet — so turning it on makes the
        /// faders look broken. Here to measure against, not to use.
        #[arg(long)]
        fader_pickup: bool,
        /// Print every message the controller sends, what it decoded to,
        /// and what the surface did with it.
        ///
        /// Including the messages that decode to nothing, which is the
        /// point: a control that appears dead is either missing from the
        /// log (the device sends nothing) or present and undecoded (the
        /// device sends something this build does not expect).
        #[arg(long)]
        trace: bool,
        /// What one detent of a slow encoder turn is worth, in 14-bit
        /// NRPN LSBs (full range is 16383).
        ///
        /// The controller's own acceleration is small — ±1, ±2, ±4 — so
        /// the driver decides what those are worth. The step is the
        /// square of the controller's magnitude times this, so the
        /// default of 32 gives 0.2% of travel on a slow detent and 3.1%
        /// on a fast one. Raise it for coarser, faster knobs.
        #[arg(long, default_value_t = 32)]
        detent_lsb: i32,
        /// Do not open the engine's virtual MIDI input port.
        ///
        /// That port is open to the whole system, so any application can
        /// play the engine through it without the control surface seeing
        /// anything. Closing it makes the controller the only thing that
        /// can, which is how you tell "the surface is sending twice"
        /// apart from "something else is sending too".
        #[arg(long)]
        no_virtual_port: bool,
        /// Surface mode to select on entry: `control` or `mixer`.
        ///
        /// The reference names both and does not say what differs. On a
        /// Launch Control XL the mixer is what the faders *are*, so if
        /// they report nothing in one mode, try the other.
        #[arg(long, default_value = "control")]
        surface_mode: String,
    },
}

#[derive(Clone, Copy, ValueEnum)]
pub(crate) enum CheatsheetFormat {
    /// Markdown tables.
    Markdown,
    /// Self-contained styled HTML page.
    Html,
}

#[derive(Clone, Copy, ValueEnum)]
pub(crate) enum MachineArg {
    BdClassic,
    BdFm,
    BdVa,
    Tom,
    SdNatural,
    SdFm,
    Rs,
    Cp,
    HatClassic,
    HhBasic,
    CyMetallic,
    CbClassic,
    SyTone,
    DubSiren,
    SweepFx,
}

impl MachineArg {
    /// The underlying engine id.
    ///
    /// Derived from clap's `ValueEnum` name, which defaults to kebab-case and
    /// is verified in `cli::tests::machine_arg_matches_machine_id` to match
    /// `MachineId::name()` for every catalogue entry.
    pub(crate) fn id(self) -> MachineId {
        let possible = self.to_possible_value().unwrap();
        let name = possible.get_name();
        MachineId::ALL
            .iter()
            .find(|&&m| m.name() == name)
            .copied()
            .expect("MachineArg name must match a MachineId name")
    }

    pub(crate) fn from_name(s: &str) -> Option<Self> {
        // Only accept names that are valid MachineId names.
        if MachineId::ALL.iter().any(|&m| m.name() == s) {
            Self::from_str(s, true).ok()
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn machine_arg_matches_machine_id() {
        for id in MachineId::ALL {
            let arg = MachineArg::from_name(id.name()).unwrap();
            assert_eq!(arg.id(), id);
        }
    }
}

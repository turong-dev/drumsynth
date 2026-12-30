//! `render device` — run a device engine as a MIDI-in / audio-out host harness.
//!
//! The harness is the firmware's main loop relocated to macOS: MIDI bytes in
//! from a virtual CoreMIDI port, audio out through a 48 kHz device (BlackHole,
//! your speakers, or an aggregate you created in Audio MIDI Setup). Because
//! both targets call the shared [`drum_engine::midi::handle_midi`] router, a
//! DAW or controller drives the Mac rig and the Teensy identically — which is
//! the point: tune here, flash the same numbers to the device.
//!
//! Threading mirrors the hardware too: the CoreMIDI callback parses bytes and
//! pushes events into a lock-free ring; the audio callback drains the ring and
//! applies events *between* engine blocks, never inside
//! [`DeviceEngine::process`](drum_engine::engine::DeviceEngine::process).
//!
//! # `--multi-out`
//!
//! The engine has four stereo output pairs: a master mix (pair 0) plus three
//! stereo auxes (pairs 1..3). Each track routes to exactly one pair via
//! [`drum_engine::OutPair`] on its strip; the default is `Master` (pair 0).
//!
//! Stereo mode (the default) sums everything to channels 0/1 — the master
//! mix only, with the wet FX return mixed in by the engine's `process`
//! wrapper.
//!
//! Multi-out mode writes the engine's
//! [`process_dry_wet`](drum_engine::engine::DeviceEngine::process_dry_wet)
//! primitive straight to an 8-channel output: pair 0 = master (with wet
//! mixed in), pairs 1..3 = auxes. A DAW sees 8 channels: 2 master + 6
//! individual. Matches the firmware's future 8-output TDM/multi-DAC
//! routing one-for-one — the same primitive, the same 8-channel frame.

use std::error::Error;

use cpal::traits::{DeviceTrait, HostTrait};
use drum_engine::midi::{handle_midi, MidiEvent, MidiParser, CC_MASTER_GAIN};
use drum_engine::{DeviceEngine, BLOCK, SAMPLE_RATE};
use midir::os::unix::VirtualInput;
use midir::{Ignore, MidiInput};
use rtrb::{Producer, RingBuffer};

/// Ring capacity, in parsed MIDI events. Dense sequenced drum fills arrive at
/// far less than this per audio callback; the queue exists to decouple the
/// CoreMIDI thread from the audio thread, not to absorb real load.
const EVENT_QUEUE_CAP: usize = 1024;

/// Multi-out channel count: master stereo pair + three stereo aux pairs.
/// Matches the engine's four-pair routing exactly and the firmware's
/// 8-output limit.
const MULTI_OUT_CHANNELS: usize = 8;

/// Run the device until ctrl-c.
///
/// The engine is passed as a `Box<E>` so large devices (e.g. `MiDrumEngine`,
/// whose Plaits voices are hundreds of kilobytes) can be allocated in-place on
/// the heap and moved into the audio callback without ever putting the whole
/// struct on the caller's stack.
pub fn run<E, const N: usize>(
    engine: Box<E>,
    out: &Option<String>,
    port: &str,
    list: bool,
    multi_out: bool,
) -> Result<(), Box<dyn Error>>
where
    E: DeviceEngine<N> + Send + 'static,
    <E::Slot as drum_engine::Slot<N>>::Id: drum_engine::DeviceModel<N> + 'static,
{
    run_with_surface(engine, out, port, list, multi_out, None)
}

/// Run the device, optionally with a Launch Control XL 3 attached as its
/// front panel.
///
/// The surface gets a ring of its own rather than sharing the CoreMIDI
/// one. Two producers is simpler than one shared under a lock, and the
/// audio callback drains both between blocks at no measurable cost: the
/// second `pop` loop runs once per 32-sample block against a queue that is
/// almost always empty.
pub fn run_with_surface<E, const N: usize>(
    engine: Box<E>,
    out: &Option<String>,
    port: &str,
    list: bool,
    multi_out: bool,
    surface: Option<crate::lcxl3::Config>,
) -> Result<(), Box<dyn Error>>
where
    E: DeviceEngine<N> + Send + 'static,
    <E::Slot as drum_engine::Slot<N>>::Id: drum_engine::DeviceModel<N> + 'static,
{
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

    // Before the audio device, so a controller that is not there fails
    // with the ports listed rather than after the engine's banner.
    if let Some(config) = &surface {
        crate::lcxl3::preflight(config)?;
    }

    let host = cpal::default_host();

    if list {
        for (i, dev) in host.output_devices()?.enumerate() {
            println!("{i:2}: {}", dev.name()?);
        }
        return Ok(());
    }

    let device = resolve_output(&host, out)?;
    let device_name = device.name()?;
    let config = pick_48k_config(&device, multi_out)?;
    let channels = config.channels() as usize;

    if multi_out && channels < MULTI_OUT_CHANNELS {
        return Err(format!(
            "device '{device_name}' offers {channels} channels but --multi-out needs \
             {MULTI_OUT_CHANNELS} (1 master stereo pair + 3 stereo aux pairs). Create an \
             aggregate device in Audio MIDI Setup that offers at least 8 channels at 48 kHz \
             and retry."
        )
        .into());
    }

    // Engine and its MIDI queue are owned by the audio callback thread.
    let (producer, consumer) = RingBuffer::<MidiEvent>::new(EVENT_QUEUE_CAP);
    // A second queue for the control surface, drained in the same place.
    let (surface_tx, surface_rx) = RingBuffer::<MidiEvent>::new(EVENT_QUEUE_CAP);

    // Virtual MIDI input: appears system-wide as an input port any app can
    // route to. The callback runs on a CoreMIDI thread; parse and queue.
    // Tracing the *engine's* port, not just the surface's, closes a real
    // blind spot: this port is open to the whole system, so a DAW, a
    // utility, or the controller's own non-DAW interface routed here by
    // something else reaches the engine without the control-surface
    // driver ever seeing it. A trace that covers only the surface makes
    // that look like the engine inventing notes.
    // A second copy of this binary left running in another shell is
    // indistinguishable from an engine bug: both instances read the
    // controller, both render audio, and each has its own parameter
    // state, so one press makes two sounds and only one of them responds
    // to the knobs. A trace shows nothing wrong, because each process is
    // behaving perfectly.
    //
    // Our virtual input appears system-wide as a destination, so an
    // existing destination with this name means an instance is already
    // up. Warn rather than refuse: nothing stops someone running two on
    // purpose, and a name collision with an unrelated port is possible.
    if let Ok(probe) = midir::MidiOutput::new("drumsynth instance check") {
        let already = probe
            .ports()
            .iter()
            .filter_map(|p| probe.port_name(p).ok())
            .any(|n| n == port);
        if already {
            eprintln!(
                "warning: a MIDI destination named '{port}' already exists — another \
                 copy of this engine is probably still running. Two instances both \
                 play the controller, and one press will make two sounds."
            );
        }
    }

    let trace_engine_port = surface.as_ref().is_some_and(|c| c.trace);
    let open_virtual = !surface.as_ref().is_some_and(|c| c.no_virtual_port);
    let mut midi_in = MidiInput::new("Drumkit Engine")?;
    midi_in.ignore(Ignore::None);
    let _midi_conn = open_virtual.then(|| {
        midi_in.create_virtual(
            port,
            move |_, bytes, data: &mut (MidiParser, Producer<MidiEvent>)| {
                let (parser, producer) = data;
                if trace_engine_port {
                    let hex: Vec<String> = bytes.iter().map(|b| format!("{b:02X}")).collect();
                    println!("virt {}", hex.join(" "));
                }
                for &b in bytes {
                    if let Some(ev) = parser.push(b) {
                        if trace_engine_port {
                            println!("     -> {ev:?}  (from the virtual port, not the surface)");
                        }
                        let _ = producer.push(ev);
                    }
                }
            },
            (MidiParser::new(), producer),
        )
    });
    let _midi_conn = match _midi_conn {
        Some(conn) => Some(conn?),
        None => {
            println!("virtual MIDI input port not opened (--no-virtual-port)");
            None
        }
    };

    let (err_tx, err_rx) = std::sync::mpsc::channel();

    // Per-block render state, kept across callbacks. The multi-out buses
    // are only read when `multi_out` is true, but allocating them
    // unconditionally (2 KB total) avoids a conditional type the closure
    // can't express cleanly.
    let mut l = [0.0f32; BLOCK];
    let mut r = [0.0f32; BLOCK];
    let mut master_l = [0.0f32; BLOCK];
    let mut master_r = [0.0f32; BLOCK];
    let mut aux = [[0.0f32; BLOCK]; 6];
    let mut wet_l = [0.0f32; BLOCK];
    let mut wet_r = [0.0f32; BLOCK];
    let mut cursor = BLOCK; // force a render on the first frame
                            // Snapshot the loaded kit before the engine moves into the audio
                            // callback. The surface shadows parameters from here on; it is the
                            // only writer while it runs, which is why no reverse channel from the
                            // audio thread is needed (#13).
    let kit = crate::lcxl3::snapshot::<E, N>(&*engine);
    let mut consumer = consumer;
    let mut surface_rx = surface_rx;
    let mut engine = engine;
    let master_gain = engine.master_gain();
    let fx_drive = engine.fx_drive();
    let n_tracks = engine.tracks().len();

    println!("Drumkit Engine — listening for MIDI on '{port}'");
    println!(
        "audio out on '{device_name}' at {} Hz ({} ch{})",
        config.sample_rate().0,
        channels,
        if multi_out {
            ", multi-out: ch 0/1 master, 2/3 aux1, 4/5 aux2, 6/7 aux3"
        } else {
            ", stereo sum on ch 0/1"
        }
    );
    // Taken from the engine, not written out: the two devices differ (8 drum
    // tracks with 8 params vs 6 mi-drum tracks with 32), and a banner that
    // names the wrong channel count sends people tuning the wrong track.
    println!(
        "one channel per track: MIDI channel N (0..{}) drives track N",
        n_tracks - 1
    );
    println!("notes are chromatic — any note plays that track, middle C (60) = default pitch, 1 semitone per note step");
    println!(
        "params ({N} per track) are NRPN (group, index) at 14 bits: CC 99 = group, CC 98 = index, CC 6/38 = value, CC 96/97 = step"
    );
    println!("CC {CC_MASTER_GAIN} = master gain (any channel); CC 120/123 = panic");
    println!("per-track routing: strip.out = Master | Aux1 | Aux2 | Aux3");
    println!("ctrl-c to stop");

    let stream = device.build_output_stream(
        &config.into(),
        move |data: &mut [f32], _| {
            for frame in data.chunks_mut(channels) {
                if cursor >= BLOCK {
                    // Apply everything that arrived since the last block,
                    // then render one engine block. Same discipline as the
                    // firmware: sequence between blocks, never inside.
                    while let Ok(ev) = consumer.pop() {
                        handle_midi(&mut *engine, ev);
                    }
                    while let Ok(ev) = surface_rx.pop() {
                        handle_midi(&mut *engine, ev);
                    }
                    if multi_out {
                        engine.process_dry_wet(
                            &mut master_l,
                            &mut master_r,
                            &mut aux,
                            &mut wet_l,
                            &mut wet_r,
                        );
                        // Apply the canonical master chain (FX-bus drive +
                        // inner clip on wet, sum with dry master, master
                        // gain + final clip) to channels 0/1 — same chain
                        // the stereo `process` wrapper applies.
                        for i in 0..BLOCK {
                            let wet_l_clipped =
                                drum_engine::dsp::fast::soft_clip(wet_l[i] * fx_drive);
                            let wet_r_clipped =
                                drum_engine::dsp::fast::soft_clip(wet_r[i] * fx_drive);
                            master_l[i] = drum_engine::dsp::fast::soft_clip(
                                (master_l[i] + wet_l_clipped) * master_gain,
                            );
                            master_r[i] = drum_engine::dsp::fast::soft_clip(
                                (master_r[i] + wet_r_clipped) * master_gain,
                            );
                        }
                    } else {
                        engine.process(&mut l, &mut r);
                    }
                    cursor = 0;
                }

                if multi_out {
                    // Pair 0: master (post-wet, post-gain, post-clip).
                    if !frame.is_empty() {
                        frame[0] = master_l[cursor];
                    }
                    if frame.len() >= 2 {
                        frame[1] = master_r[cursor];
                    }
                    // Pairs 1..3: aux dry (pre-everything — DAW handles
                    // drive/gain/clip per its own channel strip).
                    for p in 0..3usize {
                        let li = 2 + 2 * p;
                        let ri = 3 + 2 * p;
                        if li < frame.len() {
                            frame[li] = aux[2 * p][cursor];
                        }
                        if ri < frame.len() {
                            frame[ri] = aux[2 * p + 1][cursor];
                        }
                    }
                    // Silence anything past 8 channels (e.g. a 16ch
                    // aggregate) so nothing leaks onto extra outs.
                    let tail_start = MULTI_OUT_CHANNELS.min(frame.len());
                    for out in &mut frame[tail_start..] {
                        *out = 0.0;
                    }
                } else {
                    let (sl, sr) = (l[cursor], r[cursor]);
                    // Stereo source into a multi-channel device: L on ch 0,
                    // R on ch 1, silence everywhere else. Repeating the
                    // pair across every channel would leak it into all of
                    // BlackHole's ports.
                    for (i, out) in frame.iter_mut().enumerate() {
                        *out = match i {
                            0 => sl,
                            1 => sr,
                            _ => 0.0,
                        };
                    }
                }

                cursor += 1;
            }
        },
        move |e| {
            let _ = err_tx.send(e);
        },
        None,
    )?;

    stream.play()?;

    let Some(config) = surface else {
        loop {
            if let Ok(e) = err_rx.try_recv() {
                eprintln!("stream error: {e}");
                return Err("audio stream failed".into());
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    };

    crate::lcxl3::run_surface::<<E::Slot as drum_engine::Slot<N>>::Id, N>(
        &config, &kit, surface_tx, &err_rx,
    )
}

/// Pick the output device: substring match on `--out`, else BlackHole if
/// installed, else the system default.
pub(crate) fn resolve_output(
    host: &cpal::Host,
    out: &Option<String>,
) -> Result<cpal::Device, Box<dyn Error>> {
    let devices: Vec<cpal::Device> = host.output_devices()?.collect();
    let names: Vec<String> = devices
        .iter()
        .map(|d| d.name().unwrap_or_else(|_| "?".into()))
        .collect();

    if let Some(needle) = out {
        let needle = needle.to_lowercase();
        if let Some(dev) = devices.iter().find(|d| {
            d.name()
                .unwrap_or_default()
                .to_lowercase()
                .contains(&needle)
        }) {
            return Ok(dev.clone());
        }
        return Err(format!(
            "no output device matching '{needle}'. available: {}",
            names.join(", ")
        )
        .into());
    }

    if let Some(dev) = devices.iter().find(|d| {
        d.name()
            .unwrap_or_default()
            .to_lowercase()
            .contains("blackhole")
    }) {
        return Ok(dev.clone());
    }

    host.default_output_device()
        .ok_or_else(|| "no output device available".into())
}

/// The engine bakes `SAMPLE_RATE` into every decay/filter coefficient, so the
/// device must run at 48 kHz F32. Refuse anything else with a clear message —
/// a wrong-rate session would sound detuned and waste a tuning session.
///
/// `multi_out` asks for at least [`MULTI_OUT_CHANNELS`] (8: 1 master stereo
/// pair + 3 stereo aux pairs). When unset, any channel count is accepted —
/// the stereo sum is written to channels 0/1 and the rest are zeroed.
pub(crate) fn pick_48k_config(
    device: &cpal::Device,
    multi_out: bool,
) -> Result<cpal::SupportedStreamConfig, Box<dyn Error>> {
    use cpal::SampleFormat;

    let target = cpal::SampleRate(SAMPLE_RATE as u32);
    let min_channels = if multi_out { MULTI_OUT_CHANNELS } else { 2 };

    let mut fallback: Option<cpal::SupportedStreamConfig> = None;

    for range in device.supported_output_configs()? {
        if range.min_sample_rate() > target || target > range.max_sample_rate() {
            continue;
        }
        if range.sample_format() != SampleFormat::F32 {
            continue;
        }
        let cfg = range.with_sample_rate(target);
        let ch = cfg.channels() as usize;
        if ch >= min_channels {
            return Ok(cfg);
        }
        // Track the best fallback for the error message — prefer the
        // largest channel count at 48 kHz so the user sees what's
        // available.
        if let Some(prev) = &fallback {
            if ch > prev.channels() as usize {
                fallback = Some(cfg);
            }
        } else {
            fallback = Some(cfg);
        }
    }

    if let Some(cfg) = fallback {
        if cfg.channels() as usize >= min_channels {
            return Ok(cfg);
        }
    }

    let suffix = if multi_out {
        format!(" and at least {min_channels} channels (for --multi-out)")
    } else {
        String::new()
    };
    Err(format!(
        "the engine is built for {} Hz f32{suffix} — set the output device (or your aggregate \
         device in Audio MIDI Setup) to {} Hz and try again",
        SAMPLE_RATE, SAMPLE_RATE
    )
    .into())
}

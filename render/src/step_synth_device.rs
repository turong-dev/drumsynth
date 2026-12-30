//! `render device --device step-synth` and `render lcxl3 step-synth` — run the
//! step-synth instrument as a MIDI-in / audio-out host harness.
//!
//! Unlike the drum/mi-drum runners this is a single instrument rather than a
//! track bank, so it speaks `StepSynth::handle_event` directly instead of
//! going through `DeviceEngine`/`handle_midi`. Transport, clock and NRPN all
//! arrive as `MidiEvent`s the same way. When a control surface is attached,
//! its events arrive on a second ring and are drained between blocks alongside
//! the virtual port's; the audio thread publishes the sequencer's playhead on
//! an atomic so the surface can light the current step.

#![cfg(feature = "live")]

use std::error::Error;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use midir::os::unix::VirtualInput;
use midir::{Ignore, MidiInput};
use rtrb::{Producer, RingBuffer};
use step_synth_engine::{MidiEvent, MidiParser, StepSynth, BLOCK, SAMPLE_RATE};

use crate::lcxl3;

const EVENT_QUEUE_CAP: usize = 1024;

pub fn run(out: &Option<String>, port: &str, list: bool) -> Result<(), Box<dyn Error>> {
    run_impl(out, port, list, None)
}

/// Run the instrument with the Launch Control XL 3 as its front panel.
///
/// Preflight runs before the audio device is opened, exactly as on the drum
/// devices, so a missing controller fails with the MIDI ports listed rather
/// than after the engine's banner.
pub fn run_with_surface(
    config: &lcxl3::Config,
    out: &Option<String>,
    port: &str,
) -> Result<(), Box<dyn Error>> {
    lcxl3::preflight(config)?;
    run_impl(out, port, false, Some(config))
}

fn run_impl(
    out: &Option<String>,
    port: &str,
    list: bool,
    surface: Option<&lcxl3::Config>,
) -> Result<(), Box<dyn Error>> {
    let host = cpal::default_host();
    if list {
        for (i, dev) in host.output_devices()?.enumerate() {
            println!("{i:2}: {}", dev.name()?);
        }
        return Ok(());
    }

    let device = crate::device::resolve_output(&host, out)?;
    let device_name = device.name()?;
    let config = crate::device::pick_48k_config(&device, false)?;
    let channels = config.channels() as usize;

    let (producer, consumer) = RingBuffer::<MidiEvent>::new(EVENT_QUEUE_CAP);
    let (surface_tx, surface_rx) = RingBuffer::<MidiEvent>::new(EVENT_QUEUE_CAP);
    let playhead = Arc::new(AtomicUsize::new(0));

    let open_virtual = surface.is_none_or(|c| !c.no_virtual_port);
    let mut midi_in = MidiInput::new("Step Synth Engine")?;
    midi_in.ignore(Ignore::None);
    let _conn = open_virtual.then(|| {
        midi_in.create_virtual(
            port,
            move |_, bytes, data: &mut (MidiParser, Producer<MidiEvent>)| {
                let (parser, producer) = data;
                for &b in bytes {
                    if let Some(ev) = parser.push(b) {
                        let _ = producer.push(ev);
                    }
                }
            },
            (MidiParser::new(), producer),
        )
    });
    let _conn = match _conn {
        Some(conn) => Some(conn?),
        None => {
            println!("virtual MIDI input port not opened (--no-virtual-port)");
            None
        }
    };

    let (err_tx, err_rx) = mpsc::channel();
    let mut l = [0.0f32; BLOCK];
    let mut r = [0.0f32; BLOCK];
    let mut fx = step_synth_engine::dsp::SendFx::new();
    let mut engine = StepSynth::new();
    // Snapshot before the engine moves to the audio thread: the panel is the
    // only writer of parameters while it runs, so there is no reverse channel.
    let params = *engine.params();
    let mut consumer = consumer;
    let mut surface_rx = surface_rx;
    let mut cursor = BLOCK;
    let audio_playhead = Arc::clone(&playhead);

    println!("Step Synth Engine — listening for MIDI on '{port}'");
    println!("audio out on '{device_name}' at {SAMPLE_RATE} Hz");
    if surface.is_none() {
        println!("ctrl-c to stop");
    }

    let stream = device.build_output_stream(
        &config.into(),
        move |data: &mut [f32], _| {
            for frame in data.chunks_mut(channels) {
                if cursor >= BLOCK {
                    while let Ok(ev) = consumer.pop() {
                        engine.handle_event(ev);
                    }
                    while let Ok(ev) = surface_rx.pop() {
                        engine.handle_event(ev);
                    }
                    engine.process(&mut fx, &mut l, &mut r);
                    audio_playhead.store(engine.playhead(), Ordering::Relaxed);
                    cursor = 0;
                }
                let (sl, sr) = (l[cursor], r[cursor]);
                for (i, out) in frame.iter_mut().enumerate() {
                    *out = if i == 0 {
                        sl
                    } else if i == 1 {
                        sr
                    } else {
                        0.0
                    };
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

    lcxl3::run_step_surface(config, &params, playhead, surface_tx, &err_rx)
}

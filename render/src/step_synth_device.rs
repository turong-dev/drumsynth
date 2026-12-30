//! `render device --device step-synth` — run the step-synth instrument as a
//! MIDI-in / audio-out host harness.
//!
//! Unlike the drum/mi-drum runners this is a single instrument rather than a
//! track bank, so it speaks `StepSynth::handle_event` directly instead of
//! going through `DeviceEngine`/`handle_midi`. Transport, clock and NRPN all
//! arrive as `MidiEvent`s the same way.

#![cfg(feature = "live")]

use std::error::Error;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use midir::os::unix::VirtualInput;
use midir::{Ignore, MidiInput};
use rtrb::{Producer, RingBuffer};
use step_synth_engine::{MidiEvent, MidiParser, StepSynth, BLOCK, SAMPLE_RATE};

const EVENT_QUEUE_CAP: usize = 1024;

pub fn run(out: &Option<String>, port: &str, list: bool) -> Result<(), Box<dyn Error>> {
    use std::sync::mpsc;

    let host = cpal::default_host();
    if list {
        for (i, dev) in host.output_devices()?.enumerate() {
            println!("{i:2}: {}", dev.name()?);
        }
        return Ok(());
    }

    let devices: Vec<cpal::Device> = host.output_devices()?.collect();
    let device = if let Some(needle) = out {
        let needle = needle.to_lowercase();
        devices
            .iter()
            .find(|d| {
                d.name()
                    .unwrap_or_default()
                    .to_lowercase()
                    .contains(&needle)
            })
            .cloned()
            .ok_or_else(|| format!("no output device matching '{needle}'"))?
    } else if let Some(dev) = devices.iter().find(|d| {
        d.name()
            .unwrap_or_default()
            .to_lowercase()
            .contains("blackhole")
    }) {
        dev.clone()
    } else {
        host.default_output_device()
            .ok_or_else(|| Box::<dyn std::error::Error>::from("no output device available"))?
    };

    let device_name = device.name()?;
    // Find a 48 kHz F32 config with at least 2 channels.
    let mut chosen = None;
    for range in device.supported_output_configs()? {
        if range.min_sample_rate().0 > SAMPLE_RATE as u32
            || SAMPLE_RATE as u32 > range.max_sample_rate().0
        {
            continue;
        }
        if range.sample_format() != cpal::SampleFormat::F32 {
            continue;
        }
        let cfg = range.with_sample_rate(cpal::SampleRate(SAMPLE_RATE as u32));
        if cfg.channels() >= 2 {
            chosen = Some(cfg);
            break;
        }
    }
    let config = chosen.ok_or_else(|| {
        format!("no 48 kHz F32 output config for '{device_name}'")
    })?;
    let channels = config.channels() as usize;

    let (producer, consumer) = RingBuffer::<MidiEvent>::new(EVENT_QUEUE_CAP);

    let mut midi_in = MidiInput::new("Step Synth Engine")?;
    midi_in.ignore(Ignore::None);
    let _conn = midi_in.create_virtual(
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
    )?;

    let (err_tx, err_rx) = mpsc::channel();
    let mut l = [0.0f32; BLOCK];
    let mut r = [0.0f32; BLOCK];
    let mut fx = step_synth_engine::dsp::SendFx::new();
    let mut engine = StepSynth::new();
    let mut consumer = consumer;
    let mut cursor = BLOCK;

    println!("Step Synth Engine — listening for MIDI on '{port}'");
    println!("audio out on '{device_name}' at {SAMPLE_RATE} Hz");
    println!("ctrl-c to stop");

    let stream = device.build_output_stream(
        &config.into(),
        move |data: &mut [f32], _| {
            for frame in data.chunks_mut(channels) {
                if cursor >= BLOCK {
                    while let Ok(ev) = consumer.pop() {
                        engine.handle_event(ev);
                    }
                    engine.process(&mut fx, &mut l, &mut r);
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
    loop {
        if let Ok(e) = err_rx.try_recv() {
            eprintln!("stream error: {e}");
            return Err("audio stream failed".into());
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}
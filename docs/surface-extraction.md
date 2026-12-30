# Extracting the LCXL control surface into its own binary

Status: design proposal (host-only first). No engine DSP changes. No baseline impact.

## Why

Today the control surface lives inside `render`:

- `render lcxl3 <device>` runs a device engine (audio + MIDI in) and the LCXL driver in one process (`render/src/device.rs::run_with_surface`).
- The surface and engine share a ring buffer of `MidiEvent`s in the same address space, and the surface shadows parameters by being the only writer.

That coupling is why you cannot have two LCXLs, why an LCXL cannot drive a device running on another machine, and why a second LCXL in the same room would have to be a second `render` process fighting over the controller's ports.

The surface itself is already the right shape for this: `surface.rs` is I/O-free, `no_alloc`, and talks to the engine only through `MidiEvent`s and a `Catalogue`. The `Driver` is the only thing that touches midir. So the extraction is mostly plumbing, not a rewrite, but it does need three new contracts that do not exist today.

## Target shape

```
surface binary (N LCXLs)  --MIDI NRPN-->  render device (drum/mi/step)
                      <-- state dumps --
```

- `surface` is a new host binary (or `render surface` command). It owns the LCXL ports and the UI state machines; it renders no audio.
- Each backend device is a normal `render device ...` process (or, later, a Teensy). The surface discovers them by MIDI port name and talks to them over their virtual input port.
- One surface process can host several LCXLs; each LCXL picks a backend from the discovered set with a key combo and keeps its own shadow.

## Obstacles in the current code

1. `Surface<const N>` is compile-time in `N`. Drum = 32, mi-drum = 34, step-synth = 113. A hub that can target any of them cannot be one `Surface<N>`; it needs an enum wrapper that delegates. Fine on the host (alloc allowed); does not touch the no-alloc surface module.
2. Shadow ownership. The surface is the only writer today, so its shadow is authoritative. Once the engine is in another process, anything can write to it (DAW, second surface, sequencer) and the shadow drifts. Live param sync needs a read path, which does not exist.
3. No state query protocol. Nothing in the wire contract lets a client ask "what are your params now?" or lets a device answer.
4. `run_with_surface` couples the audio callback and the surface loop. The surface ring (`surface_tx`/`surface_rx`) and the audio ring share a process. Extracting means the surface sends MIDI to the device's input port instead of pushing into a ring, and the device applies it in its own audio callback exactly as it does today.

## New contracts needed

### A. Device state dump (MIDI)

Add a tiny request/response over the device's existing MIDI port:

- Request (surface to device input): a single CC on channel 16 (or a SysEx) meaning "dump state". CC 124 is currently free (only 7, 120, 123 are defined). Call it `CC_STATE_REQUEST`.
- Response (device to surface): the device opens (or reuses) a virtual MIDI output port and sends, for every track, the full param set as NRPN absolute writes (`CC 99 group, CC 98 index, CC 6/38 value`) -- the same bytes a knob turn produces. It ends with a `CC_STATE_DONE` marker (or a SysEx terminator) so the surface knows the dump is complete and can flip its shadow atomically.

Because the dump is just NRPN absolutes, the surface ingests it with the same code it already uses for its own writes (`apply_absolute`), and machine changes flow through `load_machine` automatically. No new codec.

Auto-discovery: the surface creates a virtual input port named `Drumkit Surface In` (well-known) and every device opens it as an output by name. Devices include a small instance id in the dump's leading SysEx (or in the request echo) so the surface can route responses to the right backend.

### B. Surface read path

Expose on `Surface<N>`:

```rust
pub fn apply_external(&mut self, addr: Addr, raw: u16)        // wraps apply_absolute
pub fn apply_external_step(&mut self, addr: Addr, step: i16)  // wraps apply_step
pub fn reset_shadow(&mut self, tracks: &[(usize, [f32; N])])  // re-seed
```

These already exist as private methods; promoting them is a one-line change each and keeps the engine's own application path untouched. The surface's "shadow tracks the engine" test should be extended to feed the shadow from incoming dumps rather than from its own writes.

### C. Backend abstraction in the surface binary

```rust
enum Backend {
    Drum { port: MidiOutputConnection, shadow: Surface<32> },
    MiDrum { port: MidiOutputConnection, shadow: Surface<34> },
    StepSynth { port: MidiOutputConnection, shadow: Surface<113> },
}
```

Each variant carries its MIDI output connection and a `Surface<N>`. Switching a LCXL from backend A to backend B saves A's surface state (already inside the variant) and activates B's. A key combo on the LCXL cycles the target backend index; the surface's title line shows the backend name, and on switch it requests a fresh dump so the shadow is current.

## Key combo for switching

The LCXL has no spare buttons. Reuse the existing hold idiom:

- Shift + TrackLeft / TrackRight cycles the targeted backend for that LCXL (TrackLeft/Right are currently decoded and dropped by the per-track surface -- see `surface.rs::handle`, `Button::TrackLeft/TrackRight` arm).
- On switch: set `pending = true`, request a state dump from the new backend, and show the backend name in the title field until the dump arrives, then repaint normally.

This costs nothing in new hardware behaviour and reuses buttons the surface already decodes.

## Auto-discovery

On startup the surface:

1. Enumerates MIDI input ports; opens every LCXL it finds (using the existing `pick_port` logic), one `Driver` per controller.
2. Enumerates MIDI output ports matching device names (`Drumkit Engine`, `mi-drum`, `step-synth`, plus a configurable list); opens an output connection to each.
3. Creates the well-known `Drumkit Surface In` virtual input; devices reply there. The surface listens on it and routes dumps by instance id.
4. For each (LCXL, backend) pair it does not yet have a shadow for, sends a state request and waits for the dump before allowing edits. Edits made before the dump arrives are queued or dropped -- better dropped with a trace than applied to a stale shadow.

Discovery is re-run periodically (every few seconds) so a device started after the surface is picked up without a restart.

## Phases

- Phase 1 -- Split the process. Move the surface loop out of `device::run_with_surface` into a standalone `surface` binary that sends the surface's `MidiEvent`s to a device port over midir instead of a ring. Keep the engine in `render device`. Gate: `render device drum` + `surface` together must behave like `render lcxl3 drum` today (no audio change, no baseline change). This phase alone delivers "surface in its own binary" but only one device and no switching.
- Phase 2 -- Multi-backend + switching. Add the `Backend` enum and the Shift+TrackLeft/Right switch. Still no live sync: the surface seeds its shadow from each device's defaults on first contact and trusts its own writes (today's behaviour, just across processes).
- Phase 3 -- Live sync. Implement the state-dump request/response and `apply_external`. This is the part that makes switching show true current values and is the only phase that needs device-side changes.
- Phase 4 -- Auto-discovery + N LCXLs. One `Driver` per discovered LCXL, shared backend registry, periodic re-scan.

## What stays untouched

- `core`, `drum-engine`, `mi-drum-engine`, `step-synth-engine`: no changes. The NRPN router and `handle_midi` are the contract; the surface keeps emitting the same `MidiEvent`s.
- `surface.rs` logic: only visibility promotions (`apply_absolute` to `apply_external`). No behaviour change.
- Baseline digests: unaffected, since no DSP or render path changes.

## Open questions

1. Device identity. Auto-discovery by port name is fragile (two instances of the same device share a name). A per-instance id in the port name or in the dump SysEx is needed. Recommend the latter: keep port names stable, put the id in the dump.
2. Conflict when two surfaces drive one device. Last writer wins, same as two DAWs on one synth. The state dump keeps each surface's shadow honest after the fact, but concurrent edits will fight. Acceptable for v1.
3. Firmware. Phase 1-4 are host-only. Moving the surface onto the Teensy (USB host) is a separate project and needs the surface module in `core` first, which is already planned ("Phase 3 of #13"). The host binary is the prototype for that move; nothing here should make that move harder.
4. Step-synth playhead. The step panel needs the audio thread's playhead atomic. In a split process the device must publish it; either the device emits a periodic "playhead" CC/SysEx, or the surface polls. Recommend the device emitting a lightweight playhead message on its state port.

## Smallest useful next step

Phase 1 is the highest-value, lowest-risk slice: it proves the split works without touching the protocol. Concretely:

- Add a `surface` command (or binary) that reuses `Driver::start` and the existing `Surface<N>` construction, but instead of `run_surface`'s `rtrb` ring, opens a midir output to the device port and pushes each `MidiEvent` from `Outcome::events()` straight to it (converting via the same encoder the engine's MIDI router expects -- i.e. the bytes `handle_midi` would have received).
- Keep `render device` unchanged; it already applies incoming MIDI.

The one thing this needs that does not exist: a `MidiEvent -> bytes` serializer on the surface side. Today the surface emits `MidiEvent`s and the engine's router consumes them in-process. Over MIDI they must be serialized to the same bytes the virtual port carries. `core/src/midi.rs` has the parser; the inverse (event to bytes) needs adding -- small, and reusable by the firmware's future USB-host path.

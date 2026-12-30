# Design

Long-lived design decisions for the drum engine. For the benchmark process that
governs whether a change is affordable, see `BENCHMARKS.md`. Active work is
tracked in GitHub issues.

## Constraints

- `#![no_std]`, no `alloc`, `f32` only, compile-time sized.
- Engine crates know nothing about hardware.
- Host renderer + firmware share the same engine code unmodified.
- Deterministic output: identical input + parameters produce bit-identical
  output on host and target.
- CI cross-compiles for `thumbv7em-none-eabihf` and runs clippy on every push.

## Architecture

```text
DrumEngine
 +-- tracks: [Track; 8]
 |    +-- slot: MachineSlot          enum dispatch, match in tick()
 |    +-- params: [f32; N]           0..1, stored user-facing state
 |    +-- strip: TrackStrip          SVF + filter env + AHD amp + drive + pan
 |    +-- mod: ModState              2 LFOs + routing table + velocity slots
 |    +-- choke/layer masks: u8
 +-- sends: SendFx                   delay + reverb
 +-- output routing                  MasterOnly or Multi (8 channels)
 +-- midi: parser + note tables + NRPN router
```

## Key decisions

### Normalized parameters are primary

Machines store a flat `[f32; N]` of normalized parameters (0..1) plus a
`set_params()` that derives internal coefficients (Hz, seconds, gains) via
documented mapping curves. Human-unit param structs are derived state, not
stored state. This is what makes generic host sweeps possible without a
hand-maintained enum.

*Macro* is deliberately **not** the word for these. It is reserved for a
later feature: a named combination of parameters, where one control writes
several `(group, index)` addresses with a per-target depth and curve. The
engine has no such thing today, and calling an ordinary parameter a macro
is what made the distinction impossible to state.

### The control surface is NRPN

Every parameter is addressed `(group, index)` over NRPN at 14 bits. MIDI
channel selects the track, as it does for notes. CC 99 picks the
[`ParamGroup`], CC 98 the index within it, CC 6/38 carry the value, and
CC 96/97 step it. The only plain CCs left are 7 (master gain) and
120/123 (panic).

This replaced a flat map of `CC 20 + slot index` (issue #1). Two
independent reasons, and widening the CC map would only have fixed the
second:

- **7 bits is too coarse.** A CC step on the strip cutoff is 94 cents —
  the smallest move available on a self-oscillating filter is nearly a
  semitone. The resonance range covers the whole peak-to-self-oscillation
  transition in about 19 steps. Storage was always `f32`; the limit was
  entirely on the wire. 14 bits is 128× finer.
- **The map was exactly 32 entries and full.** mi-drum used all of them,
  which is why its shaper parameters were split across two banks and why
  three slot constants were aliases of core strip slots.

A group is a *label on a parameter*, not a reserved range: it has no
declared size, and a device adds a parameter by appending a table row.
Nothing needs widening. `index` is the row's ordinal among rows carrying
that group, so group membership can be per machine — `VOICE` has four
rows on a Peaks model and nine on a Plaits one, and both are addressable
without holes.

Group members do **not** have to be contiguous in the flat array, and
mi-drum's are not. Contiguity would buy an O(1) base-offset lookup in
place of a linear scan, and the scan runs once per arriving message
against 34 rows — control rate, never audio. Paying for that with a
forced reorder of the flat layout was the wrong trade.

Two consequences worth stating:

- **The flat slot index is internal.** It was the ABI while CC addressed
  it. Nothing off-device names it now, so the layout can be reorganised.
- **`ParamGroup` discriminants are wire values.** They are `repr(u8)`
  with explicit numbers and must not be renumbered. Inserting a
  parameter earlier within its own group shifts every later member of
  that group, which is the one move that breaks a controller mapping.
  Appending to a *different* group is free. `Seq = 8` was appended for
  the step-synth instrument and is deliberately not in
  `ParamGroup::ADDRESSABLE`: that array is the eight group buttons of a
  per-track surface, and a device with a sequencer addresses its steps
  by index instead.

Relative control (CC 96/97) is part of the design rather than an
afterthought: an endless encoder sends a delta, so message width stops
bounding precision. It does not remove the need for absolute
resolution — sound locks, preset recall and sequencer automation all
transmit a value — and it needs acceleration to be usable, which is the
controller's job. The engine applies whatever step magnitude arrives and
keeps no per-parameter timing state. On a discrete parameter it reads
only the sign, so one detent is one machine.

### Parameter metadata is data, not code

A `ParamInfo` row carries `name`, `abbrev`, `default`, `group`, `kind`
and `route`. Three of those replace cascades that used to compare flat
indices:

- `route` is where the value goes when set. `Track::set_param`
  dispatches on it instead of an `if idx == SLOT_X` chain, so a device
  states its own routing — mi-drum's strip rows are `Slot` because it
  runs that chain inside the voice, while the drum device's same
  positions drive the core strip.
- `group` is the external address.
- `kind` is what the 0..1 value means: continuous, bipolar, or a choice
  among `count` options. A control surface picks a widget from it, the
  cheat-sheet prints it, and the NRPN router snaps a discrete parameter
  onto an exact option rather than a value between two.

A control surface's parameter screen is derived from the table through
all three: it pages by `group`, takes its rows from `resolve`, and picks
widgets from `kind`. A device adds a parameter by adding a row and it
appears on every surface, in the cheat-sheet, and at its NRPN address,
with no UI change. The Monome grid was the first surface built this way;
it has been removed, but the property is the one any replacement keeps.

### A machine change replaces the voice, not the track

`MACH` is a parameter, `(TRACK, 0)`, so a machine can be swapped mid-pattern
and p-locked per step. That only works if the swap is narrow: it resets the
voice's parameters to the new machine's defaults and leaves every track-routed
row exactly where it was — level, output routing, pan, the sends, and on the
drum device the core strip and the modulation bus. A track does not lose its
place in a kit mix because someone auditioned a different voice on it.

The line is drawn by `route`, not by flat index, which is what makes it mean
the right thing on both devices. mi-drum runs its own strip and shaper inside
the voice, so those rows are `Slot` and *do* reset there — correctly, because
on that device they are part of the machine. The drum device's same positions
are `Strip`/`Lfo` and survive.

Nothing is re-applied after the swap and nothing needs to be: the live strip
and LFO state is already what the preserved values describe, and `set_strip`
mirrors the other direction. The earlier behaviour — reset everything — broke
that pairing, because it rewrote the parameter array without re-deriving the
strip coefficients or `strip.out` from it (#43).

A `Sound` load is the opposite and stays so: `load_sound` is a total
replacement of slot, params and strip together.

### Enum dispatch, not trait objects

`enum MachineSlot { BdClassic(..), BdFm(..), SdNatural(..), ... }`, matched in
`tick()`. Memory = largest machine × 8 — a few KB.

### Control-rate pass

Once per 32-frame block: advance LFOs, sum modulation onto parameters, recompute
coefficients only for dirty params. The audio callback stays thin.

### Sound struct

A `Sound` is `{ machine_id, params, strip_params }` — `Copy`, ~100 bytes.
`load_sound(track, &Sound)` at trig time gives sound locks. Pool of 128 is ~13KB.

### Envelopes and filters

- Track amp stage: `AhdEnv` (attack, hold, decay).
- Machine-internal envelopes: `DecayEnv`.
- Track filter: TPT state-variable filter (LP/HP/BP/notch), coefficients
  precomputed at control rate.
- One-pole filters stay inside machines where adequate.

### The gate

A voice can be held for as long as a key is down, and the note-off that ends
it is routed all the way from the wire:

```text
MIDI 0x8n (or 0x9n vel 0) → MidiEvent::NoteOff
  → EngineEvent::NoteOff  (sample-accurate, via TimedQueue)
  → Engine::release_channel → Track::release → Slot::release
```

- `Slot::release` **defaults to a no-op**, and that default is the contract for
  a one-shot voice: a drum hit is not a gate, and a note-off arriving after the
  attack has passed must not shorten it. A voice overrides it only if it can
  actually sustain.
- `AhdEnv` has two hold modes. `Timed` is the original self-timed gesture.
  `Gated` waits for `release()` instead, which is what makes a voice
  sustained.
- **Every gate is watchdogged** (`GATED_MAX_HOLD_S`, 10 s). `is_active` is the
  engine's per-track cost gate, so a held gate keeps a track at full DSP
  price. A note-off that never arrives — a stuck key, a dropped cable, a drum
  grid that has no off state — would otherwise cost full price for the life of
  the device. The watchdog is a backstop for a missing event, not the note
  length; set it well above the longest note you intend to hold.
- A gate also ends when its voice does. If the output falls below the slot's
  silence floor for `SILENCE_BLOCKS`, the note is over and the gate closes with
  it. Without this, a one-shot drum machine triggered with no note-off would
  ring for the full watchdog after every kick.
- `Track::release` deliberately does not touch the strip amp envelope or the
  de-click window. The strip amp is a fixed A-H-D gesture the voice sits
  inside, not a second gate; layering a release on it would double-shape every
  note.

**What the gate does not do:** it does not give the release a *time*. On
Plaits, `modulations.trigger` pings the outer LPG (`voice.cc:241`,
`ProcessPing`) and the LPG then decays on `patch.decay` — dropping the gate
starts the release but does not set its length. For the eight
`already_enveloped` engines the amplitude belongs to the engine outright, and
for `SixOp1`/`2`/`3` the gate *is* the amplitude authority, so those do follow
the key. A parameter-controlled release time is a separate change, and the
dedicated amplitude envelope is the design for it (issue #4).

### Sin table is mandatory

512-entry quarter-wave table with linear interpolation, ~2KB flash, ~10 cycles
per lookup. This is the single highest-leverage optimization and the gate for
scaling beyond 3 voices. Accessed through `fast::sin_turns`.

### Sample-accurate triggers

`TimedEvent { offset, event }` lets hits land at the exact sample inside the
block. `TimedQueue` drains at the top of `process()`. The firmware feeds
arrival-sample offsets from the audio sample counter. `NoteOff` is queued the
same way as `NoteOn` — a release applied between blocks rather than at its
offset would make a held note's length quantise to the block grid in one
direction only.

## Device framework

The repo is structured for multiple devices on a shared framework:

```text
drumsynth/
├── core/                 `device-core` — Rust-only, no_std, no alloc
├── mi-dsp/               vendored MI C++ + Rust FFI wrappers
├── devices/
│   ├── drum/             existing engine crate
│   ├── mi-drum/          Mutable Instruments drum device
│   └── step-synth/       sequenced percussive monosynth (one table, no tracks)
├── render/               host binary with `--device` registry
└── firmware/             one crate, one bin per device
```

A device is one engine crate containing: a machine catalog
(`MachineId`/`MachineSlot`/`MACHINE_INFO`), an engine struct over
`core::Track<YourSlot>`, a default kit, and a `DeviceEngine` impl. The rest
(MIDI router, firmware bin, render harness, bench scaffolding, SendFx)
comes through shared traits.

Static dispatch via the `Slot` trait; `Track<S, N>` monomorphizes. No trait
objects, no allocation.

### Step-synth instrument

A third device, alongside `drum` and `mi-drum`, and the first that is not a
drum machine: one voice, one parameter table for the whole instrument, and an
internal 8-step sequencer with a clock and an effects section. The full
specification, including the control-surface layout, lives in
`docs/step-synth.md`.

Decisions worth recording here because they depart from the drum devices:

- **One table, not tracks.** The drum devices resolve `(group, index)` against
  the machine loaded on the track the MIDI channel selects. This instrument
  has one voice and its parameters are not all the voice's — steps, clock and
  effects belong to the device — so it keeps a single table covering
  everything and dispatches on the flat index. `ParamRoute` is not used.
- **The sequencer is internal**, not external. `DESIGN.md` records
  "Sequencer: external" as settled for the drum devices; that stays true for
  them. The step-synth owns its steps, clock (internal or external MIDI
  clock, 24 PPQN) and transport, and speaks `Start`/`Continue`/`Stop`/
  `Clock` where the drum devices ignore them.
- **`ParamGroup::Seq = 8`** is appended for the step rows. It is deliberately
  not in `ParamGroup::ADDRESSABLE`, which is the eight group buttons of a
  per-track surface; a device with a sequencer addresses its steps by index.
- **The voice has a release with a length**, which the drum devices do not
  (issue #4). `GATE.MODE` switches the amp between a one-shot gesture and a
  gate held for the step's length, with the decay parameter as the release and
  a 10 s watchdog.
- **The master bus has a one-input shaper** (`OUT.*`), distinct from the
  voice's two-input shaper (`SHAPE.*`). A bus has no second signal to offer.
- **The panel is a separate state machine.**
  `render/src/lcxl3/panel.rs` generalises `driver.rs` over both instruments;
  `render/src/lcxl3/step_panel.rs` implements the fixed maps in
  `docs/step-synth.md`, and `render lcxl3 step-synth` runs it. The playhead
  is the one piece of state the panel needs that is not a parameter and has
  no MIDI representation, so the audio thread publishes it on an atomic.

## Mutable Instruments integration

- Vendored into `mi-dsp/vendor/`, not submodules.
- FFI boundary is **block-rate only**; no per-sample `extern` calls.
- C++ objects are placement-new'd into aligned Rust-owned storage; `unsafe` is
  confined to `mi-dsp`.
- Core and device crates stay `#![deny(unsafe_code)]`.
- Wrap one engine, bench `8×` worst case before adding breadth.

### mi-dsp objects must be relocatable

A `PlaitsVoice` holds its scratch buffer in a static pool and its C++
`plaits::Voice` in the struct's own `MaybeUninit`, so it can be `memcpy`'d like
any other value. That is what makes `MiDrumEngine` `Send`, and `Send` is what
the host's `render device mi-drum` needs: cpal hands the engine to the audio
callback thread.

- `plaits::EngineRegistry` stores **offsets from itself**, not cached addresses
  of `Voice`'s member engines. The registry and the engines are members of the
  same object, so the offset survives a translation; an absolute address points
  at wherever the voice used to be. Same 4 bytes per entry as a target pointer,
  so the RAM budget is unchanged. `mi-dsp/src/plaits.rs`'s
  `voice_survives_relocation` test pins it — a reloaded voice renders
  identically after its bytes have been copied and the source moved on.
- `Send` only, never `Sync`: a voice may move, but two threads rendering inside
  one `plaits::Voice` would race, and `stmlib::Random` is a single process-global
  LCG. On target this is moot (one engine, one audio ISR); on the host it is why
  the CoreMIDI callback parses and queues instead of rendering.
- Placement-new (`PlaitsVoice::new_in_place`) is about **stack size**, not
  address stability: 12,304 B × 6 voices is not a stack object. `new()` returns
  by value and, unoptimised, that is a real `memcpy` — safe now, and the reason
  an ordinary constructor is not used to build the engines that matter.

### mi-drum strip rate

MI stage classes are written block-wise (`Process(…, size)`), while the core
strip is per-sample. mi-drum uses a **segment** path: a run of the engine block
between timed-event offsets. The voice stays on its existing `tick()` drip to
preserve 24-sample Plaits phasing against the 32-sample engine block; the strip
is hoisted into per-stage loops over the segment. Same arithmetic in the same
order — bit-identical by construction.

### mi-drum strip lineage

The strip has had three designs. The reasoning is kept because the same
trade-offs recur whenever a new stage is proposed.

1. **Per-stage catalog ("stage substitution").** Each position in a track's
   chain — source, envelope, colour, drive, LFO, send FX — would have been
   independently selectable from a catalog of MI modules. Abandoned after a
   spike: freely selectable stages could not all run on six tracks within the
   cycle budget (two cheap stages already pushed the worst case past the ~70%
   ceiling, and `Resonator` was 10x cheaper as a send than per track), and
   every machine x stage combination is a separate path to bench and to voice.
   Cost was neither bounded nor predictable per track.
2. **Fixed strip with vendored modules.** One chain for every track:
   source -> Warps -> Ripples, with Stages providing 2 LFOs + 2 AD envelopes.
   One code path, bounded cost.
3. **Fixed strip with house modules.** Warps and Stages replaced by
   `core::dsp::shaper::Shaper` and an in-house modulation bus. The vendored
   versions cost roughly 2.5x the cycles and ~124 KB more OCRAM for character
   that could be had more cheaply. See `docs/warps-vendoring.md` for the
   measurements.

The lesson that carries: fix the topology, measure the stage before adopting
it, and prefer a send over a per-track instance when the module allows it.

### mi-drum strip topology

> **Note:** this section still describes design 2 above (Warps + Stages).
> Those modules have been replaced; see the lineage above and issue #10.


Phase 14 was redesigned from a per-track selectable stage catalog to a **fixed
strip**. The mi-drum chain is:

```text
Peaks or Plaits source → Warps → Ripples
                              ↗
                Stages modulation (2 LFOs + 2 AD envelopes)
```

- **6 tracks**: tracks 0–3 run Peaks drum models, tracks 4–5 run Plaits macro-
  oscillators. Eight tracks (4 + 4) was the original Phase 14 shape and does not
  fit — at 4 Stages segments per track the engine is 545,424 B against a 500 KB
  cap, and the send bus is 262,656 B of the 268,560 B non-track overhead, so
  Clouds has nowhere to go. Six is the settled count; 8 is only reachable if
  Peaks tracks drop to 1 LFO + 1 AD.
- **Warps** is the audio-processing stage for every track, used as a
  two-input cross-modulator with a mono result:
  - **Carrier** is the voice, tapped by `AUX`: its main output at 0, Plaits'
    aux output at 1, a crossfade in between. This is a *source* selector and
    not a trim — 20 of the 24 Plaits engines generate their aux from a
    second generator rather than from their main output, measured at 0.92
    and 0.04 correlation with the dry voice at the two ends and -0.005 with
    each other — so it roughly doubles the catalogue without a new engine.
    The exceptions are the three `SixOp` engines, which write the same
    samples to both outputs so the knob is inert on them, and
    `mi-wavetable`, whose aux is its own main output requantised to 1/32 —
    upstream's "lo-fi output", so the knob crossfades towards a bit-crushed
    copy of the voice. A Peaks voice has no aux at all and pins it to 0.
    Default 0, so the shipped sound is unchanged.

    Two consequences worth stating, because neither is obvious from the
    knob:

    - **The note's length is the main output's**, whichever tap is selected.
      The silence gate reads the voice block before the blend. Gating on the
      blended carrier instead leaves a track on `mi-particle` or `mi-modal`
      permanently active, because their aux never falls under the silence
      threshold, and `is_active` is the engine's per-track early-out — six
      tracks that never rest is the cycle budget, bounded only by the
      ten-second gate watchdog. The cost of reading main is an aux tail cut
      when the main output reaches zero first, which both outputs leaving
      through the same LPG keeps to a few blocks.
    - **It converges Warps' two inputs** when `WARP.IN` is also on aux, which
      is the default on a Plaits machine. That is the degenerate case
      `WARP.IN` exists to avoid. Pair a high `AUX` with `WARP.IN` on self or
      the oscillator. The modulator tap itself is unaffected: it reads the
      untouched aux block, not the carrier.
  - **Modulator** is `WARP.IN`, a crossfade between the voice's main output
    and **Plaits' aux output**. Plaits renders two outputs and the slot used
    to discard the second; feeding it here costs nothing and is the patch
    Warps is built for. Handing the same signal to both inputs is degenerate:
    a comparator has nothing to compare, and `ALGORITHM_XFADE` collapses to
    `x * (fade_in + fade_out)`, which makes `WARP.TIM` a trim rather than a
    timbre control and turns `LFO.WRP` / `AD.WRP` into tremolo. A Peaks voice
    has no aux, so a Peaks track stays self-modulated.
  - **Output** is `WARP.OUT`, a crossfade between Warps' main output (the
    cross-modulation) and its aux output, which in this path is the sum of the
    two *saturated inputs* — a drive-only tap.
  - **`WARP.MIX`** then blends the whole stage against the dry voice. Warps
    has no mix control of its own: `Modulator::Process` is 100% wet and
    `channel_drive` only feeds the input saturators, so without this the only
    way to dial Warps back was the `WARP.DRV = 0` bypass detent. Default 0.35.
- **`WARP.DRV` is remapped, not passed through.** Warps' `SaturatingAmplifier`
  computes pre-gain as `0.5·drive` blended towards `24·drive⁵`, with post-gain
  normalising it back, which has two consequences that are invisible in a
  number and very audible in a mix:
  - **`drive = 0` is silence, not clean.** So `WARP.DRV = 0` is a real
    `Modulator::set_bypass` — a bit-transparent copy — and is the only way to
    get an uncoloured section.
  - **The top half of Warps' knob covers 48× of gain.** That is where the
    "gets crazy past halfway" reputation comes from. The parameter is rescaled
    `0.0..1.0` onto Warps' `0.50..1.00` so the knob is strictly monotonic and
    spends its whole travel on the usable part of the curve, with the
    destructive region at the top where you can see it coming.
  - Default is 0.2 — light colour, well clear of the destructive half.
  - Measured across the sweep (`render -- warps`): crest factor falls 7.1 →
    2.6 dB and the high-to-low spectral balance rises 4.3 dB from bypass to
    full drive, which is the saturation signature rather than a level change.
- **Ripples** is implemented in Rust as a multimode SVF (low-pass / band-pass /
  high-pass with FM input). Mutable Instruments Ripples is an analog module,
  so the strip ports `stmlib::Svf` rather than vendoring C++ source. `RIP.FM`
  is audio-rate, self-sourced cutoff modulation — the post-Warps sample
  displaces the cutoff it is about to be filtered by, +/-2 octaves at full
  scale. It shares the cutoff exponent with the two control-rate routes, so it
  costs an add rather than a second `powf`.
- **Stages** provides modulation only: 2 LFOs and 2 AD envelopes per track. The
  hardware module is six *segments*, each with one DAC output, and the vendored
  `stages::SegmentGenerator` models exactly one — so "6 LFOs + 3 AD envelopes"
  is 9 instances per track, not 2. At 4,184 B each that is ~226 KB and ~+63,000
  cycles/block on top of the 2 + 2 that ships. 6 + 3 is a follow-up that needs
  RAM and cycles recovered first.
- Modulation patching is **static** in the first deliverable. The four shipped
  routes are LFO 1 → Ripples cutoff, LFO 2 → Warps timbre, AD 1 → Ripples
  cutoff, AD 2 → Warps timbre. Depth per route is its own parameter.
- **Clouds** lives on the shared send FX bus alongside delay and reverb. Each
  track gets a Clouds send amount. It is not landed yet.
- The parameter slots are reused/reinterpreted for the new modules. The
  "only 8 CC-addressable MOD slots" constraint that shaped the first
  deliverable is gone: NRPN addresses `(LFO, n)` and `(ENV, n)` with no
  width limit, and a device adds a parameter by adding a table row.

`DeviceModel::param_table` is still per-device; because the strip is fixed,
a control surface does not need to relabel knobs when a "stage" changes. The old
`macro_info(&self, stages: StageConfig)` widening is no longer required.

### mi-drum gate

`MiSlot` holds the gate high from note-on to note-off. Before this it set
`modulations.trigger` high for a single 24-sample `VOICE_BLOCK` and low for
the rest of the note, which Plaits reads as a gate *level* as well as an edge
(`voice.cc:143`-`:150`). That starved the three `SixOp` engines, whose FM
operator envelopes rest at exactly zero and only rise while the gate is high:
they emitted digital silence for the whole hit, and three of the 28 machines
in the rendered baseline were exactly `-inf`. Holding the level fixes them and
gives every level-reading engine a note to sustain, while the edge still fires
once because Plaits derives both from the same value with hysteresis.

Once per *level*, though — not once per note, which is the part that was
missed (#41). The trigger input is a Schmitt trigger, armed above 0.3 and
re-armed only below 0.1, so a note-on arriving while the level is still high
produced no edge at all: no `lpg_envelope_.Trigger()`, no internal decay, and
no `TRIGGER_RISING_EDGE`, which on the resonator engines is the strike itself.
`MiSlot` therefore writes one `VOICE_BLOCK` of zero before raising the level
again whenever the voice was last told high. One block is enough because
`trigger_delay_` is a single tap rather than a filter, and the edge that
follows still waits the same five blocks a first hit waits, so a retrigger has
first-hit latency rather than worse.

The condition is "was last told high", not "the gate is open", and the
difference is a second bug. When a one-shot ends itself the silence counter
closes the gate and clears `active` in the same block; the slot then stops
rendering, so the low level that would re-arm the input is never written. A
voice left armed that way is deaf to every note after its first — which is
every Plaits machine driven from a grid that sends no note-offs. For the same
reason the mirror deliberately survives `Slot::reset`: a reset leaves the C++
voice standing, so it cannot clear the delay line it is mirroring.

- Peaks gets real per-sample gate flags instead: `GATE_RISING` on the note-on
  sample, `GATE_HIGH` for the rest of the note, `GATE_FALLING` on the note-off
  sample. The shim translates these to Peaks' own bit values, which are **not**
  stmlib's — see `docs/peaks-vendoring.md`.
- The gate also closes when the voice's own envelope runs out, so a one-shot
  drum model triggered from a grid with no note-off still comes to rest.
- Release is the engine's own, not a cut. Dropping the gate starts Plaits' LPG
  decay and Peaks' gate-processor release.

### mi-drum determinism

`stmlib::Random` is one process-global LCG shared by every Plaits engine, not
one per voice. A render reproduces only from a known seed
(`mi_dsp::seed_random`), and two concurrent renders interleave draws and both
diverge. On target this is harmless today (one engine, fixed track order); a
per-voice generator would require patching vendored code.

The mi-drum baseline is a committed **FNV-1a digest**, not a WAV (`*.wav` is
gitignored). `cargo test` asserts it via `mi_drum_baseline_is_unchanged`. The
redesign invalidated the old 6-track Plaits digest; the 6-track one is pinned.

For most of Phase 14 that digest was decorative, because two vendored voices
read state their `Init` never wrote and the same binary produced a different
result in every process. Both are fixed (see `docs/peaks-vendoring.md` and
`docs/plaits-vendoring.md`), and the digest is meaningful again.

Because that failure mode lived *between* processes, a single green run is
weak evidence: re-run the digest test ~20 times and check every run agrees.
Run the digest test ~20 times and check every run agrees:

```bash
for i in $(seq 1 20); do
  cargo test -q -p render mi_drum_baseline 2>&1 | grep -oE "got 0x[0-9a-f]+"
done | sort | uniq -c
```

No output means every run matched. More than one distinct digest means
something is reading uninitialised memory again. That cross-process loop, with
a bisect on which machine window diverged, is also how the original
uninitialised reads were found.

`devices/mi-drum/tests/slot_reuse.rs` is the
in-process guard — every machine must render identically whether its slot is
clean or has held something else — and
`every_catalogued_engine_makes_sound` still catches a silent engine without
depending on the digest at all.

## step-synth sequencer

The step-synth is the one device that plays itself, and its timing decisions
are kept here because they are the ones a second sequenced device would face
again.

### Transport and clock arrive as MIDI events

`MidiParser` emits `Clock`, `Start`, `Continue` and `Stop` as events, without
disturbing running status — real-time bytes interleave mid-message and always
have. The track-based devices ignore them in `handle_midi`; a device that
sequences itself handles them in its own router. Nothing about the drum
devices' input changed: a byte they used to drop is now an event they discard.

### Two clocks, and only one of them is sample-accurate

Under the internal tempo a step's boundary is computed, so a trigger lands on
the sample it was scheduled for. Under an external clock the boundary *arrives*
— 24 pulses per quarter note, applied between blocks — so the sequencer is
block-accurate and no arithmetic in the engine changes that.

Clock pulses are counted **only** when `CLK.SRC` is external and the transport
is running. A device on its own tempo that also counted pulses would advance
the playhead twice. Free-run wins over the external clock: it is the "play with
nothing driving you" control, and a sequence that both free-runs and waits for
pulses would do neither.

### Windows are scheduled a step ahead

A negative step offset means the step lands *before* its own boundary, and a
sequencer that only looks at the step it is standing on cannot do that — by the
time the playhead arrives the moment has passed. So under the internal clock
the next step's window is scheduled as soon as the current one is entered, and
both windows are live; whichever is due first fires, which is also what makes
an early step interleave correctly with the tail of the previous step's
ratchets. The playhead still moves at the boundary.

Three consequences, all deliberate:

- A step's gate, ratchet and offset are read a step early; pitch, velocity,
  enable and solo are read when the trigger fires, so muting mid-window works.
- A tempo change takes effect from the next step, not mid-step.
- There is no lookahead under an external clock, because the next boundary is
  not known until the pulses arrive. An early offset lands on the boundary.

Ratchets are spaced from the scheduled trigger time rather than from whenever
the last one fired, so one late trigger does not drag the rest of the ratchet
with it. At most one trigger fires per sample; a second one due on the same
sample lands one sample later.

### A stopped sequencer owes nothing

Windows are dropped whenever nothing is driving the sequence. `Continue` then
re-anchors the step it stopped on at the sample it resumes, instead of
replaying every step that went by while the transport was stopped — which would
be a burst of triggers, one per sample, for as long as the stop lasted. A gate
already scheduled still closes on time: stopping the transport stops the
sequence, it does not cut a sounding note off.

A muted step leaves a pending gate alone. Its note is not the one that was
sounding, and a disabled step in the middle of a long gate should not shorten
it. A rewind is the exception and releases: the gate belongs to a step the
playhead is no longer on.

### The two-input shaper is a voice stage

`core::dsp::shaper::Shaper` is a *two-input* stage: it shapes a carrier against
a modulator, and with a silent modulator both of its ring algorithms output
nothing at all. That makes it a poor master effect — a master bus has no second
signal to offer, and a selector pointing at silence is a footgun — and a natural
voice stage, where the two inputs are the two oscillators.

So on step-synth the stage sits at oscillator level, before the mix, the filter
and the VCA. Three consequences follow, all of them the point:

- The modulator is one of the voice's own oscillators, taken after its level
  knob and scaled by the filter envelope. `OSC2.LVL` therefore sets both how
  much OSC2 is in the mix and how hard it modulates, and the modulation follows
  the note instead of running through its tail. `SHAPE.SRC` picks the
  direction; there is no "off" position because `SHAPE.MIX` at zero already is
  one, and bypass is bit-transparent.
- The shaper's harmonics are filtered by the resonant lowpass and enveloped by
  the VCA, so the filter envelope sweeps them. That is the DFAM-shaped result,
  and it is why `DRIVE` — the same row at the same address — now feeds the
  shaper's input gain instead of a `soft_clip` after the filter. The clip stays
  as a limiter at unity, because a resonant filter rings past unity whatever
  went into it.
- The master bus gets a **one-input** stage instead: saturation, folding and
  bitcrushing, none of which needs a second signal. The four `WARP.*` rows are
  repurposed for it rather than deleted, because their `(group, index)`
  addresses are wire ABI; they have never done anything, so nothing audible
  depends on what they meant.

`Shaper` gained a per-sample `tick` for this. A voice that ticks once per
sample alongside a sample-accurate sequencer cannot hand a stage a block, and
the derived control-rate gains moved into `set_parameters` so the per-sample
path does not recompute them — which is what keeps the block path bit-identical
for mi-drum.

### The FX belong to the caller, and the master bus has one clip

`SendFx` is ~256 KB, `SendFx::new()` builds that as a stack local, and the
in-place constructor that avoids it is `unsafe` — which the engine crates deny.
So `StepSynth` does not own its delay and reverb: `process` takes the caller's
`&mut SendFx`, pushes every FX parameter into it at control rate, and leaves the
256 KB with whoever can place it (the host boxes one, the firmware puts one in
`.uninit` OCRAM). The engine stays `no_std`, alloc-free and unsafe-free, and a
caller cannot forget the bus exists.

The chain is: voice → master shaper → delay → reverb → master gain → one soft
clip. Three things about that are decisions rather than consequences:

- The master shaper is an **insert**, not a parallel path: the FX are fed the
  shaped signal, so a delay repeats what the bus sounds like.
- The wet bus **is** clipped before it joins the dry signal, unconditionally,
  as the drum engine does. `FX.DRV` maps `0..1` onto 1..4x of gain into that
  clip; zero is unity gain (the drum engine's default drive), so appending the
  row changes no patch, and clipping is not gated on `drive > 1` because that
  would put a discontinuity under the knob at its first step.
- `is_active()` reports the **instrument**, not the voice: the voice, or a wet
  bus that carried signal above -140 dB in the last block. A caller that stops
  rendering on `is_active` would otherwise cut every tail off.

A synced delay follows the **active** clock — the sequencer's measured pulse
interval under an external one, the `TEMPO` knob otherwise — and its division
halves until it fits the half-second line, never below a 32nd note. A slow tempo
therefore plays a shorter division rather than one that drifts out of time; the
alternative is a longer delay line, which is a memory decision. `DLY.SYNC` and
`DLY.DIV` are appended rather than folded into `DLY.TIME`, because a row that
means two things in two modes is a row a control surface cannot draw.

## Output routing

- `MasterOnly` — stereo master bus, existing behavior, bit-identical host
  renders.
- `Multi` — 8 channels total, 4× PCM5102A breakouts on SAI1's 4 TX data lines.
  Ch 0/1 are master/wet (fixed); ch 2..7 are a per-track-routable pool.
- Per-track `Output`:
  - `Master` (default) — panned stereo sum feeds master, FX sends active.
  - `Channel(n)` — dry mono to channel `n`, removed from master, FX sends 0.
  - `Pair(a,b)` — dry stereo to a pair, removed from master, FX sends 0.
- Tap point is post-strip, post-fader, pre-send.

## Settled decisions

| question | answer |
|---|---|
| Track count | 8, any machine anywhere |
| Parameter surface | normalized 0..1 primary; human units derived internally |
| Machine dispatch | enum, not trait objects |
| Send FX | delay + reverb + Clouds; bench-gated; always advanced per block |
| Sequencer | external (MIDI-driven) on the drum devices; internal to step-synth, which owns its steps, clock and effects in one device-wide parameter table |
| step-synth timing | internal clock is sample-accurate with a one-step lookahead window; an external clock is block-accurate and has no lookahead |
| step-synth shaper | the two-input `core::dsp::shaper` is a voice stage at oscillator level; the master bus gets a one-input stage instead |
| step-synth FX | caller-owned `&mut SendFx`; the engine owns no delay or reverb, so it stays unsafe-free and small |
| step-synth delay sync | follows the active clock; the division halves until it fits the half-second line |
| step-synth FX-bus drive | `FX.DRV` maps 0..1 onto 1..4x into the wet bus's unconditional soft clip, matching the drum engine; zero is unity |
| Note-off | routed end to end; `Slot::release` is a no-op for one-shots |
| Sin table | mandatory, `fast::sin_turns` |
| Sample-accurate triggers | built via `TimedQueue` + `schedule_midi` |
| Transport | USB MIDI device on the Deluge's host port |
| VA machine family | `BridgedT` lives in `dsp/`; BD VA is the first machine |
| Multi-output | 8 channels = 4× PCM5102A on SAI1 TX data lines |
| FX machines (sustained) | gated: note-on opens, note-off releases; bounded by a watchdog |
| Device crate layout | `core` + per-device engine crates |
| Firmware crate layout | one firmware crate, one bin per device |
| Render tool layout | one binary, `--device` flag with device registry |
| MI source | vendored into `mi-dsp/vendor/` |
| MI FFI boundary | block-rate only |
| MI catalog growth | bench-gated; wrap one, measure `8×` before breadth |
| MI drum strip | fixed Warps → Ripples with Stages modulation; segment-based strip |
| Control surface | NRPN `(group, index)`, 14-bit; MIDI channel selects the track |
| Parameter count | per device, not core-wide; ceiling 256 (`MAX_PARAMS`) |
| Flat slot index | internal layout, not an ABI |
| *Macro* | reserved for a later named-combination feature; a knob is a parameter |
| Monome grid surface | removed; recoverable from git history. A surface derives from the parameter table — that property stays |

## Anti-decisions (do not do these)

- Do not use trait objects or dynamic dispatch in the hot path.
- Do not add `std` or `alloc` to engine crates.
- Do not put `unsafe` in `core` or device crates; confine it to `mi-dsp`.
- Do not reintroduce `libm::sinf` into the per-sample audio path.
- Do not renumber `ParamGroup` discriminants or reorder a group's members.
  Those are the wire ABI (see *The control surface is NRPN*). The flat slot
  index is not, and may be reorganised.
- Do not make mi-drum strip changes without the bit-identity gate.

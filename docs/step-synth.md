# Step-synth — a sequenced percussive monosynth

The third instrument in the suite, and the first that is not a drum machine.
One voice in the shape of a Moog DFAM — two oscillators, noise, a resonant
lowpass, a saturator and two envelopes — driven by its own 8-step sequencer,
with a clock and an effects section. It is the instrument the Launch Control
XL 3 is built around.

For the shared rules (`#![no_std]`, no alloc, f32, block size, bit-identity
gates) see `AGENTS.md`. For the device-level decisions that differ from the
drum devices — one flat parameter table for the whole instrument, the
sequencer being internal, the new `ParamGroup::Seq` — see `DESIGN.md`.

## Architecture

```text
StepSynth
 +-- params: [f32; 113]        one table for the whole instrument
 +-- voice: Voice               2 osc + noise -> SVF LP -> shaper -> drive -> VCA
 +-- seq: Sequencer             8 steps, internal or external clock
 +-- (effects not yet wired)    master shaper, delay, reverb live on the params
```

Unlike the drum devices there are no tracks and no machine catalogue: one
voice, one table, one sequencer. `ParamRoute` is not used at all — the
engine dispatches on the flat index, because the rows are not track-routed.

The parameter table is the wire ABI: `(group, index)` over NRPN, exactly as
every other device speaks. `ParamGroup::Seq = 8` was appended for it. The
rows are append-only within a section; `every_row_is_addressable_at_its_own_index`
in `devices/step-synth/src/params.rs` is the guard.

### Sections

| section | flat indices | group |
|---------|--------------|-------|
| synth   | 0..=34       | VOICE / FILTER / SHAPER / LFO / ENV / AMP |
| steps   | 35..=90      | SEQ |
| clock   | 91..=96      | GLOBAL |
| effects | 97..=112     | GLOBAL |

## The voice

```text
OSC1 ─┐
      ├─► mix ─► shaper (osc level) ─► SVF lowpass ─► drive ─► VCA ─► out
OSC2 ─┤          ▲
      │          │ SHAPE.ALG / TIM / MIX / SRC
NOISE ┘          │
  │               │
  └─ FM ─► OSC1 phase
```

- **Oscillators** — sine / triangle / saw / square, polyBLEP on the saw
  and square. OSC1 frequency, OSC2 frequency, DETUNE (±100 cents), FM.AMT
  (up to 1.5 turns of phase), WAVE for each.
- **Mix** — OSC1 / OSC2 / NOISE levels on the faders.
- **Filter** — SVF lowpass, Chamberlin form, cutoff (20 Hz – 12 kHz) and
  resonance.
- **Envelopes** — filter AD (FLT.ATT / FLT.DEC) and VCA AD (VCA.ATT /
  VCA.DEC). `GATE.MODE` (trig / gate) switches both between a one-shot
  gesture and a hold that waits for a note-off, where DEC becomes the
  release. Gated holds carry a 10 s watchdog.
- **Modulation** — `PIT.ENV` (±36 semitones, driven by the filter envelope),
  `ENV.AMT` (±4 octaves of cutoff), LFO 1 and LFO 2 (rate, depth, dest,
  mode), and a slope generator (a falling exponential segment that
  restarts on every gate).
- **Shaper** — two-input, at oscillator level: SRC picks the carrier
  (OSC1 modulated by OSC2, or the reverse), ALG picks crossfade / sine
  fold / analog ring / digital ring, TIM is the timbre, MIX is the
  dry/wet. Zero MIX bypasses the stage bit-transparently.
- **Drive is the shaper's input gain.** `DRIVE` on the synth page feeds
  the oscillator-level shaper (1 + 7× at full scale), and `OUT.DRV` on
  the FX page feeds the master-bus shaper. They are the same control at
  two levels: the voice shaper colours the oscillator pair before the
  filter, the master shaper colours the whole mix on its way out. Both
  stages were added after the original DFAM-shaped design; the voice shaper
  in particular is what makes the oscillator pair a single timbre rather
  than two sources summed.
- **Drive** — input gain into the shaper.

**LFO mode** is the free-run / reset-on-gate choice: reset on gate
restarts the phase on every trigger, which is what locks a sweep to a
sequence step. The LFOs are triangles — `core::dsp::Lfo`'s sine returned
twice its documented amplitude until 2026-12-29, and the voice was written
against the bounded wave. Now that the sine is fixed, switching is a
one-line change and a different sound, not a correction.

## The sequencer

8 steps, each with `PITCH`, `GATE`, `OFFSET`, `VEL`, `ON`, `SOLO` and
`RATCHET`. Per-step:

- **PITCH** — ±36 semitones, one option per semitone.
- **GATE** — 0–100% of the step length (per ratchet, when ratcheting).
- **OFFSET** — bipolar, ±45% of a step. Negative means early; offsets are
  scheduled a step ahead so an early step fires correctly instead of being
  clamped away.
- **VEL** — velocity.
- **ON** — a disabled step is skipped; the clock still advances.
- **SOLO** — any solo silences every step that is not soloed; a disabled
  soloed step stays silent.
- **RATCHET** — 1–8 retriggers evenly across the step.

The playhead is exposed (`playhead()`, `sequencer()`) and `SEQ.RESET`
rewinds it. `SEQ.FREE` runs the sequence without transport.

## The clock

- **Internal** — tempo 40–240 BPM, eight rate divisions (96, 48, 24, 18,
  12, 8, 6, 3 pulses per step; default 12, a 16th note).
- **External** — MIDI clock (24 PPQN). `Start` rewinds and plays,
  `Continue` plays from where it stopped, `Stop` stops. The step length
  under an external clock is estimated from the interval between the last two
  pulses, falling back to the internal tempo until two have arrived.
- **Swing** — up to a third of a step on the off-beat steps.

## Effects and master

- **Master shaper** (OUT.ALG / TIM / DRV / MIX) — a one-input stage on the
  master bus: saturation, fold and bitcrush, with MIX as the bit-transparent
  bypass. It sits at oscillator level for the voice (SHAPE.*) and on the
  master bus for the mix (OUT.*).
- **Delay** — time, feedback, tone, return, plus SYNC and DIV to lock it to
  the clock.
- **Reverb** — predelay, feedback, damping, return.
- **FX.DRV** — drive on the wet (delay + reverb) bus.
- **MASTER** — master level. CC 7 writes here too, so there is one master.

## Control surface

The Launch Control XL 3 has one OLED, 24 encoders, 8 faders, 16 buttons and
transport. The instrument uses **three pages**, switched with Page ▲/▼ or
Track ◀/▶. Column `c` is always the same column on every page; only the
assignment changes.

### Page 1 — sequencer

Column `c` is step `c`.

| control | function |
|---|---|
| knob row 1 | PITCH |
| knob row 2 | GATE |
| knob row 3 | OFFSET |
| faders 1–8 | VELOCITY |
| upper buttons | ENABLE per step |
| lower buttons | SOLO per step |
| Shift + lower button | RATCHET count, cycling 1–8 |
| Play / Record | run / stop (Record reserved for automation) |
| Page ▲/▼ | change page |

### Page 2 — synth

Knobs are the *what*; faders are the *how much / how long*.

| | 1 | 2 | 3 | 4 | 5 | 6 | 7 | 8 |
|---|---|---|---|---|---|---|---|---|
| row 1 | OSC1 FRQ | OSC2 FRQ | DETUNE | FM AMT | OSC1 WAVE | OSC2 WAVE | PIT.ENV | spare |
| row 2 | CUTOFF | RESO | ENV AMT | DRIVE | LFO1 RATE | LFO1 DEPTH | LFO1 DST | LFO1 MODE |
| row 3 | LFO2 RATE | LFO2 DEPTH | LFO2 DST | LFO2 MODE | SLOPE RATE | SLOPE DEPTH | SLOPE DST | GATE MODE |
| faders | OSC1 LVL | OSC2 LVL | NOISE LVL | FLT ATT | FLT DEC | VCA ATT | VCA DEC | PIT.DEC |
| upper buttons | OSC1.WAV | OSC2.WAV | LFO1.DST | LFO1.MODE | LFO2.DST | LFO2.MODE | SLOPE.DST | GATE.MODE |

Discrete rows: waves (4), LFO destinations (4), LFO modes (2), gate mode
(2), pitch (73, ±36 semitones), ratchet (8). The upper buttons cycle the
discrete synth settings one option per press, as a shortcut for the encoders.
Holding Shift swaps the four shaper rows (`SHAPE.ALG · TIM · MIX · SRC`) into
row 3 columns 5–8, where the slope encoders otherwise sit; the slope rows dim
rather than disappear.

### Page 3 — FX and master

One column per section; the master fader at the end.

| | 1 (OUT) | 2 (delay) | 3 (reverb) | 4 (clock) | 5–7 | 8 |
|---|---|---|---|---|---|---|
| knobs | ALG · TIM · DRV · MIX | TIME · FB · TONE · MIX | PRE · FB · DAMP · MIX | TEMPO · SWING · SRC | dark | — |
| faders | OUT.MIX | DLY.MIX | RVB.MIX | FX.DRV | dark | **MASTER** |
| upper buttons | DLY.SYNC | DLY.DIV | CLK.SRC | SEQ.RATE | SEQ.FREE | SEQ.RESET | — | — |

Columns 5–7 are dark and reserved for Clouds and a second effect later.

The clock section (column 4) is where the sequencer's globals live, since
the sequencer page's 24 knobs and 8 faders are spoken for. The six discrete
clock and delay settings that do not fit the three-row encoder grid live on
the upper button row, one option per press; `FX.DRV` takes the otherwise
unused fader under column 4. On every page, Shift + lower button cycles that
step's ratchet count 1–8.

### LEDs and readout

- Encoder LEDs take the colour of their group (as in the drum surface), scaled
  for inactive controls.
- Step buttons show enable/solo state; the playhead is lit on both rows.
- The stationary display (target `35h`, arrangement 3) carries a title and
  the eight names for the row the hand is on. Per-control readout uses
  arrangement 1 (name + text value), not the default 4, because relative
  encoders have no raw value to render.
- **Touch on any control raises its per-control readout**, so the OLED names
  the parameter and shows its value — the panel has no labels, so touch is
  how you find out what a control is. Encoders additionally anchor a turn in
  progress. Faders are not anchored (they have nothing to keep), but they do
  raise a readout while held.

## Panel implementation notes

The panel is a separate I/O-free state machine (no `std`, no `alloc`, fixed
arrays, `f32`), matching `render/src/lcxl3/surface.rs`'s discipline so it
can move to `core` for the firmware later. It reuses `wire.rs` and `driver.rs`
and generalises the driver over a small `Panel` trait (`title`, eight names
for the row in hand, encoder LEDs, two button LED rows, readout for a touched
control), so the existing drum surface keeps its tests.

- **Three pages**, `Page::Sequencer / Synth / Fx` in
  `render/src/lcxl3/step_panel.rs`. Page switching via Page ▲/▼ or
  Track ◀/▶ (CC 103 / 102), which the wire layer decodes as
  `Button::TrackLeft` / `Button::TrackRight`. Play toggles
  `MidiEvent::Start` / `Stop`.
- **Static control maps**: `(page, row, column) → flat param index`, plus
  per-step addressing (`step_param(step, field)`). No table derivation: every
  knob means one thing on every page.
- **Shadow of every parameter**, as in `Surface`: the driver is the only
  writer, so it renders from its own copy and the engine needs no reverse
  channel. Steps are addressed by NRPN like everything else, so the shadow
  tracks the engine through the same `(group, index)` writes. The playhead
  is the one exception — it is published on an atomic by the audio thread.
- **LEDs**: group colours per page (as in `GROUP_COLOURS`, with yellow for
  `SEQ` and white for `GLOBAL`); the playhead is lit on both button rows;
  ratchet count is shown as LED brightness/colour on the lower row when
  Shift is held.
- **Touch**: encoders anchor a turn in progress; faders have nothing to
  anchor but still raise a readout. Touch on encoders arrives on Ch 15 with
  the *relative* index (absolute + 64) while the rows are in relative mode —
  `wire::Control::from_touch_index` accepts both forms.
- **Readout**: arrangement 1 (name + text value), not the default 4, because
  relative encoders have no raw value to render. The controller's temporary
  display targets are faders and encoders only (5–36), so a button-driven
  parameter borrows its column's fader display.
- **Repaint**: rate-limited as in `driver.rs` (10 ms, 12 sends per pass).
  A worst case is a title, eight names and up to forty LED writes; the input
  side has headroom (a fader sweep is ~100 messages and none were dropped),
  the output side is unmeasured.
- **Shift** is a held control (Ch 7 CC 63), not a tap: it turns the lower
  button row into ratchet selection while held, and swaps the shaper rows
  into the Synth page's last four row-3 encoders.

## Not yet built

- Per-step parameter locks (automation recording): `Record` is reserved.
  The storage model is per-step overrides for the synth section (~1 KB), and
  the base-vs-lock editing rule is the open UX question.
- Tie (legato across steps), ratchet configuration beyond a count, a second
  voice, and a Teensy firmware bin.

## Cross-references

- `devices/step-synth/src/params.rs` — the table and its constants.
- `devices/step-synth/src/voice.rs` — the voice.
- `devices/step-synth/src/seq.rs` — the sequencer and clock.
- `render/src/step_synth.rs` — the host audition and `--list`.
- `docs/launch-control-xl3.md` — the controller's wire protocol and the
  capture that settled phase 0.
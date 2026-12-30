# Agent instructions

How to work on the drum engine without breaking it.

## Project layout

```text
drumsynth/
├── core/                 `device-core` crate: DSP, track, params, MIDI parser
├── devices/
│   ├── drum/             `drum-engine` crate: Rust drum machines
│   ├── mi-drum/          `mi-drum-engine` crate: Peaks + Plaits MI device
│   └── step-synth/       `step-synth-engine` crate: sequenced monosynth
├── mi-dsp/               vendored Mutable Instruments C++ + FFI wrappers
├── render/               host binary: WAV render, sweeps, device registry
├── firmware/             Teensy 4.1 firmware (excluded from workspace)
│   ├── src/bin/bench.rs       drum cycle bench
│   ├── src/bin/mi-bench.rs    mi-drum cycle bench
│   ├── src/bin/drum.rs        drum firmware
│   └── src/bin/mi-drum.rs     mi-drum firmware
├── tools/
│   ├── benchloop.py      closed-loop build/flash/capture/diff harness
│   └── checkasm.sh       instruction census
├── BENCHMARKS.md         how to measure and gate changes
└── DESIGN.md             long-lived architecture decisions
```

## Build and test

```bash
# host tests — run these first.
#
# Use --all-features. The `live` feature (render: device mode, monitor) is
# off by default, and a plain `cargo test` does not compile its code — it
# has silently broken before.
cargo test --workspace --all-features

# host render
cargo run -p render -- render
cargo run -p render -- sweep <machine> <param> --from 0.1 --to 0.8 --steps 12

# mi-drum baseline test (digest gate)
cargo test -p render mi_drum_baseline_is_unchanged

# cross-compile (catches std/alloc leakage)
cargo build -p device-core --target thumbv7em-none-eabihf
cargo build -p drum-engine --target thumbv7em-none-eabihf
cargo build -p mi-drum-engine --target thumbv7em-none-eabihf

# firmware benches (requires Teensy and toolchain)
cd firmware
cargo build --release --bin bench --features autoboot
cargo build --release --bin mi-bench --features mi-drum,autoboot
```

`firmware/` is excluded from the workspace. Always build it from inside
`firmware/`, not with `--manifest-path` from the root, or it will build for the
host and fail in `bsp::rt`.

## Hard constraints

- Engine crates (`core`, `drum-engine`, `mi-drum-engine`) are `#![no_std]` and
  have no `alloc`. No `Vec`, `Box`, `String`, or panicking allocations in the
  audio path.
- Everything in the engine is `f32`; block size is compile-time constant.
- No `unsafe` in `core` or device crates. `unsafe` is allowed only inside
  `mi-dsp`.
- Do not renumber `ParamGroup` discriminants, and do not insert a parameter
  earlier within an existing group. `(group, index)` is the NRPN wire ABI.
  Appending a row to a group is free; appending to a *different* group does
  not move anything. The flat slot index is **not** an ABI — the CC map that
  made it one is gone (#1 phase F) — so the flat layout may be reorganised.
- Do not reintroduce `libm::sinf` into the per-sample audio path. Use
  `fast::sin_turns`.

## Before changing anything

1. Read `DESIGN.md` for the decision this touches.
2. Read `BENCHMARKS.md` if the change affects the hot path, adds a machine, or
   adds an MI stage.
3. Run `cargo test --workspace --all-features`.
4. For mi-drum changes, run the baseline test.

## Bit-identity gates

- `drum-engine`: host renders should stay bit-identical to `out.baseline.wav`
  for unchanged code paths.
- `mi-drum`: `mi_drum_baseline_is_unchanged` in `render` tests a committed
  FNV-1a digest. If a change is intentional, re-pin the digest and commit the
  new value; do not silently move it.
- `step-synth`: `step_synth::tests::demo_render_is_unchanged` in `render` pins
  an FNV-1a digest of the four-pass demo, sequencer included. Same rule: re-pin
  deliberately, never silently. The engine has no outside-seeded RNG, so the
  digest is stable across processes — check that with the 20-run loop in the
  test's doc comment before trusting a re-pin.

## Adding a machine (drum device)

1. Add module under `devices/drum/src/machines/`.
2. Add variant to `MachineId` and `MachineSlot` in `devices/drum/src/machines/mod.rs`.
3. Add `MachineInfo` row to `MACHINE_INFO` (append, do not insert).
4. Give every row a `ParamGroup` (the `mi()` helper requires it) and a
   `ParamKind` if it is not a plain continuous sweep. A wrong group means
   the parameter has no reachable NRPN address.
5. Add tests: silent-until-struck, velocity-scales, decays-to-silence,
   extreme-params-do-not-produce-nans.
6. Update renderer `MachineArg` if needed.
7. Add a bench scenario if the voice is heavy or unusual.

## Changing the mi-drum strip

Gate against the committed baseline digest. Do not touch the core strip or the
drum device's determinism contract. Active work is tracked in GitHub issues;
see `DESIGN.md` for the settled strip topology.

## Common commands

```bash
# clippy
cargo clippy --all-targets

# format
cargo fmt

# render mi-drum to listen to the baseline
cargo run -p render -- mi-drum

# cycle bench (hardware required)
tools/benchloop.py --bin bench --label my-change --baseline baseline

# instruction census
tools/checkasm.sh
```

## When in doubt

- Keep changes minimal.
- Prefer additive changes; never reorder a group's members or machine enum
  indices.
- Ask before adding dependencies, especially anything that pulls in `std` or
  `alloc`.
- If a change affects cycles or memory on Teensy, it must be bench-gated before
  merging.

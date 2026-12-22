# Build Intentions — Deviant Multimedia Engine™

Recorded 2026-12-19 at Sonja's direction. These intentions bind every
future batch in this repo and every host integration. They exist so
capabilities are never built as dead ends.

## What this engine is

The Deviant Multimedia Engine is the hands to Lumi-Core's brain.
Lumi-Core analyses and decides: spectrum, loudness/quality
measurement, BPM/clock, musical key, auto-EQ curves, DJ mix plans.
This engine applies and executes: EQ/gain application, crossfade +
tempo-adjust execution, upscaling, and bit-perfect output on the
target platforms (Linux / PipeWire and Android going forward; the
WASAPI backend is legacy Windows reference).

## Host-integration rule (the point of this file)

When a host app integrates the Deviant Multimedia Engine (or
Lumi-Core through it), the integration MUST ship real settings and
controls for every execution capability it wires up, where prudent
for that app:

- input and output selection: which input the engine is executing
  on, and an output/backend picker (device, backend, exclusive or
  shared behaviour) for whichever outputs the host supports,
- MIDI clock controls where the host supports MIDI: clock source
  selection, start/stop/continue behaviour, and a visible sync
  state — MIDI must have actual usefulness, not a connected-but-dead
  port,
- the manual overrides next to the automatic features: manual gain
  beside automatic gain/EQ, crossfade length and curve beside
  automatic DJ plans, tempo-adjust amount beside automatic
  beatmatching, upscale on/off and strength beside automatic quality
  upgrade,
- visible state for what the engine is actually doing: which plan or
  curve is applied, whether DSP is active, what the output format
  really is — never a badge or a toggle that claims more than the
  engine can prove (this engine's capabilities reporting is honest
  by design, and hosts must surface it, not paper over it).

An engine capability with no control surface in the host is a dead
capability. Do not ship integrations that leave EQ, crossfade,
upscaling, an output, or MIDI connected to nothing.

## The seam serves the controls

The bolt-on seam in this repo (EQ / gain / mix-plan commands and the
capabilities JSON) must expose its state in a form hosts can build
controls against: what is stored, what is valid, what is actually
active. A capability that cannot be queried cannot be controlled,
and must not be added to the seam until it can be.

## Controls follow the house rules

Every such control follows Sonja's standing SOPs: Sensory Suite
accessibility (typed colour-blind palettes incl. achromatopsia),
fast custom tooltips (~500 ms, plain language, global off switch),
settings triable in place with live preview, large resizable
scrollbars, and the no-cover rule (nothing fixed or floating may
cover a control at any viewport).

## Order of consumers (locked)

DeviantScope first (post-publish upgrade only — the submitted build
is untouched), then Lumi-Dancer (phone, tablet, desktop), then Flow
desktop + Flow Android last, after the engine is proven. The
matching intentions live in `musclehed03/Lumi-Core-Engine`,
`docs/HOST-INTEGRATION-INTENTIONS.md`, and in each host repo's
`docs/BUILD-INTENTIONS.md`.

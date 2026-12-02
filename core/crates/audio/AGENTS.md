# `core/crates/audio/`

Audio (Phase 7): the console's audio processors in software.

The map of this crate: what each file owns and where its tests are. A PR that adds, moves or removes
a path in this crate updates this file. The Core's rules and how to build and test it are in the
root [AGENTS.md](../../../AGENTS.md).

## Owns

XMA2, the console's hardware audio codec, decoded on the CPU (`xma.rs`): packets and their headers, frames walked across packets and other streams' packets, the WMA Pro frame decoder (FFmpeg's, as VIctory-NVIDIA ported it), a decoder's carried overlap so one voice's buffers go on from each other, and the bitstream tables (`xma/tables.rs`). Its entry points allocate under `Owner::Audio`. Still to come: the APU heap, SHAPE contexts and the audio coprocessor (`acphal`), the SHAPE units and output, Opus (`xapu`) and the DSP (`chad`).

## Tests

beside each file. Ignored ones need files outside the repository: `XSEMU_XMA_REFERENCE=<dir>` (`mono`/`stereo` `.xmadata` and `.ref`, a reference decoder's 16-bit PCM) for `matches_a_reference_decoder`, `XSEMU_XMA_STREAMS=<dir>` for `walks_saved_streams`; two are benchmarks.

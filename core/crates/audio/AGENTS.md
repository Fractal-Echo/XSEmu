# `core/crates/audio/`

Audio (Phase 7): the console's audio hardware in software.

The map of this crate: what each file owns and where its tests are. A PR that adds, moves or removes
a path in this crate updates this file. The Core's rules and how to build and test it are in the
root [AGENTS.md](../../../AGENTS.md).

## Owns

`acphal`, the console's audio hardware, as the title's imports reach it (`exports()` in `lib.rs`). The APU heap (`heap.rs`): one per process, made by `ApuCreateHeap` or with the console's defaults by the first APU or ACP call; a cached and a non-cached part, each reserved and committed whole and charged to `Owner::Audio`, given out first fit; an APU address is its part's base plus the offset, the base agreeing with the address in its low 24 bits so a block is aligned in both (up to 16 MiB; larger alignments are refused); `ApuAlloc`, `ApuFree`, the two maps, `ApuIsVirtualAddressValid` and `ApuHeapGetState` with the console's argument checks and errors. SHAPE's context arrays (`shape.rs`): one per kind, from the non-cached part, read and written word by word by the title and the Core. The audio coprocessor (`acp.rs`): `AcpHalCreate`'s `IAcpHal` (connect, disconnect, submit, pop a message, count, release), queues with room in the cached part, its thread `audio.acp` on the console's audio clock (128 samples at 48 kHz) posting `AUDIO_FRAME_START`, running commands at the frame they ask for, setting notification words and posting `COMMAND_COMPLETED` and `ERROR`; message registration and the XMA context updates (by mask, by read buffer, by entry, the write buffer's read offset) are carried out, everything else stops the title by name when it is submitted (`unimplemented` in `lib.rs`, or the executable's trap hook in `kernel.traps = log`); its counters and the heap's use as lines for the overlay and the log (`status()`). The ABI as values (`abi.rs`): errors, flags, commands and their data sizes, messages, the structures' sizes and offsets, the context kinds with their sizes and most counts, and the XMA context's fields with their update mask bits. XMA2 decoded on the CPU (`xma.rs`): packets and their headers, frames walked across packets and other streams' packets, the WMA Pro frame decoder (FFmpeg's, as VIctory-NVIDIA ported it), a decoder's carried overlap so one voice's buffers go on from each other, and the bitstream tables (`xma/tables.rs`); its entry points allocate under `Owner::Audio`. Still to come: XMA contexts decoding (enable and disable), the SHAPE units and flowgraphs with output, Opus (`xapu`) and the DSP (`chad`).

## Tests

beside each file; on Linux the heap's parts are plain allocations, on Windows `Region`s. Ignored ones need files outside the repository: `XSEMU_XMA_REFERENCE=<dir>` (`mono`/`stereo` `.xmadata` and `.ref`, a reference decoder's 16-bit PCM) for `matches_a_reference_decoder`, `XSEMU_XMA_STREAMS=<dir>` for `walks_saved_streams`; two are benchmarks.

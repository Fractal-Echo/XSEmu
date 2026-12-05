# `core/crates/loader/`

Title loading: the package, PE images, relocations, imports, TLS, exports and the import census.

The map of this crate: what each file owns and where its tests are. A PR that adds, moves or removes
a path in this crate updates this file. The Core's rules and how to build and test it are in the
root [AGENTS.md](../../../AGENTS.md).

## Owns

Title loading (Phase 2): the package folder and its `MicrosoftGame.config` (`package.rs`, read the way the launcher reads it, with the title memory mode it asks of each console and the name its folders in the sandbox take, `folder_id`), PE32+ headers and layout (`pe.rs`), relocations (`reloc.rs`), import and delay-import tables (`imports.rs`), the TLS directory and the loads of the thread's TLS array in an image's code, found by decoding each code section (`tls.rs`), the export directory with forwarders (`exports.rs`), the import census (`census.rs`), `load` in two halves, `lay_out` and `Laid::bind`, and the `Resolver` trait the kernel implements (`lib.rs`), reserving an image's range and mapping it into this process, staged so its exports are known before its imports are bound, with section protections and its unwind table, and which mapped image holds an address (`image_holding`) (`map.rs`, Windows)

## Tests

beside each file; `testpe.rs` builds the synthetic image (feature `testpe` for other crates' tests)

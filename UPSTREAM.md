# Upstream

XSEmu has no upstream in the tree today. It is the launcher (`launcher/`) and, once it lands, the new
XSEmu Core, rebuilt from scratch in `core/` as a general Xbox Series → Windows translation layer.

Two earlier Cores came from other projects. Both were removed on 2026-12-02 (`Remove the VIctory-based
core and the XCL core`); the history keeps them, and `987651c` is the last commit of `main` that has
both:

| Was | Came from | Where to find it |
|---|---|---|
| The legacy Core, `crates/xcl` (with `xcl-bcpack`, `xcl-dxil`, `xcl-cgbj`, `xcl-dlss-shim`, the root Cargo workspace, `tests/`) | [XCL](https://github.com/xcl-dev/xcl) at [`f311ca5`](https://github.com/xcl-dev/xcl/tree/f311ca5b969ce2e7303495ccd12c1eed74668383), with general fixes merged from XCL's `main` | `git show 987651c:UPSTREAM.md` (XCL's own README), `git show 987651c:HANDOFF.md` (its status notes) |
| XSEmu Core, `core/` | [VIctory-NVIDIA](https://git.gtahub.st/github/trustno1-coder--VIctory-NVIDIA) at `v2026.11.29.04` (its GitHub repository is under a DMCA block; this is its copy on the community mirror), imported as a subtree with its history; the project continues as [Darner](https://git.gtahub.st/TrustNo1/Darner) | `git show 987651c:core/README.md`; the import commit's second parent is upstream's tag |

Their third-party entries left `THIRD_PARTY.md` with the code (`git show 987651c:THIRD_PARTY.md`).
Credit for the loader, the runtime shims, the recompiler and the test suite of the legacy Core goes
to ivall and the XCL contributors; credit for VIctory-NVIDIA goes to its authors.

The launcher runs both projects' successors as runners: Darner is a curated runner, and so are other
VIctory forks. They are separate programs fetched on the player's PC, never part of this repository
(`THIRD_PARTY.md`, "Launcher runner").

When the new Core takes code from another project, its source, licence and provenance go into
`THIRD_PARTY.md` and the file's header, and a section here says how to pull a later version.

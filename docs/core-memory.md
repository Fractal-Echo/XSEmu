# The XSEmu Core's memory: what it pages out, and what spills

The XSEmu Core (VIctory-NVIDIA) holds a host copy of every title texture a frame uses, and a
committed host copy takes the card's memory from the moment it is made. The title believes it has
more than the card has — its budget is patched up to the console's 13 312 MiB against a 10 GB card
— so Windows pages memory out on its own when the total passes what the card has: it picks the
victim, at a moment of its own choosing, and the frame that wanted the memory is the one that
waits.

`core/crates/victory-gpu/src/vram.rs` gives that decision to the layer. D3D12 keeps what it pages
out, so paging a texture back costs a `MakeResident` (or a fault), never another upload.

## Defaults

On by default: `VICTORY_RAM_LADDER`, `VICTORY_VRAM_EVICT` and `VICTORY_VRAM_BUDGET` (`=0` turns each
off). Off by default and kept as switches: `VICTORY_GUEST_IN_PLACE` and `VICTORY_INPLACE`. This
set comes from four PC runs of a58775ed (ZOR-714, 2026-11-30). Each run was 180 s in the world,
Series S, 2560x1440 with DLSS quality, a warm cache, and `VICTORY_CARD_METER_PIPELINES` off. Each
row adds its switches to the row above:

| Run | Switches | Median frame | p95 | Frames over 100 ms | Card time a frame (p95) |
|---|---|---|---|---|---|
| 1 | `VICTORY_RAM_LADDER=1` | 47.7 ms (21.0 fps) | 59.7 | 173 of 3,432 | 28.9 (34.1) |
| 2 | + `VICTORY_VRAM_EVICT=1`, `VICTORY_VRAM_BUDGET=1` | 47.6 ms (21.0 fps) | 60.0 | 180 of 3,433 | 28.7 (32.7) |
| 3 | + `VICTORY_GUEST_IN_PLACE=1` | 50.0 ms (20.0 fps) | 69.0 | 187 of 3,278 | 35.1 (47.4) |
| 4 | + `VICTORY_INPLACE=2` | 79.3 ms (12.6 fps) | 92.2 | 451 of 1,825 | 80.2 (174.6) |

Shared-memory creations were 0 in all four runs, and resident memory was the same (19.4–20.1 GB
median). The in-place windows (run 3) cost 6.4 ms of card time and saved no measurable memory. The
title buffers in place (run 4, 113 buffers, 142 MB) slowed two compute passes because the card read
them across the bus: 3cf39f44 went from 0.39 to 8.60 ms and 0709e835 from 0.56 to 6.12 ms.

## Switches

Read once, at the first host texture.

| Variable | What it does |
|---|---|
| `VICTORY_VRAM_EVICT` (on; `=0` off) | Pages out the coldest host copies for an allocation that needs room, and again when the card refuses one (`E_OUTOFMEMORY`). The card is always asked first; only a creation it refuses (`E_OUTOFMEMORY`) is made in the PC's shared memory instead (`D3D12_HEAP_TYPE_CUSTOM`, `D3D12_MEMORY_POOL_L0`). |
| `VICTORY_VRAM_BUDGET` (on; `=0` off) | A pass over the card's budget once a second, whether or not anything is allocated. Three passes in a row that are undone stand it down for 15 s. |
| `VICTORY_VRAM_HIGH_PCT` (90) | Where a pass starts, as a whole percent of the card's budget. Also the share above which an allocation is not made on the card when the card cannot take it. |
| `VICTORY_VRAM_LOW_PCT` | Where a pass stops: 85 for the once-a-second pass, 80 for the pass an allocation asks for. A value that is not 1 to 100, or a low that is not below the high, is refused and the defaults are used. |
| `VICTORY_VRAM_BUDGET_MB` | Caps the budget both measure against, as before (it was already read by `Host::video_memory`). |
| `VICTORY_SLOT_EVICT_FOR_ROOM` (on in `victory play`; `--set VICTORY_SLOT_EVICT_FOR_ROOM=0` off; needs `VICTORY_SLOT_EVICT=1`) | While the texture pass holds textures back for room, frees about as many bytes of textures as it held back (at most `VICTORY_SLOT_EVICT_MB` a sweep), even when the card is under slot eviction's own 85% line. Without it, eviction waited for that line, which leaves out what is kept for render targets and buffer copies, so it never started while the pass refused textures. It frees only textures no shader marked and no draw's table showed for `VICTORY_SLOT_EVICT_FOR_ROOM_IDLE_MS` (10,000), the biggest first, and a texture that came back is not freed again for `VICTORY_SLOT_EVICT_FOR_ROOM_PROTECT_MS` (180,000). The 5 s line `textures let go for textures held back for room` reports what it asked for and freed. |

## The PC's own memory: the ladder

`core/crates/victory-gpu/src/ram.rs`, on by default.

| Variable | What it does |
|---|---|
| `VICTORY_RAM_LADDER` (on; `=0` off) | Shortens the idle bound the texture sweep uses, by free physical RAM: memory unused for 300 s may go with 12 GiB or more free, 10 s from 4 GiB, 5 s from 2 GiB, 2 s below. Upload chunks and pooled copy sources (scratch that is made again when needed) are let go under 4 GiB free, at most once per rung's bound. |

What is paged out is a host copy of a title texture that nothing asked for in three frames and
a second (an allocation asking for room) or four frames and one and a half seconds (the
pass), plain textures before render targets, depth textures and unordered-access ones, the bigger
before the smaller. Heaps and buffers the layer makes for itself are not tracked, so a run under
pressure relieves the texture half.

## What a run says

Every line a run needs is already in its log; these are this module's:

- `card memory: paged out host copies nothing asked for; N MB of the card's own in use of a budget
  of M MB` — one round that moved memory (at most one every 5 s, the first at once). `pass=true`
  for the once-a-second pass.
- `card memory: the card would not take memory, which is made in the PC's shared memory instead
  (VICTORY_VRAM_EVICT)` — a spill, with its size, the first four only.
- `card memory pass: the card's own memory is over its high water mark and nothing was cold enough
  to page out` — the pass is pressed and has nothing to take (at most one every 15 s).
- `card memory pass: less than 80% of what the last pass paged out is still out (a submission
  makes resident what it uses); no pass for a while` — the pass is not helping; it stands down 15 s.
- `memory ladder (VICTORY_RAM_LADDER): N MB of scratch upload buffers let go; M MB of RAM free, so
  memory unused for S s may go` — a rung that freed scratch (first, then every tenth).
- `memory ladder (VICTORY_RAM_LADDER), since the start: F scratch frees (N MB); memory unused for
  S s may go now` — with the rest of the run's memory line.

- `card memory under the layer's own budget (VICTORY_VRAM_EVICT, VICTORY_VRAM_BUDGET), since the
  start: N host copies paged out (X MB), M paged in, S creations in shared memory (Y MB), P passes
  that moved memory, U undone, R refused back on the card` — with the rest of the run's memory
  line (`memory now: committed … MB, the card's own … MB in use of a budget of … MB, the PC's
  shared with the card … MB in use`).
- `upload memory: W MB write-combined, by allocation …(B MB in N of exactly a pool block)… | the
  pools' blocks: upload …, shared …, texture staging … | kept with no list holding them: scratch
  chunks …, copy sources … | … | write-combined outside the upload and staging blocks: R MB | texture
  blocks T (… MB, … MB free, … MB held by textures), host textures alive …; the card's own … MB in use
  of … MB, the PC's shared with the card … MB in use` — every five
  seconds, after `process memory:`, in every build. It sets the census's write-combined memory (the
  driver's upload heaps) beside what the layer's pools and spares say they hold. R is what lies
  outside the upload-buffer and texture-staging pools' blocks: upload buffers of their own (scratch
  chunks, copy sources, list uploads, which the line counts beside it) and whatever the driver
  keeps.

`VICTORY_RAM_TRIM` and `VICTORY_WORKING_SET_TRIM_S` were removed. Neither could tell a page in use
from one that was not: in the PC run of `1369b913` the working set went from 1,638 MB to 146 MB,
came back through page faults with 1-2 s stalls, and available memory did not rise. Windows trims a
short process's working set by age on its own.

## What to compare

A run with the switches on is compared with the same run without them:

- peak of the card's own memory in use, and of the PC's shared memory, against their budgets
  (`memory now` and `video memory as the system counts it`);
- process committed and resident bytes;
- frames: median, p95 and the slowest frames, and whether the world is reached at the same time;
- how many host copies were paged out and paged in, and whether any creation spilled.

A pass whose memory comes back every time is a pass on what the title still uses: the counters
show it (`passes undone`, `refused back on the card`), and the switches can be turned down
(`VICTORY_VRAM_LOW_PCT`) rather than off.

## The title's memory in place (`VICTORY_GUEST_IN_PLACE`)

Measured on the PC (see Defaults), both cost frames: the windows 6.4 ms of card time a frame,
title buffers in place another 45 ms. Leave them off outside experiments.

`VICTORY_GUEST_IN_PLACE=1` (off by default) lets the GPU read the title's memory where the title
keeps it, as the legacy Core does (`crates/xcl/src/gpu/uma.rs`), instead of through host copies.
It turns on the base's own in-place paths, each of which still wins when set on its own:

- `VICTORY_INPLACE=2`: windows of title memory and title buffers in private memory. Under late
  wait (the relay turns it on by default) `VICTORY_GUEST_IN_PLACE` alone takes level 1, windows
  only; set `VICTORY_INPLACE=2` to place title buffers there too. A list whose shaders write
  title memory in place then declares those ranges to the flights, as a copy declares its writes,
  so a step of the layer that reads them waits for the flight. The port's 32-bit graphics heap
  keeps its own rule and declares nothing. A title buffer is placed instead of copied when its copy
  would have only the PC's side: below `VICTORY_CARD_BUFFERS_MIN_KB`, or once the card sides fill
  their room (`VICTORY_CARD_BUFFERS_MB`, 18% of the budget on a 10 GB card).
- renderer port 1 (`VICTORY_PORT_CONSTANTS=1`) on every adapter (it is off by default on Ampere,
  the RTX 30 series), and for view memory at every address instead of the 32-bit graphics heap
  alone.

Everything in place together stays within `VICTORY_INPLACE_MB` (4096), counting every region the
port opens whole: opening memory as a heap locks its pages into the PC's memory.

What it costs: the card reads that memory across the bus. The legacy Core measured imported pages
8-22x slower for GPU loads and atomics on NVIDIA. So a run is read for both:

- `guest memory in place (VICTORY_GUEST_IN_PLACE): N windows (A MB) and M title buffers (B MB)
  read by the card where the title keeps them; still copied: C host copies of title memory (D MB);
  the PC's shared with the card S MB, the card's own V MB of a budget of W MB, committed P MB; the
  card's time per frame: X ms in the title's lists, Y ms bringing copies up to date, Z ms comparing
  them` — every frame-rate line;
- `title memory in place: …` and `renderer port 1: …` — what each path opened and turned down;
- with `VICTORY_CARD_METER_PIPELINES=1`, the card's time by pass, every 256 frames: which passes
  the slower reads cost.

Compare a run with it against the same run without: host copies and shared memory should fall;
the title's lists' card time is what the frames pay for it.

## Direct: the title's own pages instead of a copy (`VICTORY_DIRECT`)

On unless the variable is exactly `0` (`crate::toggled!`). A title buffer whose copy has shown,
refresh after refresh, that the title writes it only after the submissions that read it have run on
the card is placed in the title's own pages (`inplace::place_proven`: a cross-adapter UAV buffer over
private pages, `OpenExistingHeapFromAddress1`, or over one run of a committed section of the page
pool), and from then on it has no copy, no write watch, no refresh and no copy-back. Write-combined
title pages are placed too (`private_whole` accepts `PAGE_WRITECOMBINE`): the console's "garlic"
memory.

Why it costs the card nothing, measured on the PC (2026-12-01, `host::bus`'s probe, 256 MiB, GB/s a
shader read): a host copy reads at 10.9 and the title's own pages at 13.0, and 10.9 while the CPU
writes them at the same time. The card already read every buffer copy over PCIe; the copy was CPU
time only.

What may be placed is the console's contract, not a size: the card reads title memory when it runs,
so a buffer the title rewrites before the submission that reads it has run must keep a copy made at
the submission, or the card reads the next draw's bytes. Run 64 placed buffers at their first use
(the size rule) and a face's skin came out streaked; run 65 (`=0`) and the reference were clean. So
nothing is placed at a first use. Each page of a copy notes the host fence value of the last
submission sent whose refreshes held it (`Shadow::read_in`, as the submission is sent, next to the
page's `copied` stamp). When a refresh finds pages the title wrote since the copy last took them,
each page's own last reader took its bytes before that write; if that submission has not run on the
card yet, the title wrote memory a submission in the air reads, and the copy is a record: it keeps
its copy (`Shadow::judge`, `RECORD`). Per page, not per copy: in a ring the card reads one part
while the title fills another, and that is no record. A record is on probation again after 32 frames
running with no page written in the air (`RECORD_EXPIRY`: a record caught one frame in two passes
32 clean frames once in 4e9 tries, one caught one frame in five once in 1,300, and 8 more frames of
probation follow). A copy written in 8 frames running (`PROBATION`) with no page in the air, that no
shader writes and that is not mapped on the card, is proven, and the next ask for it gets the
title's pages in its place (`shadow::promoted`, a title buffer's or a window's outside buffers); what
holds the copy (a list, a slot) keeps it until it lets go. Running: a frame without a write starts
the count again, so memory written now and then and read many times a frame (a streamed mesh) keeps
its copy, and its card side. A copy with a card side keeps it too, and is never
proven, unless `VICTORY_DIRECT_CARDED=1`: the card reads it there at 608 GB/s against 13 in the title's pages, so the
one send up a frame is paid back from the second read a frame on. A buffer the title never writes keeps its copy too:
it costs nothing a frame. Once placed, memory is not watched; a title that changes how it writes it
after its probation is the rule's one assumption.

The title's page pool (`victory-hle` xmem) is made of committed sections under the switch
(`inplace::commit_for_section`, which asks the system's commit before it takes it): D3D12 opens a
committed section as a heap and refuses a reserved one, so a run of pool pages can be placed by the
same rule, within the 4 GiB `VICTORY_INPLACE_MB` ceiling, with the heap the section itself and not a
view of it, so the title keeps its own views free to unmap and re-protect. One heap is kept to a
section, and both go when the section does. `VICTORY_DIRECT=0` leaves the pool reserved as before.

The kernel's write watch is asked once for a submission (`watch::ask_once`), at its own point: the
ranges the submission's lists refresh are asked of the kernel together; a placed buffer is not
watched, so its ranges leave the asking. Under the switch the ranges that are wholly views of the
title's sections are left out of that asking (`watch::only_views`): the kernel cannot watch them, so
it refused the run that held one and the run was then split down to single pieces, a refused
`GetWriteWatch` each; their writes come from the read-only guards, as before (per range, at the
refresh that reads it, so a write made while a submission is prepared is still copied for it).

The line `VICTORY_DIRECT, the title's written bytes the refreshes copied per frame` splits what is
still copied by what the title does with it: pages written while their own reader was on the card,
the rest of such copies and of copies another part of which was being read (records by the copy-wide
rule), copies that are records from before, proven, on probation; of them windows, copies with a
card side, views of sections. It gives the time and pages a frame spent noting each page's reader,
and counts records, records on probation again, proven and placed copies since the start.
`VICTORY_INPLACE` keeps its own meaning when set (1 windows, 2 windows and buffers). The line
`title memory in place: … title buffers N MB` says what was placed; the refreshes line says what
copying is left.

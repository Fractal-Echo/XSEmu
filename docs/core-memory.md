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
| `VICTORY_STAGING_AFTER_UPLOAD` (on; `=0` off) | Lets a title texture's staging bytes (its detiled copy in the PC's upload memory) go once its host copy holds them: uploaded and clean, no list that recorded a copy from them still to be reset, the submission whose prelude copied from them finished, and no detiling into them for 1 s and 4 frames. The once-a-second sweep does it; the piece goes back to the staging pool, and emptied blocks past the two spare ones are released. The texture keeps its staging state, so the check at each submission still tells it unchanged (write watch, guards, digest of title memory) without the bytes; a texture that changed takes a new piece for the detiling it needed anyway. Textures made level by level and those detiled on the card keep their bytes. Off: kept until the texture is idle (10 s), as before. The line `texture staging let go after its upload` (first sweep, then every 60th) gives bytes let go, bytes made again and live staging. |
| `VICTORY_CONTAINERS_LEAN` (on; `=0` off; read once, at the first shader container) | Writes each shader container that is not a compute program's to a temporary file at creation (deleted when the process ends) and keeps only its hash, length and place in the file. The first pipeline that needs it reads it back, checked against the hash, and keeps it in memory. Run 81 kept 19,126 containers (188 MB) and translated 2,704 of them. Compute programs' containers stay in memory, because every creation of their pipelines reads them again. `=0` keeps every container in memory, as before. |
| `VICTORY_D3D12_DRED` (off; `=1` or `=light`: breadcrumbs and the page fault; `=faults`: the page fault alone; read once, when the device is made; any build) | Turns on the system's device-removed data. When the device is lost, the line `host GPU device removed after ...` then also names the removal reason. For each list that did not finish, it gives the command the card stopped at and the commands around it, by kind, as done or not finished, between its barriers. It names the list and queue, and the pipelines the list binds. It also gives the faulting address and the named allocations alive and lately freed there. Last, it says where that address lies among our own ranges: a window or a title buffer's copy (its card or CPU side), a slot of a packed small buffer (taken, or FREE once given back), and the buffers our book keeps, alive or gone (textures too, on cards whose view descriptors it reads: AMD's). Off, nothing is named or kept: each place that makes a buffer or a texture reads the switch once, and no draw does. Marker texts for each command (`=1`) are a diagnostics build's. |
| `VICTORY_SLOT_EVICT_FOR_ROOM` (on in `victory play`; `--set VICTORY_SLOT_EVICT_FOR_ROOM=0` off; needs `VICTORY_SLOT_EVICT=1`) | While the texture pass holds textures back for room, frees about as many bytes of textures as it held back (at most `VICTORY_SLOT_EVICT_MB` a sweep), even when the card is under slot eviction's own 85% line. Without it, eviction waited for that line, which leaves out what is kept for render targets and buffer copies, so it never started while the pass refused textures. It frees only textures no shader marked and no draw's table showed for `VICTORY_SLOT_EVICT_FOR_ROOM_IDLE_MS` (10,000), the biggest first, and a texture that came back is not freed again for `VICTORY_SLOT_EVICT_FOR_ROOM_PROTECT_MS` (180,000). The 5 s line `textures let go for textures held back for room` reports what it asked for and freed. |
| `VICTORY_SMALL_PACK` (on; `=0` off; read at the first one made) | Makes the card copies' piece hashes (16 bytes per 64 KiB piece) and the host lists' indirect budgets in the card's memory (256 bytes) slots of shared 2 MiB buffers, not a committed 64 KiB buffer each. Slots are powers of two from 256 bytes to 16 KiB, and bigger hashes keep a buffer of their own. A slot goes back behind the submissions running when its owner goes, and each kind and slot size keeps one empty shared buffer. Run 81's census had 3,202 hash buffers (200 MB) and 980 budgets (61 MB), so this should free about 250 MB. The census lists the shared buffers as `packed small card buffers (…)` (`core/crates/victory-gpu/src/host/pack.rs`). |
| `VICTORY_WINDOW_GROW` (on; `=0` off; read at the first window) | A window of title memory outside buffers covers what was asked for in its 4 MiB cell, on 256 KiB steps, instead of the whole cell and the 2 MiB reach (6 MiB each: 790 windows held 4,796 MB of CPU sides in run 81). An ask without a length (a root view) holds what the old window held past it, to the cell's end and the reach, so only the part of the cell below the lowest ask is cut there. A window that has to grow at least doubles, so a cell's window grows five times at most, and the slots that showed the shorter one are made again once per growth. The card sides follow the windows' size. `=0` makes every window the cell and the reach, as before. With `VICTORY_MEMORY_CENSUS=1`, the line `memory census, windows` shows the CPU sides held against the bytes asked for, the card sides, and the growths since the start and since the last line. |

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

### The census (`VICTORY_MEMORY_CENSUS=1`)

Off by default. When it is unset, nothing is registered, walked or logged. Under `victory play` it
needs `--set VICTORY_MEMORY_CENSUS=1`, because the launcher clears other `VICTORY_` variables. Every
10 s it adds four lines:

- `memory census, PC:` — the process's committed and resident bytes, the PC's commit and its limit,
  then every committed region of the address space by owner, as MB committed / MB in memory. The
  owners are: the title's heaps, other private memory at console addresses, the title's page
  sections, our views of those sections, our D3D12 objects in the PC's memory (write-back and
  write-combined), write-combined memory no object of ours maps, other private memory (heaps,
  stacks, the driver), the driver's shader cache files, the pipeline library, other sections,
  other files, and images. Resident bytes come from `QueryWorkingSetEx` on about 131,072 sampled
  pages, the same stride in every region.
- `memory census, objects:` — every D3D12 object the layer names, alive now, by its name with
  the numbers replaced by `#`, with bytes by where it lies: on the card, in the PC's memory, or
  placed in one of our heaps. Pipeline states, command allocators and command lists are counted
  without bytes. Each object is followed to its end by a COM object set as its private data.
- `memory census, card:` — the card's own memory and the PC's memory shared with it, as the system
  counts them, beside the named objects and our pools' blocks. The rest is the driver's, plus
  objects nobody names.
- `memory census, other private:` — the PC line's other private memory at host addresses, split
  without walking any heap's blocks: thread stacks (allocations with a guard page), with
  `VICTORY_MEMORY_CENSUS_HEAPS=1` each process heap's own count from `HeapSummary` (the default
  heap, which Rust's allocator and the C runtime use, apart from the others; it holds each heap's
  lock and held up a frame for about 0.5 s a pass with a 2.2 GB heap), what our counters say we hold in the
  default heap (shader containers in memory and in their file, translated shaders, snapshot
  buffers, DirectStorage's spare buffers, the APU heap), and the rest by allocation size.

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

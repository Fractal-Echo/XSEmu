# The XSEmu Core's memory: what it pages out, and what spills

The XSEmu Core (VIctory-NVIDIA) holds a host copy of every title texture a frame uses, and a
committed host copy takes the card's memory from the moment it is made. The title believes it has
more than the card has — its budget is patched up to the console's 13 312 MiB against a 10 GB card
— so Windows pages memory out on its own when the total passes what the card has: it picks the
victim, at a moment of its own choosing, and the frame that wanted the memory is the one that
waits.

`core/crates/victory-gpu/src/vram.rs` gives that decision to the layer. D3D12 keeps what it pages
out, so paging a texture back costs a `MakeResident` (or a fault), never another upload.

## Switches

Off by default; both are read once, at the first host texture.

| Variable | What it does |
|---|---|
| `VICTORY_VRAM_EVICT=1` | Pages out the coldest host copies for an allocation that needs room, and again when the card refuses one (`E_OUTOFMEMORY`). A creation that still does not fit is made in the PC's shared memory instead (`D3D12_HEAP_TYPE_CUSTOM`, `D3D12_MEMORY_POOL_L0`). |
| `VICTORY_VRAM_BUDGET=1` | A pass over the card's budget once a second, whether or not anything is allocated. Three passes in a row that are undone stand it down for 15 s. |
| `VICTORY_VRAM_HIGH_PCT` (90) | Where a pass starts, as a whole percent of the card's budget. Also the share above which an allocation is not made on the card when the card cannot take it. |
| `VICTORY_VRAM_LOW_PCT` | Where a pass stops: 85 for the once-a-second pass, 80 for the pass an allocation asks for. A value that is not 1 to 100, or a low that is not below the high, is refused and the defaults are used. |
| `VICTORY_VRAM_BUDGET_MB` | Caps the budget both measure against, as before (it was already read by `Host::video_memory`). |

## The PC's own memory: the ladder and the trims

`core/crates/victory-gpu/src/ram.rs`, off by default, each behind its own switch.

| Variable | What it does |
|---|---|
| `VICTORY_RAM_LADDER=1` | Shortens the idle bound the texture sweep uses, by free physical RAM: memory unused for 300 s may go with 12 GiB or more free, 10 s from 4 GiB, 5 s from 2 GiB, 2 s below. Upload chunks and pooled copy sources (scratch that is made again when needed) are let go under 4 GiB free, at most once per rung's bound. |
| `VICTORY_RAM_TRIM=1` | Takes the files mapped into the process (the driver's shader cache above all) out of its working set while the PC has less than 6 GiB available, every second. A walk that frees less than 128 MiB is not repeated for 10 s. |
| `VICTORY_WORKING_SET_TRIM_S=<seconds>` | Every that many seconds, asks Windows to trim this process's working set (`SetProcessWorkingSetSizeEx(…, MAX, MAX, 0)`). Unset or 0: off. What it costs is the fault when a trimmed page is touched again. |

A trim frees nothing: every page stays mapped and committed. What changes is what
`GlobalMemoryStatusEx` counts as available, which is what the title's own admission and the
ladder look at.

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
- `memory trim (VICTORY_RAM_TRIM): N MB of files mapped into the process taken out of its working
  set (V mapped views, …)` — a walk that took at least 128 MiB out.
- `memory trim (VICTORY_WORKING_SET_TRIM_S): working set A MB -> B MB, available C MB -> D MB` —
  a working-set trim (first, then every thirtieth).
- `memory ladder and trims (…), since the start: F scratch frees (N MB), W walks of the mapped
  files that took M MB out of the working set, T working-set trims; memory unused for S s may go
  now` — with the rest of the run's memory line.
- `card memory under the layer's own budget (VICTORY_VRAM_EVICT, VICTORY_VRAM_BUDGET), since the
  start: N host copies paged out (X MB), M paged in, S creations in shared memory (Y MB), P passes
  that moved memory, U undone, R refused back on the card` — with the rest of the run's memory
  line (`memory now: committed … MB, the card's own … MB in use of a budget of … MB, the PC's
  shared with the card … MB in use`).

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

`VICTORY_GUEST_IN_PLACE=1` (off by default) lets the GPU read the title's memory where the title
keeps it, as the legacy Core does (`crates/xcl/src/gpu/uma.rs`), instead of through host copies.
It turns on the base's own in-place paths, each of which still wins when set on its own:

- `VICTORY_INPLACE=2`: windows of title memory and title buffers in private memory;
- renderer port 1 (`VICTORY_PORT_CONSTANTS=1`) on every adapter (it is off by default on Ampere,
  the RTX 30 series), and for view memory at every address instead of the 32-bit graphics heap
  alone.

Everything in place together stays within `VICTORY_INPLACE_MB` (4096): opening memory as a heap
locks its pages into the PC's memory.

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

# Pipelines the driver refuses, or never comes back from

A pipeline the host refuses is refused the same way every run: the same
driver, the same translated shaders, the same error. Until this, every start
asked again — the draws of that pipeline dropped at every frame that drew it,
the driver's compiler asked the question it had already answered — and a
compile that never came back left a pipeline worker stuck for the rest of the
run, with nothing to stop the next run doing the same.

A run now records both, in the file `victory warm` already keeps for the
pipelines that ended one of its processes, and a run that starts with a key in
it never makes that key: its draws are skipped and counted, once per key in
the log with the reason, and the key is left out of the caption's queue and
the early list's prefetch like any other pipeline that cannot be made.

## The file, in the cache's `pipelines` folder

| File | What it holds |
|---|---|
| `warm-bad.txt` | one line per key: `<key> fp=<fingerprint> <why>`. Written by a run (a refusal, a compile that did not come back) and by `victory warm` (a pipeline that ended a process). Read by both. |

The key is the 32-hex pipeline key (`early-pipelines.txt`, `draw-order.txt`).
The fingerprint is the translator, the driver, the samplers, this program's
path and the card — `known::run_fingerprint`, computed the same way by the run
and by `victory warm`, because the driver keeps what it made by program and
card. **A key recorded against another fingerprint is tried again**: a change
of the translator or of the driver may make the pipeline work. A line without
a fingerprint (builds before it) keeps its key out whatever the build.

## What is recorded

- **A refusal.** A build that translated every one of its stages and still
  made no pipeline: the driver answered with an error, or would not take the
  root signature. A shader that does not translate is *not* recorded — a
  translation failure is cheap to find again and a translator change is
  exactly what may fix it — and neither is a refusal whose code is the
  machine's of the moment: out of memory (`E_OUTOFMEMORY`), or a device
  removed, hung or reset under the compile.
- **A compile that never came back.** The **driver's own compile** inside one
  build for `VICTORY_PIPELINE_HANG_MS` (180 000, as long as `victory warm`
  allows one child process) is taken for one that hangs: its key is recorded,
  the line says the run has a worker fewer. Only the driver call is timed —
  waiting for memory, for a translation or for another load's turn is not the
  driver's compiler, so a worker queued behind a hung compile is not taken
  for one that hangs. The thread cannot be taken back; what the run can do is
  not ask again tomorrow.

A key recorded by the run is left out of that run too (the build already
failed), and of every run after it until the fingerprint changes, or the file
is removed, or a `victory warm` pass makes it: a pass that made a key takes
its line out of the list (`warm --again` retries the ones on it).

## The lines

At the first draw of a key the list holds:

```
WARN a draw skipped a pipeline the blacklist holds: the driver refused it or its
  compile never came back (VICTORY_PIPELINE_BLACKLIST=0: tried again)
  key=2da2697fafe329e8664b71590f2d5efc why=the host refused it shaders=[vertex …, pixel …]
```

When the list is read and when a key is added:

```
INFO pipeline blacklist: these pipelines are not made this run (the driver
  refused them or its compiler never came back; VICTORY_PIPELINE_BLACKLIST=0:
  tried again) keys=3 fingerprint=0123456789abcdef

WARN pipeline blacklisted: it is not made in this run or the next until the
  translator, the driver or the card changes (VICTORY_PIPELINE_BLACKLIST=0:
  tried again) key=… why=the host refused it fingerprint=0123456789abcdef

WARN a pipeline's compile has not come back in 180 s: its key is kept out of
  the next run, and this run has a worker fewer (VICTORY_PIPELINE_HANG=0: not
  recorded) key=… ms=180432
```

At the end of a run that added to it:

```
INFO pipeline blacklist: 3 pipelines were added this run, and the next run does
  not make them (VICTORY_PIPELINE_BLACKLIST=0: it does) keys=3 held=3
  fingerprint=0123456789abcdef
```

Every draw skipped for one is counted with the draws dropped for a pipeline
that cannot be made — `shader run`'s `draws dropped` and the overlay's note
(`NOTE: N DRAWS SKIPPED, THEIR PIPELINES CANNOT BE MADE`) — so the count does
not go quiet because a pipeline is on the list.

## Giants wait for a loading screen

A pipeline whose last compile took `VICTORY_PIPELINE_GIANT_MS` (5000) or more
is a giant — unless the library has it. `pipeline-costs.txt` says `loaded` for
a key the library served the last time it was built, and for one whose store
into the library the driver took — a `victory warm` pass stores what it makes,
and so does a run that compiles one. The mark is the pipeline's key, not the
library's name for it. A pipeline the driver's library cannot keep (one with
static samplers), one it refused to store, and one whose store was left for
after a save are not marked, and stay giants. A key the library has is a load of milliseconds, not a compile of
seconds, whatever the slow list says of the compile it once took. A worker no
longer starts one while the title is presenting frames: a compile of seconds
competes with them for the CPU and the driver's own memory, and a scene's giant
is not worth a frame's stall. The giant stays queued, the worker takes other
work, and it is made when the frames stop for `VICTORY_PIPELINE_GIANT_LOAD_MS`
(1000, a loading screen) — or, if no loading screen comes, once
`VICTORY_PIPELINE_GIANT_PATIENCE_MS` (60 000) has passed: a scene that needs
its giant must not lose it for the session.

```
INFO a giant pipeline waits for a loading screen: its last compile took 8321 ms,
  and it is made during play only after 60000 ms without one
  (VICTORY_PIPELINE_GIANT_PLAYING=0: made at once) key=…

INFO a giant pipeline left for a loading screen was made: no loading screen
  came within its patience key=… waited_ms=60004 ms=8321
```

A draw whose giant is waiting is dropped, as it is for any pipeline not made
yet, and counted with them.

## Switches

| Switch | Default | What it does |
|---|---|---|
| `VICTORY_PIPELINE_BLACKLIST=0` | on | The list is neither read nor written: every refused pipeline is asked for again, as before. |
| `VICTORY_PIPELINE_HANG=0` | on | A compile that does not come back is not recorded (a refusal still is). |
| `VICTORY_PIPELINE_HANG_MS` | 180000 | How long a build may run before it is taken for one that hangs. |
| `VICTORY_PIPELINE_GIANT_PLAYING=0` | on | A giant is made at once, as before. |
| `VICTORY_PIPELINE_GIANT_LOAD_MS` | 1000 | How quiet the frames must be for a held giant to be made. |
| `VICTORY_PIPELINE_GIANT_PATIENCE_MS` | 60000 | How long a giant waits for a loading screen before it is made during play. |

## What a check on a PC captures

Run with `VICTORY_LOG=info VICTORY_LOG_FILE=<path>` and read:

1. `pipeline blacklist: these pipelines are not made this run` — the keys
   that will not be built, and the fingerprint they were recorded against.
   Its absence means the list holds nothing for this build (a first run, or a
   translator or driver change since).
2. `pipeline blacklisted: …` — each refusal the run recorded, with `why`. A
   run whose pipelines all work writes none.
3. `a draw skipped a pipeline the blacklist holds` — the first draw of each
   key on the list, once.
4. `shader run N: … D draws dropped` (`shader-costs.md`) — `D` includes the
   draws skipped for a key on the list, and the overlay says "THEIR PIPELINES
   CANNOT BE MADE" while they are the larger half of the drops.
   After a `victory warm` pass that made a key on the list, its line is gone
   from `warm-bad.txt` (the pass prints `N of the bad list made: their lines
   are out of …`).
5. `a giant pipeline waits for a loading screen` and `a giant pipeline left
   for a loading screen was made` — the giant deferral, in both directions. With
   `VICTORY_PIPELINE_GIANT_PLAYING=0`, neither appears and `shader run`'s
   `made` count includes giants made during play.
6. `pipeline blacklist: … were added this run` at exit, when the run recorded
   anything.

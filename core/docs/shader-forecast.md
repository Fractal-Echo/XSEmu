# What a scene draws next, and what a run starts for it

A run's count of pipelines says what it needed; `pipeline-costs.txt` says
what each cost; neither says *when* a run draws a pipeline. A scene's
pipelines are first drawn in an order the title repeats, so a run that keeps
the order can start the pipelines a scene is about to draw before its draws
ask for them — and can say, per scene, how many of its first draws found
theirs.

## The file, in the cache's `pipelines` folder

| File | What it holds |
|---|---|
| `draw-order.txt` | one line per pipeline a draw or dispatch first asked for: `<segment> <key>`. Appended as the run goes (a killed run keeps everything up to the last flush), so it is a union of runs; a key drawn again keeps its newest place. Segments are loading screens, from 1: the title's frames stop for a second. Kept to 16,384 lines (several runs) and cut back when a run starts. |

`<key>` is the same 32-hex pipeline key as `early-pipelines.txt` (the shader
containers and the graphics state, hashed). A line whose key is not 32 hex
digits is left out, never guessed at.

## What a run starts from it

When a key is first drawn, and at a loading screen, the forecast starts
pipelines at a priority of its own: behind a draw's own request, ahead of the
early list's unordered backlog (`make`'s `FORECAST` queue). Each is one an
earlier run drew with; what no run drew is not worth a compile.

- **The order window** (`VICTORY_FORECAST_WINDOW`, 64): the keys the record
  draws after the one just drawn, in that key's own segment.
- **The family** (`VICTORY_FORECAST_SIBLINGS`, 16): the other permutations of
  a shader container just drawn, from the book of known pipelines
  (`known-pipelines.bin`, `VICTORY_PIPELINE_BOOK=1`). A family is what a
  permutation is; it is one hash lookup per container.
- **The next segment** (`VICTORY_FORECAST_SEGMENT`, 128): at a loading
  screen, the record's segment after the one starting, so the area after a
  load is made while the one before it plays.

`VICTORY_FORECAST_KEYS` (1024) caps what a run's forecast starts, and a
giant (a key whose last compile took `VICTORY_PIPELINE_GIANT_MS`, or a
compute program known to take seconds) is never started by the forecast: a
wrong forecast costs a load, not a compile.

## The lines a run writes

One per segment, when a loading screen ends it:

```
draw record: segment 2 first drew 214 pipelines in 143 s: 190 made when
  drawn, 24 missed (18 of them nothing had started, 6 started by the forecast)
```

`missed` is the number that matters: the draws of that scene that found no
pipeline. `nothing had started` is a miss the forecast and the early list
both missed; the same segment in a run with `VICTORY_PIPELINE_FORECAST=0`
says what the forecast bought.

One at the end of the run:

```
draw record: this run first drew 2436 pipelines: 2412 made when drawn, 24
  missed (6 of them nothing had started); the forecast started 312 keys, 288
  of them drawn at a key's first draw
```

And the first key the forecast starts and every doubling after it:

```
forecast: pipelines a scene is about to draw are started before its draws
  ask for them (VICTORY_PIPELINE_FORECAST=0: not)
```

The window's caption carries the progress while there is work — the
pipelines this run loaded or made, of the set earlier runs drew with, and
what is still queued:

```
... | VIctory-NVIDIA 61 fps 16.3 ms/frame 812 draws/frame | shaders 2312/2436, 84 queued
```

## Switches

| Switch | Default | What it does |
|---|---|---|
| `VICTORY_DRAW_RECORD=0` | on | Keeps no record and reads none. |
| `VICTORY_PIPELINE_FORECAST=0` | on | Starts nothing from the record. The record is still kept and its counts still say what each scene missed, so the two runs of a check are comparable. |
| `VICTORY_FORECAST_WINDOW` | 64 | Keys after a first draw. |
| `VICTORY_FORECAST_SIBLINGS` | 16 | Permutations of a shader started with it. |
| `VICTORY_FORECAST_KEYS` | 1024 | The most keys a run's forecast starts. |
| `VICTORY_FORECAST_SEGMENT` | 128 | The most keys a loading screen starts of the next segment. |
| `VICTORY_LOAD_GAP_MS` | 1000 | A present this long after the frame before it starts a segment. |

## What a check on a PC captures

Run `VICTORY_LOG=info VICTORY_LOG_FILE=<path>` with `VICTORY_PIPELINE_BOOK=1`
(the family needs the book) and read, in order:

1. `forecast: the draw order of earlier runs, by segment` — the record a run
   starts from, or its absence on a first run.
2. `forecast: the book says which pipelines share a shader` — the family is
   available; `the book has no pipeline` means the book is off and only the
   order window works.
3. `draw record: segment N ...` — per scene, what its first draws found.
   Compare one scene's `missed` in a run with the forecast and in a run with
   `VICTORY_PIPELINE_FORECAST=0`: the record's own counts are the measurement.
4. `shader run` (`shader-costs.md`) — the run's `drops`, which is the count
   of draws dropped for a pipeline not made in time: it should fall with the
   forecast at a scene's entry, and not rise anywhere else.

A run that loads a save and plays one area twice — leaving to the menu and
loading again — writes the record on the first pass and starts its keys on
the second: the second pass's `segments` show it.

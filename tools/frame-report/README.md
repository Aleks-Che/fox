# Compare frame-timing windows (VIctory log)

Run with Python 3.9 or newer, standard library only. Give the log, a start
(inclusive), an end (exclusive) and a new output stem. Use the same scene and
settings for each run.

    python frame_report.py run.log 2026-01-01T09:00:00-03:00 2026-01-01T12:02:00Z sample
    python -m unittest

This example selects two minutes starting at noon UTC. Both boundaries and the
presentation-summary timestamps must include `Z` or a numeric offset such as
`+05:30`. Fractions of a second may contain up to six digits. The tool compares
instants in UTC and writes UTC timestamps ending in `Z`. It rejects missing
offsets, invalid timestamps and empty or reversed intervals.

## What a window is in our log

This is adapted from `larp-main/tools/frame-report`, but our log is not their
`play.log`. We have **no** `times between presents over N frames` line. Our
presentation summary is the frame-rate line logged by `victory_gpu::host`:

    <ts> INFO victory_gpu::host: 119.9 fps, 8.3 ms/frame (0.4 preparing:
        copies 0.1 ms 0.1 MB, textures 0.4 ms 0.4 MB; 1.3 on the GPU;
        0.0 copying back 0.0 MB), 11 draws/frame, dropped 0 without a host
        pipeline (...) and 0 indirect; ...

That line reports the mean milliseconds of the most recent ~1 s tick, but it is
printed only every few seconds and carries **no explicit frame count**. The
number of frames a summary stands for is therefore estimated as `fps * dt`,
where `dt` is the elapsed time since the previous summary. The reported rate is
taken as representative of that whole interval. The **first** summary in a log
has no known window length and is not reported; boundaries select whole
summaries.

The CSV keeps one row per summary, selected by its timestamp. The JSON gives
**FPS from frame-weighted milliseconds** (`1000 / weighted_ms`), never from an
average of the per-window FPS values. With steady rendering the two are close;
with a slow window among fast ones they differ, and the frame-weighted figure
is the correct overall rate.

## Percentiles are unknown in our format

The JSON keeps the upstream fields `median_window_p95` and `worst`, but our log
does not report per-window present-interval percentiles or the longest interval,
so both are `null` and their coverage is 0. They are **not** fabricated from the
window mean milliseconds. The upstream caveat still stands and is recorded here:
**a full-run P95 cannot be reconstructed from window percentiles** — and in our
format there are no window percentiles to begin with. To compare tail latency,
use `tools/measure` with a PresentMon capture, which has the per-frame gaps.

## Optional columns and coverage

- GPU columns (`card_lists`, `card_sync`, `card_check`) come from the
  `cardmeter` line (`the card's time per frame by kind of list ...`). They are
  present only when `VICTORY_CARD_METER` is on (the default) and the line is in
  the same logging batch as the summary.
- Host asking columns (`prep_ask`, `ask_guard`, `ask_protect`) come from the
  `preparing per frame` and `asking about title memory per frame` lines.
- A missing zone stays unknown (`null`); **coverage counts the reports that
  contain each metric**. Queue waits may overlap.

When the log includes the card-memory summary (`video memory as the system
counts it ...`), the CSV also records per-window VRAM and shared GPU-memory use
and budgets, and the process `memory:` line adds private/resident MB. The JSON
reports peak VRAM and shared-memory use, their peak budget percentages, peak
private MB, and per-field coverage.
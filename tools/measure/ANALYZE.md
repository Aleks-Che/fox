# analyze.py: a redacted report of one measurement run

`analyze.py` reads the files one measurement run writes (`<tag>.summary.json`,
`<tag>.presentmon.csv`, `<tag>.log`) and needs nothing else: Python 3.10+,
standard library only, no title, GPU or PresentMon.

This is adapted from `larp-main/tools/measure/analyze.py` for the VIctory log.
**The capture script (their `Measure-Scene.ps1`) is not in this repository** —
only the analyzer is carried over. A capture script that launches PresentMon,
our log and a summary still has to be written. Until it exists there is no
`<tag>.summary.json`, and the analyzer correctly reports **inconclusive** on a
missing summary (it never guesses a pass or a crash).

`analyze.py` checks one run's evidence and writes a redacted `<tag>.report.json`
(schema `victory-measure-report@1`, see `report.schema.json`) plus a short
`<tag>.summary.md` that is safe to review before attaching. It never starts the
title and never parses or runs a game file. The identity hashes (`--game`,
`--save`, ...) read the whole files you name, locally; only their SHA-256
digests go into the report.

```powershell
python tools\measure\analyze.py --summary measure-out\main-1.summary.json `
  --scene-id town --measure-sec 300 --presentmon-exit 0 `
  --game D:\game\<title>.exe --save D:\victory-measure\data\<title id>\saves\<save> `
  --presentmon C:\tools\PresentMon.exe
```

The CSV and log are inferred beside the summary (`--csv` / `--log` override).
PresentMon v2 (`TimeInMs` / `CPUStartTimeInMs` / `CPUStartTime`), v1
(`TimeInSeconds`) and older CSVs are all read; without a usable time column the
duration is the sum of the frame gaps. Exit code and `status`:

- **pass (0)** — summary `valid`, usable PresentMon capture, recognized log, no
  crash or device removal, log not stale, full timing versus `--measure-sec`.
- **fail (1)** — a confirmed crash or GPU device removal in the log or exit code.
- **inconclusive (2)** — the evidence does not support a verdict:
  unreadable/invalid summary, black/menu run, missing or unusable CSV/log,
  unknown or stale log, incomplete timing, non-zero PresentMon exit.

## What is recognized in our log

Our log is ANSI-coloured `tracing` output; the color is stripped before
matching. A log is recognized by a level token (`INFO`/`WARN`/`ERROR`/...) or by
lines our own code writes (`fps,`, `draws/frame`, `video memory as the system
counts it`, `card meter`, `title exited with`, the `build`/`console` banner,
`victory_gpu::`/`victory_loader::`, `VIctory:`).

Crash and device-removal markers are the strings our code emits:

- crash: `unhandled exception` (`VIctory: unhandled exception ...`),
  `title main thread panicked`, `panicked` (the panic hook), `fatal exception`;
  a crash exit code in `title exited with <code>`.
- device removal: `device removed`, `dxgi_error_device_removed`, `0x887A0005`,
  `0x887A0006`, `-2005270523`, `-2005270524` (the HRESULT text may be localized;
  the English `device removed:` prefix and the hex code are what match).

A `first-chance exception` alone is **not** a crash. As upstream, any `panicked`
substring counts as crash evidence, so a caught worker panic that still prints
the panic hook would also trip it.

Usernames, absolute paths, hostnames, e-mails and IPs are stripped from the
report; version fields and hashes are kept. Metrics are observations, not gates.

## Tests

    python -m unittest discover -s tools/measure/tests -v

Everything is synthetic (temp dirs, fake summaries/CSVs/logs); the host lookup
and hostname are patched, so the tests do not depend on the machine.
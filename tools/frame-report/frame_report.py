"""Summarize VIctory frame-timing windows from our own log.

A median of window P95s is not a global percentile. Our log does not print
per-window present-interval percentiles at all (see README), so those fields
stay unknown; FPS is still computed from frame-weighted milliseconds, never
from an average of the per-window FPS values.

Our log (unlike larp's play.log) has no "times between presents over N frames"
line. The presentation summary here is the frame-rate line emitted by
``victory_gpu::host``:

    <ts>  INFO victory_gpu::host: 119.9 fps, 8.3 ms/frame (0.4 preparing:
        copies 0.1 ms 0.1 MB, textures 0.4 ms 0.4 MB; 1.3 on the GPU;
        0.0 copying back 0.0 MB), 11 draws/frame, dropped 0 without a host
        pipeline (...) and 0 indirect; ...

It reports the mean milliseconds of the most recent ~1 s tick but is printed
only every few seconds, and it carries no explicit frame count. The number of
frames a summary stands for is therefore estimated as ``fps * dt`` where ``dt``
is the elapsed time since the previous summary; the first summary in a log has
no known window length and is not reported. Optional GPU columns come from the
``cardmeter`` line, host asking columns from the ``preparing``/``asking`` lines,
and VRAM / shared-memory use and budgets from the ``video memory`` line.
"""
import argparse
import csv
from datetime import datetime, timezone
import json
from pathlib import Path
import re
import statistics

# The frame-rate (presentation summary) line. ``ms`` is required; a row without
# it is not a complete window.
FPS_LINE = re.compile(r"([\d.]+) fps, ([\d.]+) ms/frame")
HOST = {
    "ms": r"([\d.]+) ms/frame",
    "prep": r"\(([\d.]+) preparing",
    "gpu": r"; ([\d.]+) on the GPU",
    "back": r"; ([\d.]+) copying back",
    "draws": r"([\d.]+) draws/frame",
    "dropped": r"dropped ([\d.]+) without a host pipeline",
}
# Optional GPU columns: the card meter's per-frame time by kind of list.
CARD_MARKER = "card meter, read a second after the frames"
CARD = {
    "card_lists": r"([\d.]+) ms in the title's",
    "card_sync": r"([\d.]+) ms in [\d.]+ of our lists that bring",
    "card_check": r"([\d.]+) ms in [\d.]+ of our compare lists",
}
# Optional host columns from the per-second preparing / asking lines.
PREP_MARKER = "preparing per frame, the submitting thread"
ASK_MARKER = "asking about title memory per frame"
ASK = {
    "prep_ask": r"([\d.]+) ms asking the write watch",
    "ask_guard": r"([\d.]+) ms waiting for the guards",
    "ask_protect": r"([\d.]+) ms changing protections",
}
# The card-memory summary: VRAM and shared GPU memory use and budgets.
MEMORY_MARKER = "video memory as the system counts it"
MEMORY = {
    "vram_used_mb": r"the card's own: budget [\d.]+ MB, in use ([\d.]+) MB",
    "vram_budget_mb": r"the card's own: budget ([\d.]+) MB",
    "shared_used_mb": r"the PC's shared with the card: budget [\d.]+ MB, in use ([\d.]+) MB",
    "shared_budget_mb": r"the PC's shared with the card: budget ([\d.]+) MB",
}
# Process / PC memory from the copystat "memory:" line (optional).
PROCESS_MARKER = re.compile(r"memory: ([\d.]+) MB private")
PROCESS = {
    "private_mb": r"memory: ([\d.]+) MB private",
    "resident_mb": r"memory: [\d.]+ MB private \(([\d.]+) MB of it in memory",
}

_ANSI = re.compile(r"\x1b\[[0-9;]*m")
# A detail line is attached to a summary only when it is this close to it in
# time: the same logging batch, not a stale or mid-interval report.
FRESH_SECONDS = 1.0


def number(line, pattern):
    match = re.search(pattern, line)
    return float(match[1]) if match else None


def timestamp(text):
    """Parse an explicitly zoned log or CLI timestamp at microsecond precision."""
    match = re.fullmatch(
        r"(\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d)(?:\.(\d{1,6}))?(Z|[+-](?:[01]\d|2[0-3]):[0-5]\d)",
        text,
    )
    if not match:
        raise ValueError(f"expected ISO timestamp with Z or ±HH:MM, got {text!r}")
    clock, fraction, zone = match.groups()
    # Python 3.9 needs a numeric offset and a three- or six-digit fraction.
    if fraction:
        clock += "." + fraction.ljust(6, "0")
    try:
        return datetime.fromisoformat(clock + zone.replace("Z", "+00:00")).astimezone(timezone.utc)
    except (ValueError, OverflowError) as exc:
        raise ValueError(f"invalid timestamp {text!r}") from exc


def log_encoding(path):
    """UTF-16 for a log that starts with its byte order mark, as Windows PowerShell writes it; else UTF-8."""
    with path.open("rb") as src:
        mark = src.read(2)
    # Both codecs drop the mark, which would otherwise precede the first timestamp.
    return "utf-16" if mark in (b"\xff\xfe", b"\xfe\xff") else "utf-8-sig"


def _clean(raw):
    # Drop ANSI colour and collapse the runs of spaces Rust's multi-line
    # format strings leave in the message, so the patterns match plainly.
    return re.sub(r"[ \t]+", " ", _ANSI.sub("", raw)).strip()


def _leading_time(line):
    try:
        return timestamp(line.split(maxsplit=1)[0])
    except (ValueError, IndexError):
        return None


def windows(lines, start=None, end=None):
    row = None
    last_summary = None
    # metric -> (when it was logged, value); the latest per-second detail.
    pending = {}
    for lineno, raw in enumerate(lines, 1):
        line = _clean(raw)
        if FPS_LINE.search(line):
            if row and row.get("ms") is not None:
                yield row
            row = None
            try:
                instant = timestamp(line.split(maxsplit=1)[0])
            except ValueError as exc:
                raise ValueError(f"line {lineno}: {exc}") from exc
            previous, last_summary = last_summary, instant
            if (start is not None and instant < start) or (end is not None and instant >= end):
                continue
            fps = number(line, r"([\d.]+) fps,")
            ms = number(line, HOST["ms"])
            if previous is None or fps is None or ms is None or fps <= 0:
                # The first summary has no known window length; a zero or
                # reversed interval cannot be weighted.
                continue
            span = (instant - previous).total_seconds()
            if span <= 0:
                continue
            frames = int(round(fps * span))
            if frames <= 0:
                continue
            row = dict(
                utc=instant.isoformat().replace("+00:00", "Z"),
                frames=frames,
                fps=fps,
                **{k: number(line, p) for k, p in HOST.items()},
            )
            for key, (when, value) in pending.items():
                if value is not None and 0 <= (instant - when).total_seconds() < FRESH_SECONDS:
                    row[key] = value
        elif CARD_MARKER in line or PREP_MARKER in line or ASK_MARKER in line:
            when = _leading_time(line)
            if when is None:
                continue
            table = CARD if CARD_MARKER in line else ASK
            for key, pattern in table.items():
                if key == "prep_ask" and PREP_MARKER not in line:
                    continue
                if key in ("ask_guard", "ask_protect") and ASK_MARKER not in line:
                    continue
                pending[key] = (when, number(line, pattern))
        elif row is not None and MEMORY_MARKER in line:
            when = _leading_time(line)
            if when is not None and 0 <= (when - _row_time(row)).total_seconds() < FRESH_SECONDS:
                row.update({k: number(line, p) for k, p in MEMORY.items()})
        elif row is not None and PROCESS_MARKER.search(line):
            when = _leading_time(line)
            if when is not None and 0 <= (when - _row_time(row)).total_seconds() < FRESH_SECONDS:
                row.update({k: number(line, p) for k, p in PROCESS.items()})
    if row and row.get("ms") is not None:
        yield row


def _row_time(row):
    return datetime.fromisoformat(row["utc"].replace("Z", "+00:00"))


def summarize(rows):
    if not rows:
        raise ValueError("No matching complete windows")

    def average(key):
        # Frame-weighted: only reports that carry the metric contribute, and
        # missing is different from zero.
        pairs = [(r[key], r["frames"]) for r in rows if r.get(key) is not None]
        if not pairs:
            return None
        return round(sum(x * w for x, w in pairs) / sum(w for _, w in pairs), 3)

    def peak(key):
        values = [r[key] for r in rows if r.get(key) is not None]
        return round(max(values), 3) if values else None

    def peak_percent(used_key, budget_key):
        ratios = [
            100 * r[used_key] / r[budget_key]
            for r in rows
            if r.get(used_key) is not None and r.get(budget_key) not in (None, 0)
        ]
        return round(max(ratios), 2) if ratios else None

    metrics = {k: average(k) for k in (*HOST, *CARD, *ASK)}
    memory = dict(
        peak_vram_used_mb=peak("vram_used_mb"),
        peak_vram_budget_percent=peak_percent("vram_used_mb", "vram_budget_mb"),
        peak_shared_used_mb=peak("shared_used_mb"),
        peak_shared_budget_percent=peak_percent("shared_used_mb", "shared_budget_mb"),
        peak_private_mb=peak("private_mb"),
    )
    p95s = [r["p95"] for r in rows if r.get("p95") is not None]
    worsts = [r["worst"] for r in rows if r.get("worst") is not None]
    return dict(
        start=rows[0]["utc"],
        end=rows[-1]["utc"],
        windows=len(rows),
        frames=sum(r["frames"] for r in rows),
        fps=round(1000 / metrics["ms"], 2),
        # Our log reports no per-window present-interval percentiles; these
        # stay unknown rather than being fabricated from window means.
        median_window_p95=statistics.median(p95s) if p95s else None,
        worst=max(worsts) if worsts else None,
        **metrics,
        **memory,
        coverage={
            k: sum(r.get(k) is not None for r in rows)
            for k in (*metrics, *MEMORY, *PROCESS)
        },
    )


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("log", type=Path)
    parser.add_argument("start", help="inclusive ISO timestamp with Z or a numeric offset")
    parser.add_argument("end", help="exclusive ISO timestamp with Z or a numeric offset")
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    try:
        start, end = timestamp(args.start), timestamp(args.end)
        if start >= end:
            parser.error("start must be earlier than end")
        with args.log.open(encoding=log_encoding(args.log), errors="replace") as src:
            rows = list(windows(src, start, end))
    except (ValueError, OSError) as exc:
        parser.error(str(exc))
    if not rows:
        parser.error("No complete windows in this UTC range")
    result = summarize(rows)
    csv_path = args.output.parent / (args.output.name + ".csv")
    json_path = args.output.parent / (args.output.name + ".json")
    if csv_path.exists() or json_path.exists():
        parser.error("Choose a new output name")
    with csv_path.open("x", newline="", encoding="utf-8") as dest:
        writer = csv.DictWriter(dest, fieldnames=list(dict.fromkeys(k for r in rows for k in r)))
        writer.writeheader()
        writer.writerows(rows)
    out = json.dumps(result, indent=2)
    with json_path.open("x", encoding="utf-8") as dest:
        dest.write(out + "\n")
    print(out)
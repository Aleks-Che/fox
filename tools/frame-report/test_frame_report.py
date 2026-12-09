"""Tests for tools/frame-report — synthetic VIctory-format logs only.

The log lines mimic what crates/victory-gpu writes (ANSI colour, a leading
microsecond UTC timestamp, the frame-rate line as the presentation summary).
No GPU and no game are needed.
"""
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

import frame_report


def fps_line(ts, fps, ms, prep=0.4, gpu=1.3, back=0.0, draws=11, dropped=0):
    return (
        f"\x1b[2m{ts}\x1b[0m \x1b[32m INFO\x1b[0m \x1b[2mvictory_gpu::host\x1b[0m: "
        f"{fps} fps, {ms} ms/frame ({prep} preparing: copies 0.1 ms 0.1 MB, "
        f"textures 0.4 ms 0.4 MB; {gpu} on the GPU; {back} copying back 0.0 MB), "
        f"{draws} draws/frame, dropped {dropped} without a host pipeline "
        f"(1109 being made) and 0 indirect; heap buffers 0.0 passes 0.0 ms"
    )


def cardmeter_line(ts, lists=0.2, sync=0.0, check=0.0):
    return (
        f"{ts}  INFO victory_gpu::cardmeter: the card's time per frame by kind of list "
        f"(card meter, read a second after the frames): {lists} ms in the title's 7 lists "
        f"and our present copies, {sync} ms in 1 of our lists that bring the card's copies "
        f"up to date, {check} ms in 0 of our compare lists"
    )


def preparing_line(ts, ask=0.2):
    return (
        f"{ts}  INFO victory_gpu::host: preparing per frame, the submitting thread: "
        f"{ask} ms asking the write watch (0.0 of them finding what to ask), 0.0 putting "
        f"the title's bytes under flights' writes, 0.0 in the lists' steps; 0.0 sending "
        f"the lists (VICTORY_LIGHT_REFRESH is on)"
    )


def asking_line(ts, guard=0.0, protect=0.1):
    return (
        f"{ts}  INFO victory_gpu::host: asking about title memory per frame, all threads: "
        f"0 kernel askings over 0 MB (0.0 ms, 0 pages of 4 KiB found written, 0 askings "
        f"refused); {guard} ms waiting for the guards, {protect} ms changing protections; "
        f"pages taken for the card: 0.0 MB compared"
    )


def video_memory_line(ts, vu, vb, su, sb):
    return (
        f"{ts}  INFO victory_gpu::host: video memory as the system counts it, with the "
        f"memory line: the card's own: budget {vb} MB, in use {vu} MB, 0 MB could still be "
        f"reserved, 0 MB reserved; the PC's shared with the card: budget {sb} MB, in use "
        f"{su} MB, 0 MB could still be reserved, 0 MB reserved (the layer reserves none)"
    )


def process_memory_line(ts, private, resident):
    return (
        f"{ts}  INFO victory_gpu::copystat: memory: {private} MB private ({resident} MB of "
        f"it in memory; the PC has 80000 MB free and 50000 MB left to commit); host copies "
        f"of title memory: 2 alive 178 MB"
    )


class FrameTests(unittest.TestCase):
    def test_frame_weighted_fps_is_not_the_mean_of_window_fps(self):
        # A slow 10 s window (10 fps) then a fast 1 s window (100 fps): 100
        # frames each. Frame-weighted ms = 55 -> 18.18 fps; the mean of the
        # window FPS values would be 55, which is wrong.
        lines = [
            fps_line("2026-01-01T00:00:00Z", 10, 100.0),   # first: length unknown, dropped
            fps_line("2026-01-01T00:00:10Z", 10, 100.0),   # dt=10 -> 100 frames
            fps_line("2026-01-01T00:00:11Z", 100, 10.0),   # dt=1  -> 100 frames
        ]
        rows = list(frame_report.windows(lines))
        self.assertEqual(len(rows), 2)
        result = frame_report.summarize(rows)
        self.assertEqual(result["frames"], 200)
        self.assertEqual(result["ms"], 55.0)
        self.assertEqual(result["fps"], 18.18)
        self.assertNotEqual(result["fps"], 55.0)
        # No card meter lines: the GPU columns stay unknown, coverage 0.
        self.assertIsNone(result["card_lists"])
        self.assertEqual(result["coverage"]["card_lists"], 0)
        # Our log has no per-window percentiles.
        self.assertIsNone(result["median_window_p95"])
        self.assertIsNone(result["worst"])

    def test_first_summary_is_dropped_and_missing_zones_stay_unknown(self):
        lines = [
            fps_line("2026-01-01T00:00:00Z", 60, 16.7),    # first: dropped
            fps_line("2026-01-01T00:00:05Z", 60, 16.7),
        ]
        rows = list(frame_report.windows(lines))
        self.assertEqual(len(rows), 1)
        self.assertEqual(rows[0]["utc"], "2026-01-01T00:00:05Z")
        self.assertEqual(rows[0]["frames"], 300)  # 60 fps * 5 s
        result = frame_report.summarize(rows)
        self.assertIsNone(result["card_lists"])
        self.assertIsNone(result["prep_ask"])
        with self.assertRaises(ValueError):
            frame_report.summarize([])

    def test_optional_gpu_asking_and_memory_columns_attach_when_fresh(self):
        ts = "2026-01-01T00:00:05Z"
        lines = [
            fps_line("2026-01-01T00:00:00Z", 60, 16.7),
            preparing_line(ts, ask=0.3),
            asking_line(ts, guard=0.2, protect=0.4),
            cardmeter_line(ts, lists=1.5, sync=0.5, check=0.25),
            fps_line(ts, 60, 16.7),
            video_memory_line(ts, 4096, 8192, 512, 16384),
            process_memory_line(ts, 9000, 5000),
        ]
        rows = list(frame_report.windows(lines))
        self.assertEqual(len(rows), 1)
        row = rows[0]
        self.assertEqual(row["card_lists"], 1.5)
        self.assertEqual(row["card_sync"], 0.5)
        self.assertEqual(row["card_check"], 0.25)
        self.assertEqual(row["prep_ask"], 0.3)
        self.assertEqual(row["ask_guard"], 0.2)
        self.assertEqual(row["ask_protect"], 0.4)
        self.assertEqual(row["vram_used_mb"], 4096)
        self.assertEqual(row["private_mb"], 9000)
        result = frame_report.summarize(rows)
        self.assertEqual(result["coverage"]["card_lists"], 1)
        self.assertEqual(result["peak_vram_used_mb"], 4096)
        self.assertEqual(result["peak_vram_budget_percent"], 50.0)

    def test_stale_detail_lines_do_not_attach(self):
        # A card meter line more than a second before the summary belongs to an
        # earlier tick and must not be attributed to this window.
        lines = [
            fps_line("2026-01-01T00:00:00Z", 60, 16.7),
            cardmeter_line("2026-01-01T00:00:01Z", lists=9.9),
            fps_line("2026-01-01T00:00:05Z", 60, 16.7),
        ]
        rows = list(frame_report.windows(lines))
        self.assertEqual(len(rows), 1)
        self.assertIsNone(rows[0].get("card_lists"))

    def test_offsets_midnight_fraction_and_exclusive_end(self):
        # Summaries are spaced so each has a positive estimated frame count;
        # the offsets and fractions still exercise the UTC conversion and the
        # exclusive end.
        lines = [fps_line("2025-12-31T23:59:50Z", 60, 16.7)]  # first: dropped
        for stamp in [
            "2025-12-31T21:00:00-03:00",          # -> 2026-01-01T00:00:00Z
            "2026-01-01T05:30:00.249999+05:30",   # -> 2026-01-01T00:00:00.249999Z
            "2026-01-01T00:00:00.250Z",           # == end, excluded
        ]:
            lines.append(fps_line(stamp, 60, 16.7))
        start = frame_report.timestamp("2026-01-01T01:00:00+01:00")
        end = frame_report.timestamp("2025-12-31T21:00:00.25-03:00")
        rows = list(frame_report.windows(lines, start, end))
        self.assertEqual([r["utc"] for r in rows], [
            "2026-01-01T00:00:00Z", "2026-01-01T00:00:00.249999Z",
        ])
        self.assertEqual(frame_report.summarize(rows)["end"], rows[-1]["utc"])

    def test_reject_bad_log_timestamp(self):
        for stamp in ["2026-01-01T00:00:00", "bad", "2026-01-01T00:00:00+03:60"]:
            line = fps_line(stamp, 60, 16.7)
            with self.subTest(stamp=stamp), self.assertRaisesRegex(ValueError, "line 1"):
                list(frame_report.windows([line]))

    def test_cli_preserves_dotted_output_stems(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            log = root / "run.log"
            log.write_text(
                fps_line("2026-01-01T00:00:00Z", 60, 16.7) + "\n"
                + fps_line("2026-01-01T00:00:05Z", 60, 16.7) + "\n",
                encoding="utf-8",
            )
            args = [sys.executable, frame_report.__file__, log,
                    "2026-01-01T00:00:00Z", "2026-01-01T00:01:00Z"]
            for stem in ("build-1.2.1", "build-1.2.2"):
                subprocess.run([*args, root / stem], check=True, capture_output=True)
                for ext in (".csv", ".json"):
                    self.assertTrue((root / (stem + ext)).is_file())
            repeat = subprocess.run([*args, root / stem], capture_output=True, text=True)
            self.assertEqual(repeat.returncode, 2)
            self.assertIn("Choose a new output name", repeat.stderr)

    def test_cli_rejects_invalid_intervals_before_writing(self):
        start = "2026-01-01T00:00:00Z"
        with tempfile.TemporaryDirectory() as folder:
            log = Path(folder) / "run.log"
            log.write_text("", encoding="utf-8")
            for end, message in [
                ("2026-01-01T01:00:00", "timestamp"),
                ("2026-02-30T01:00:00Z", "timestamp"),
                ("2026-01-01T01:00:00+01:00", "earlier"),
                ("2026-01-01T01:00:00+02:00", "earlier"),
            ]:
                with self.subTest(end=end):
                    result = subprocess.run(
                        [sys.executable, frame_report.__file__, log, start, end, Path(folder) / "out"],
                        capture_output=True, text=True,
                    )
                    self.assertEqual(result.returncode, 2)
                    self.assertIn(message, result.stderr)
            self.assertEqual(list(Path(folder).iterdir()), [log])

    def test_card_memory_is_recorded_and_peak_usage_is_reported(self):
        lines = [fps_line("2026-01-01T00:00:00Z", 60, 16.7)]
        batches = [
            ("2026-01-01T00:00:05Z", 4096, 8192, 512, 16384),
            ("2026-01-01T00:00:10Z", 7168, 8192, 1024, 16384),
            ("2026-01-01T00:00:15Z", None, None, None, None),
        ]
        for ts, vu, vb, su, sb in batches:
            lines.append(fps_line(ts, 60, 16.7))
            if vu is not None:
                lines.append(video_memory_line(ts, vu, vb, su, sb))
        rows = list(frame_report.windows(lines))
        self.assertEqual(len(rows), 3)
        self.assertEqual(rows[0]["vram_used_mb"], 4096)
        self.assertEqual(rows[1]["shared_used_mb"], 1024)
        self.assertNotIn("vram_used_mb", rows[2])
        result = frame_report.summarize(rows)
        self.assertEqual(result["peak_vram_used_mb"], 7168)
        self.assertEqual(result["peak_vram_budget_percent"], 87.5)
        self.assertEqual(result["peak_shared_used_mb"], 1024)
        self.assertEqual(result["peak_shared_budget_percent"], 6.25)
        self.assertEqual(result["coverage"]["vram_used_mb"], 2)
        self.assertEqual(result["coverage"]["shared_used_mb"], 2)

    def test_cli_reads_a_log_whatever_its_byte_order_mark(self):
        text = (
            fps_line("2026-01-01T00:00:00Z", 60, 16.7) + "\n"
            + fps_line("2026-01-01T00:00:05Z", 60, 16.7) + "\n"
            + video_memory_line("2026-01-01T00:00:05Z", 4096, 8192, 512, 16384) + "\n"
        )
        logs = {
            "utf-8": text.encode("utf-8"),
            "utf-8 with a mark": b"\xef\xbb\xbf" + text.encode("utf-8"),
            "utf-16 le": b"\xff\xfe" + text.encode("utf-16-le"),
            "utf-16 be": b"\xfe\xff" + text.encode("utf-16-be"),
        }
        for name, data in logs.items():
            with self.subTest(log=name), tempfile.TemporaryDirectory() as folder:
                log = Path(folder) / "run.log"
                log.write_bytes(data)
                result = subprocess.run(
                    [sys.executable, frame_report.__file__, log,
                     "2026-01-01T00:00:00Z", "2026-01-01T00:01:00Z", Path(folder) / "out"],
                    capture_output=True, text=True,
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                summary = json.loads(result.stdout)
                self.assertEqual(summary["frames"], 300)
                self.assertEqual(summary["peak_vram_used_mb"], 4096)
                self.assertEqual(summary["peak_vram_budget_percent"], 50.0)
                self.assertEqual(summary["peak_shared_used_mb"], 512)


if __name__ == "__main__":
    unittest.main()
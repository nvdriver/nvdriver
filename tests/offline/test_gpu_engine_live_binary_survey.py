from __future__ import annotations

import sys
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools"))
import _survey_trace_segments as survey  # noqa: E402
import hashlib
import importlib.util
import os
import subprocess
import sys
import tempfile
from unittest.mock import patch


class EngineLiveSurveyTests(unittest.TestCase):
    def test_trace_backed_requires_verified_complete_worker(self) -> None:
        entry = {"completed": True, "incomplete": False,
                 "transcript_identity_verified": True, "reads": 1, "writes": 0,
                 "read_provenance_counts": {"transcript": 1,
                                             "transcript-fallback": 0,
                                             "fixture": 0, "other": 0}}
        comparison = {"writes_classification": "exact_order_match",
                      "classification": "exact_order_match", "segments": [1],
                      "segment_attribution": [{"attribution": "execution_window"}]}
        self.assertTrue(survey.row_is_trace_backed(entry, comparison))
        for field, value in (("transcript_identity_verified", False), ("incomplete", True),
                             ("incomplete", None)):
            with self.subTest(field=field):
                self.assertFalse(survey.row_is_trace_backed(
                    {**entry, field: value}, comparison))

    @unittest.skipUnless(importlib.util.find_spec("unicorn"), "stock emulator is optional")
    def test_import_does_not_load_segment_map_for_other_modes(self) -> None:
        code = """
from pathlib import Path
read_text = Path.read_text
def guarded(self, *args, **kwargs):
    if self.name == 'original-trace-b3-segment-map.json':
        raise AssertionError('segment map read during import')
    return read_text(self, *args, **kwargs)
Path.read_text = guarded
import check_gpu_engine_live_binary
"""
        environment = dict(os.environ)
        environment["PYTHONPATH"] = str(ROOT / "tools")
        result = subprocess.run([sys.executable, "-c", code], cwd=ROOT,
                                env=environment, capture_output=True, text=True, timeout=30)
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_production_windows_do_not_promote_map_segment_boundaries(self) -> None:
        segments = [
            {"id": 12, "stage": "PreInit", "engine": "KernelGmmu+368",
             "first_line": 37591, "last_line": 37596},
            {"id": 13, "stage": "PreInit", "engine": "OBJBUS / KernelBus PreInitLocked",
             "first_line": 37597, "last_line": 37609},
            {"id": 22, "stage": "Init", "engine": "Pmgr InitLocked (I2C port reset)",
             "first_line": 48161, "last_line": 48181},
            {"id": 34, "stage": "Init", "engine": "KernelGmmu (called during BAR2 setup)",
             "first_line": 107705, "last_line": 107727},
        ]
        self.assertEqual(survey.CALLBACK_WINDOWS[(0xcc4c31, "PreInitLocked")],
                         (37591, 37603))
        self.assertEqual(survey.CALLBACK_WINDOWS[(0xcc4c31, "InitLocked")],
                         (107714, 107727))
        bus_pre = survey.prepare_trace_comparison(
            segments, "PreInit", "OBJBUS", "PreInitLocked", 0xcc4c31)
        bus_init = survey.prepare_trace_comparison(
            segments, "Init", "OBJBUS", "InitLocked", 0xcc4c31)
        objmc = survey.prepare_trace_comparison(
            segments, "Init", "OBJMC", "InitLocked", 0x9aad0e)
        self.assertEqual([s["id"] for s in bus_pre["segments"]], [12])
        self.assertEqual([s["id"] for s in bus_init["segments"]], [])
        self.assertEqual([s["id"] for s in objmc["segments"]], [22])
        self.assertEqual(bus_pre["segment_attribution"][1]["attribution"], "conflict")
        self.assertEqual(bus_init["segment_attribution"][0]["attribution"], "conflict")
        self.assertEqual(objmc["segment_attribution"][0]["map_label_relation"],
                         "other_or_unresolved_label")
        self.assertEqual(survey.comparison_segments(segments, [
            {"segment": 99, "attribution": "label_only"}]), [])

    def test_overlapping_windows_and_class_name_lookup_are_safe(self) -> None:
        segment = {"id": 1, "stage": "Init", "engine": "OBJMC InitLocked",
                   "first_line": 20, "last_line": 22}
        windows = {(0x9aad0e, "InitLocked"): (19, 23),
                   (0xcc4c31, "InitLocked"): (21, 25)}
        attribution = survey.attribute_trace_segments(
            [segment], "Init", "OBJMC", "InitLocked", windows)[0]
        self.assertEqual(attribution["attribution"], "conflict")

    def test_stop_fields_are_used_for_returned_worker_paths(self) -> None:
        result = survey.survey_stop_fields(
            {}, [], None, {"slot": "PreInitLocked", "body": 10}, "Load")
        self.assertEqual(result["last_callback"], {"slot": "PreInitLocked", "body": 10})
        self.assertNotIn("stopped_in", result)
        stopped = survey.survey_stop_fields(
            {"stopped_in": "Load"}, [], None, {"slot": "Load", "body": 11}, "Load")
        self.assertEqual(stopped["stopped_in"], "Load")

    def test_timeout_worker_record_has_unknown_context(self) -> None:
        row = survey.incomplete_worker_result(0x123456, "Load", "timeout", "timeout")
        self.assertFalse(row["completed"])
        self.assertIsNone(row["earlier_callbacks_context"])
        self.assertFalse(row["transcript_identity_verified"])
        self.assertEqual(row["context_state"], "not_returned")

    def test_not_dispatched_callback_is_not_reported_as_stopped_in(self) -> None:
        result = survey.target_not_dispatched_fields(
            {}, {"slot": "PreInitLocked", "body": 37356}, "Load")
        self.assertNotIn("stopped_in", result)
        self.assertEqual(result["last_callback"], {"slot": "PreInitLocked", "body": 37356})

    def test_worker_transcript_snapshot_survives_selected_path_replacement(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "b3-bar0.txt"
            original = b"R 1373a0 0xa\n"
            path.write_bytes(original)
            snapshot, fd, digest = survey.transcript_snapshot(path)
            try:
                path.write_bytes(b"W 1373a0 0xb\n")
                self.assertEqual(digest, hashlib.sha256(original).hexdigest())
                self.assertEqual(Path(f"/proc/self/fd/{fd}").read_bytes(), original)
            finally:
                import os
                os.close(fd)
                snapshot.close()

    def test_combined_segment_is_reported_ambiguous(self) -> None:
        segments = [{"id": 13, "stage": "PreInit (_nv031220rm)",
                    "engine": "OBJBUS / KernelBus PreInitLocked"}]
        matches, ambiguous = survey.select_trace_segments(
            segments, "PreInit", "OBJBUS", "PreInitLocked")
        self.assertEqual(matches, [])
        self.assertEqual([segment["id"] for segment in ambiguous], [13])

    @unittest.skipUnless(importlib.util.find_spec("unicorn"), "stock emulator is optional")
    def test_trace_comparison_reports_ambiguous_execution_window_segment(self) -> None:
        import check_gpu_engine_live_binary as production
        segment = {"id": 91, "stage": "PreInit (_nv031220rm)",
                   "engine": "OBJBUS / KernelBus PreInitLocked",
                   "first_line": 37591, "last_line": 37592}
        entry = {"class_id": "cc4c31", "class": "OBJBUS",
                 "slot": "PreInitLocked", "register_accesses": [],
                 "register_writes": []}
        with patch.object(production, "load_trace_segment_map",
                          return_value=([segment], "sealed")), \
             patch.object(production, "transcript_binding",
                          return_value=("selected", True)):
            comparison = production.trace_comparison(entry)
        self.assertEqual(comparison["segments"], [])
        self.assertEqual(comparison["candidate_segments"], [91])
        self.assertIn("combines multiple engines", comparison["unavailable_reason"])
        self.assertEqual(comparison["trace_reads"], [])
        self.assertEqual(comparison["trace_writes"], [])

    @unittest.skipUnless(importlib.util.find_spec("unicorn"), "stock emulator is optional")
    def test_trace_comparison_discloses_ambiguous_candidate_when_other_segment_matches(self) -> None:
        import check_gpu_engine_live_binary as production
        segments = [
            {"id": 90, "stage": "PreInit", "engine": "OBJBUS PreInitLocked",
             "first_line": 37591, "last_line": 37592},
            {"id": 91, "stage": "PreInit", "engine": "OBJBUS / KernelBus PreInitLocked",
             "first_line": 37593, "last_line": 37594},
        ]
        entry = {"class_id": "cc4c31", "class": "OBJBUS",
                 "slot": "PreInitLocked", "register_accesses": [],
                 "register_writes": []}
        with patch.object(production, "load_trace_segment_map",
                          return_value=(segments, "sealed")), \
             patch.object(production, "transcript_binding",
                          return_value=("selected", True)), \
             patch.object(production, "load_transcript", return_value=[]):
            comparison = production.trace_comparison(entry)
        self.assertEqual(comparison["segments"], [90])
        self.assertEqual(comparison["excluded_ambiguous_segments"], [91])
        self.assertIn("combined map segment omitted", comparison["excluded_ambiguous_reason"])

    def test_following_engines_envelope_is_reported_ambiguous(self) -> None:
        segments = [{"id": 74, "stage": "PostLoad",
                    "engine": "KernelBus PostLoad and following engines"}]
        matches, ambiguous = survey.select_trace_segments(
            segments, "PostLoad", "KernelBus", "PostLoad")
        self.assertEqual(matches, [])
        self.assertEqual([segment["id"] for segment in ambiguous], [74])

    def test_segment_30_combined_label_is_not_a_callback_window_exception(self) -> None:
        segments = [{"id": 30, "stage": "Init", "engine": "MemorySystem InitUnlocked / InitLocked"}]
        matches, ambiguous = survey.select_trace_segments(
            segments, "Init", "MemorySystem", "InitLocked")
        self.assertEqual(matches, [])
        self.assertEqual([segment["id"] for segment in ambiguous], [30])

    def test_object_offset_plus_is_not_a_combined_envelope(self) -> None:
        segments = [{"id": 29, "stage": "Init", "engine": "KernelGmmu+368 InitLocked"}]
        matches, ambiguous = survey.select_trace_segments(
            segments, "Init", "KernelGmmu", "InitLocked")
        self.assertEqual([segment["id"] for segment in matches], [29])
        self.assertEqual(ambiguous, [])

    def test_modified_selected_transcript_fails_binding(self) -> None:
        sealed = b"R 1373a0 0xa\n"
        digest = hashlib.sha256(sealed).hexdigest()
        self.assertTrue(survey.transcript_matches_digest(sealed, digest))
        self.assertFalse(survey.transcript_matches_digest(sealed + b"W 1373a0 0xa\n", digest))


if __name__ == "__main__":
    unittest.main()

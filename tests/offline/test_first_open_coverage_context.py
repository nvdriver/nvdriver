import sys
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools"))
import first_open_coverage  # noqa: E402


class FirstOpenCoverageContextTests(unittest.TestCase):
    def test_stopped_row_discloses_earlier_callback_context(self) -> None:
        report = {
            "counts_by_pass": {name: {"rows": 0, "instances": 0, "connected": 0,
                                       "verified-blocked": 0, "part": 0, "none": 0}
                                for name in ("PreInit", "Init", "PreLoad", "Load", "PostLoad")},
            "total": {"rows": 0, "instances": 0, "connected": 0,
                      "verified-blocked": 0, "part": 0, "none": 0},
            "verified_blocked": [],
            "ranking": [{"rank": 1, "class": "KernelGraphics", "slot": "PostLoad",
                         "part": None, "body": "_nv000000rm", "body_bytes": 1,
                         "call_tree": None, "verified_after_in_walk": 0,
                         "blocks_count": 0, "survey": {"completed": False,
                             "earlier_callbacks_context": [{"slot": "InitLocked"}],
                             "stopped": "target callback was not dispatched"},
                         "transcript": None}],
        }
        rendered = first_open_coverage.markdown(report)
        self.assertIn("stops after earlier same-class callbacks as context", rendered)

    def test_missing_worker_state_with_missing_context_is_incomplete(self) -> None:
        self.assertTrue(first_open_coverage.survey_row_incomplete({"completed": False}))
        self.assertFalse(first_open_coverage.survey_row_incomplete(
            {"completed": False, "earlier_callbacks_context": [],
             "worker_result_state": "returned"}))

    def test_explicit_false_with_missing_context_is_consistently_incomplete(self) -> None:
        for completed in (False, True):
            with self.subTest(completed=completed):
                observed = {"completed": completed, "incomplete": False,
                            "worker_result_state": "returned",
                            "earlier_callbacks_context": None,
                            "stopped": "worker context was omitted"}
                projected = first_open_coverage.survey_incomplete_projection(observed)
                self.assertTrue(projected["incomplete"])
                rendered = first_open_coverage.markdown(self.report_for(observed))
                self.assertEqual(projected["incomplete"],
                                 "incomplete (context unknown" in rendered)
                self.assertIn(
                    "incomplete (context unknown; earlier-callback context not returned)",
                    rendered)
                self.assertNotIn("stops without earlier same-class callbacks", rendered)

    def test_timeout_with_missing_context_is_rendered_incomplete(self) -> None:
        report = self.report_for({"completed": False, "worker_result_state": "timeout",
                                  "context_state": "not_returned",
                                  "earlier_callbacks_context": None,
                                  "stopped": "no end within 240 s; worker record not returned"})
        rendered = first_open_coverage.markdown(report)
        self.assertIn("incomplete (timeout; earlier-callback context not returned)", rendered)
        self.assertNotIn("without earlier same-class callbacks", rendered)

    def test_completed_row_discloses_nonempty_context(self) -> None:
        report = self.report_for({"completed": True, "statuses": ["0"],
                                  "earlier_callbacks_context": [{"slot": "InitLocked"}]})
        self.assertIn("completes with earlier same-class callbacks as context, status 0",
                      first_open_coverage.markdown(report))

    def test_timeout_summary_lists_all_jobs_outside_the_ranking_too(self) -> None:
        report = self.report_for({"completed": False, "worker_result_state": "timeout",
                                  "context_state": "not_returned",
                                  "earlier_callbacks_context": None})
        report["survey_worker_results"] = {
            "totals": {"requested": 146, "returned_identity_verified": 143,
                       "timed_out": 3, "harness_error": 0,
                       "timeout_seconds_per_job": 240},
            "completion_totals": {"completed": 105},
            "timeouts": [{"class": name, "slot": slot,
                          "context_state": "not_returned",
                          "transcript_identity_verified": False,
                          "stopped": "timeout"}
                         for name, slot in (("MemorySystem", "Load"),
                                            ("MemorySystem", "PostLoad"),
                                            ("OBJACR", "Load"))],
        }
        report["survey_worker_results"]["totals"]["timeout_cause"] = (
            "unknown; no partial worker diagnostics are returned")
        rendered = first_open_coverage.markdown(report)
        for label in ("MemorySystem | Load", "MemorySystem | PostLoad", "OBJACR | Load"):
            self.assertIn(label, rendered)
        self.assertIn("3 timed out at 240 s per job", rendered)
        self.assertIn("Timeout cause: unknown; no partial worker diagnostics are returned",
                      rendered)

    def test_empty_context_is_distinct_from_missing_context(self) -> None:
        report = self.report_for({"completed": False, "worker_result_state": "returned",
                                  "earlier_callbacks_context": [], "stopped": "target not dispatched"})
        self.assertIn("stops without earlier same-class callbacks", first_open_coverage.markdown(report))

    @staticmethod
    def report_for(survey):
        return {
            "counts_by_pass": {name: {"rows": 0, "instances": 0, "connected": 0,
                                       "verified-blocked": 0, "part": 0, "none": 0}
                                for name in ("PreInit", "Init", "PreLoad", "Load", "PostLoad")},
            "total": {"rows": 0, "instances": 0, "connected": 0,
                      "verified-blocked": 0, "part": 0, "none": 0},
            "verified_blocked": [],
            "ranking": [{"rank": 1, "class": "KernelGraphics", "slot": "PostLoad",
                         "part": None, "body": "_nv000000rm", "body_bytes": 1,
                         "call_tree": None, "verified_after_in_walk": 0,
                         "blocks_count": 0, "survey": survey, "transcript": None}],
        }


if __name__ == "__main__":
    unittest.main()

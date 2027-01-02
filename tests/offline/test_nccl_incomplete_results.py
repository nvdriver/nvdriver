import contextlib
import io
import json
from queue import Empty
import unittest
from unittest import mock

import test_nccl_parity_payloads as payloads


class IncompleteRankTests(unittest.TestCase):
    def test_missing_and_partial_results_report_failure(self):
        fixture = payloads.TestNcclParityPayloads()
        fixture.setUp()
        tool = fixture.tool
        rank_one = fixture.results[1]
        partial = {key: value for key, value in rank_one.items() if key != "broadcast_digest"}
        cases = (
            ([Empty()], "missing NCCL results for ranks [0, 1]"),
            ([rank_one, Empty()], "missing NCCL results for ranks [0]"),
            ([partial], "incomplete NCCL result for rank 1: missing ['broadcast_digest']"),
        )
        for responses, message in cases:
            with self.subTest(message=message):
                output = io.StringIO()
                context = mock.Mock()
                queue = context.Queue.return_value
                queue.get.side_effect = responses
                single = {"cuda_graph_matches_eager": True, "outputs_finite": True}
                with (
                    mock.patch.object(tool, "run_single_gpu_suite", return_value=single),
                    mock.patch.object(tool.mp, "get_context", return_value=context, create=True),
                    mock.patch.object(tool.mp, "spawn", create=True),
                    contextlib.redirect_stdout(output),
                ):
                    self.assertEqual(tool.main(), 1)
                self.assertEqual(queue.get.call_args_list, [mock.call(timeout=1)] * len(responses))
                report = json.loads(output.getvalue())
                self.assertFalse(report["passed"])
                self.assertFalse(report["nccl"]["all_synced"])
                self.assertEqual(report["error"], message)

"""Offline unit tests for tools/wip_cap_nudge.py (#4365)."""
import json
import os
import unittest
from contextlib import redirect_stderr
from io import StringIO
from unittest.mock import patch

from tools import wip_cap_nudge
from tools.wip_cap_nudge import (
    BOT_LOGIN,
    MARKER,
    author_already_nudged,
    has_bot_marker,
    run,
    select_targets,
)


class WipCapNudgeTests(unittest.TestCase):
    def test_negative_cap_is_rejected_before_run(self):
        stderr = StringIO()
        with patch.object(wip_cap_nudge, "run") as run_mock, redirect_stderr(stderr):
            with self.assertRaises(SystemExit) as raised:
                wip_cap_nudge.main(["--cap", "-1", "--dry"])
        self.assertEqual(raised.exception.code, 2)
        self.assertIn("non-negative integer", stderr.getvalue())
        run_mock.assert_not_called()

    def test_invalid_cap_and_limit_environment_values_are_clean_errors(self):
        for key, value in (("WIP_CAP", "abc"), ("WIP_CAP", "-1"),
                           ("WIP_LIMIT", "abc"), ("WIP_LIMIT", "-1")):
            with self.subTest(key=key, value=value):
                stderr = StringIO()
                with patch.dict(os.environ, {key: value}), patch.object(
                    wip_cap_nudge, "run"
                ) as run_mock, redirect_stderr(stderr):
                    with self.assertRaises(SystemExit) as raised:
                        wip_cap_nudge.main(["--dry"])
                self.assertEqual(raised.exception.code, 2)
                self.assertIn("non-negative integer", stderr.getvalue())
                self.assertNotIn("Traceback", stderr.getvalue())
                run_mock.assert_not_called()

    def test_zero_cap_is_valid(self):
        with patch.object(wip_cap_nudge, "run", return_value=0) as run_mock:
            self.assertEqual(wip_cap_nudge.main(["--cap", "0", "--dry"]), 0)
        self.assertEqual(run_mock.call_args.kwargs["cap"], 0)
        self.assertEqual(
            select_targets([{"number": 1, "author": "alice", "isDraft": False}], cap=0),
            [("alice", 1, 1)],
        )

    def test_select_targets_ignores_drafts_and_at_or_below_cap(self):
        prs = [
            {"number": 1, "author": "alice", "isDraft": False, "createdAt": "2026-12-28T01:00:00Z"},
            {"number": 2, "author": "alice", "isDraft": False, "createdAt": "2026-12-28T02:00:00Z"},
            {"number": 3, "author": "alice", "isDraft": True, "createdAt": "2026-12-28T03:00:00Z"},
            {"number": 4, "author": "bob", "isDraft": False, "createdAt": "2026-12-28T01:00:00Z"},
            {"number": 5, "author": "bob", "isDraft": False, "createdAt": "2026-12-28T02:00:00Z"},
            {"number": 6, "author": "bob", "isDraft": False, "createdAt": "2026-12-28T03:00:00Z"},
        ]
        self.assertEqual(select_targets(prs, cap=2), [("bob", 3, 6)])

    def test_limit_applies_to_eligible_nudges_without_starving_lower_ranked_authors(self):
        prs = [
            {"number": 10, "author": "alice", "isDraft": False, "createdAt": "2026-12-28T01:00:00Z"},
            {"number": 11, "author": "alice", "isDraft": False, "createdAt": "2026-12-28T02:00:00Z"},
            {"number": 12, "author": "alice", "isDraft": False, "createdAt": "2026-12-28T03:00:00Z"},
            {"number": 20, "author": "bob", "isDraft": False, "createdAt": "2026-12-28T01:00:00Z"},
            {"number": 21, "author": "bob", "isDraft": False, "createdAt": "2026-12-28T02:00:00Z"},
            {"number": 30, "author": "carol", "isDraft": False, "createdAt": "2026-12-28T01:00:00Z"},
            {"number": 31, "author": "carol", "isDraft": False, "createdAt": "2026-12-28T02:00:00Z"},
        ]
        posted = []

        def is_nudged(_repo, author):
            return author == "alice"

        def do_post(_repo, pr_num, count, cap):
            posted.append((pr_num, count, cap))

        n_dry = run(
            "nvdriver/nvdriver",
            cap=1,
            limit=1,
            dry=True,
            fetch=lambda _r: prs,
            is_nudged=is_nudged,
            do_post=do_post,
        )
        self.assertEqual(n_dry, 1)
        self.assertEqual(posted, [])

        # With limit=1 and highest-count author (alice) already nudged, bob is nudged (not starved)
        # and carol is deferred to the next run.
        n_live = run(
            "nvdriver/nvdriver",
            cap=1,
            limit=1,
            dry=False,
            fetch=lambda _r: prs,
            is_nudged=is_nudged,
            do_post=do_post,
        )
        self.assertEqual(n_live, 1)
        self.assertEqual(posted, [(21, 2, 1)])

    def test_bot_marker_requires_bot_author_and_incomplete_search_fails_closed(self):
        self.assertFalse(has_bot_marker([{"user": "someone-else", "body": f"quote {MARKER}"}]))
        self.assertTrue(has_bot_marker([{"user": BOT_LOGIN, "body": f"hello\n{MARKER}"}]))

        incomplete = json.dumps({"incomplete_results": True, "items": []})
        self.assertTrue(
            author_already_nudged(
                "nvdriver/nvdriver", "alice", gh_fn=lambda _args: incomplete
            )
        )

        empty = json.dumps({"incomplete_results": False, "items": []})
        self.assertFalse(
            author_already_nudged("nvdriver/nvdriver", "alice", gh_fn=lambda _args: empty)
        )

        truncated = json.dumps({"incomplete_results": False, "total_count": 2, "items": [{"number": 99}]})
        self.assertTrue(
            author_already_nudged(
                "nvdriver/nvdriver",
                "alice",
                gh_fn=lambda _args: truncated,
                fetch_comments=lambda _r, _n: [],
            )
        )

        found = json.dumps({"incomplete_results": False, "items": [{"number": 99}]})
        self.assertFalse(
            author_already_nudged(
                "nvdriver/nvdriver",
                "alice",
                gh_fn=lambda _args: found,
                fetch_comments=lambda _r, _n: [{"user": "human", "body": MARKER}],
            )
        )
        self.assertTrue(
            author_already_nudged(
                "nvdriver/nvdriver",
                "alice",
                gh_fn=lambda _args: found,
                fetch_comments=lambda _r, _n: [{"user": BOT_LOGIN, "body": MARKER}],
            )
        )


if __name__ == "__main__":
    unittest.main()

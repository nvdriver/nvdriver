import contextlib
import io
import subprocess
import unittest
from unittest.mock import call, patch

from tools import pr_labels


class LabelUpdateFailures(unittest.TestCase):
    def test_failed_add_keeps_old_label_and_failed_delete_keeps_replacement(self):
        endpoint = "repos/example/repo/issues/1/labels"
        add = call(["api", endpoint, "-f", "labels[]=size/XS"])
        delete = call(["api", "-X", "DELETE", endpoint + "/size%2FS"])
        for fail_on_add in (True, False):
            with self.subTest(fail_on_add=fail_on_add):
                labels = {"size/S"}

                def write(args):
                    if args == add.args[0]:
                        if fail_on_add:
                            raise subprocess.CalledProcessError(1, args, stderr="add rejected")
                        labels.add("size/XS")
                        return ""
                    if args == delete.args[0]:
                        raise subprocess.TimeoutExpired(args, 120, stderr=b"")
                    self.fail(f"unexpected command: {args}")

                stderr = io.StringIO()
                with (
                    patch.object(pr_labels, "repo_labels", return_value={"size/S", "size/XS"}),
                    patch.object(pr_labels, "fetch_files", return_value=[{"filename": "Makefile"}]),
                    patch.object(pr_labels, "fetch_labels", return_value=labels.copy()),
                    patch.object(pr_labels, "_gh", side_effect=write) as gh,
                    contextlib.redirect_stdout(io.StringIO()),
                    contextlib.redirect_stderr(stderr),
                ):
                    self.assertEqual(pr_labels.main(["--repo", "example/repo", "--pr", "1", "--apply"]), 1)

                self.assertEqual(gh.call_args_list, [add] if fail_on_add else [add, delete])
                self.assertEqual(labels, {"size/S"} if fail_on_add else {"size/S", "size/XS"})
                self.assertIn("#1 failed:", stderr.getvalue())
                self.assertIn("add rejected" if fail_on_add else "timed out", stderr.getvalue())

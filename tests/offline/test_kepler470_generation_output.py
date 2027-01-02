"""Synthetic catalogue rows and temporary output only."""

import contextlib
import io
from pathlib import Path
import tempfile
import unittest
from unittest import mock

from tools import generate_kepler470_rm_tables as generator


class Kepler470GenerationOutputTests(unittest.TestCase):
    def test_render_order_and_preserve_existing_output_on_invalid_catalogue(self):
        counts = {
            "internal_class_definitions": 2, "exported_methods": 2,
            "distinct_method_ids": 2, "exporting_class_definitions": 2,
            "resource_records": 2,
        }
        classes = [
            dict(internal_class_id=i, class_def_offset=i * 16, object_size=8,
                 external_class_ids=[i], create=None, destructor=None, ancestors=[],
                 exported_methods=[dict(id=i, flags=0, access=0, parameter_size=0,
                                        handler="_nv000001rm", handler_address=16)])
            for i in (2, 1)
        ]
        catalogue = {"classes": classes, "counts": counts}
        digest = "0" * 64
        with tempfile.TemporaryDirectory() as tmp, \
                mock.patch.object(generator, "EXPECTED_COUNTS", counts), \
                mock.patch.object(generator, "source_identity", return_value=(digest, 256)), \
                mock.patch.object(generator, "load_catalogue", return_value=(catalogue, digest, "")), \
                contextlib.redirect_stdout(io.StringIO()), \
                contextlib.redirect_stderr(io.StringIO()) as stderr:
            output = Path(tmp) / "tables.rs"
            args = ["--output", str(output)]
            self.assertEqual(generator.main(args), 0)
            original = output.read_bytes()
            self.assertIn(b"METHODS", original)
            classes.reverse()
            self.assertEqual(generator.main(args), 0)
            self.assertEqual(output.read_bytes(), original)
            classes[1]["internal_class_id"] = classes[0]["internal_class_id"]
            self.assertEqual(generator.main(args), 2)
            self.assertIn("duplicate internal class id", stderr.getvalue())
            self.assertEqual(output.read_bytes(), original)

"""Synthetic resource descriptor validation without formatting real output."""

import json
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from tools import generate_resources


class ResourceDefinitionTests(unittest.TestCase):
    def test_numeric_duplicate_cannot_mask_a_missing_descriptor(self):
        template = {
            'internal_class': '0x1',
            'allocation_parameter_size': 0,
            'required': False,
            'multi_instance': False,
            'any_parent': True,
            'flags': '0x0',
            'free_priority': 0,
            'required_rights_length': 0,
            'parent_internal_classes': [],
            'class_info': {'symbol': 'Synthetic'},
        }
        rows = [dict(template, external_class=hex(i)) for i in range(279)]
        rows[-1]['external_class'] = '0x0001'
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            source = root / 'input.json'
            source.write_text(json.dumps({
                'resources': rows, 'scope': 'synthetic', 'input_sha256': '0' * 64,
            }), encoding='utf-8')
            with (patch.object(generate_resources, 'ROOT', root),
                  patch.object(generate_resources, 'find_rustfmt', return_value='mock-rustfmt'),
                  patch.object(generate_resources.subprocess, 'check_output', return_value='synthetic') as formatter):
                with self.assertRaisesRegex(SystemExit, r'duplicate external resource class 0x1\b'):
                    generate_resources.main(['--input', str(source)])
            formatter.assert_not_called()
            self.assertFalse((root / 'src/nvidia/src/resources.rs').exists())
            self.assertFalse((root / 'reports/resource-metadata-provenance.json').exists())

"""Synthetic definition checks for the ABI generator."""

import unittest
from unittest.mock import patch

from tools import generate_abi


class AbiDefinitionTests(unittest.TestCase):
    def test_rejects_missing_nested_definition(self):
        definitions = [('Container', 12, [('nested', 'PciInfo', 0)])]
        with patch.object(generate_abi, 'S', definitions):
            with self.assertRaisesRegex(ValueError, r'Container\.nested references undefined PciInfo'):
                generate_abi.render_source()

    def test_rejects_duplicate_definitions(self):
        field = ('value', 'u32', 0)
        struct = ('Example', 4, [field])
        for definitions, diagnostic in (
            ([struct, struct], 'duplicate ABI struct: Example'),
            ([('Example', 4, [field, field])], r'duplicate ABI field: Example\.value'),
        ):
            with self.subTest(diagnostic=diagnostic), patch.object(generate_abi, 'S', definitions):
                with self.assertRaisesRegex(ValueError, diagnostic):
                    generate_abi.render_source()

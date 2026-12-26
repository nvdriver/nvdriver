import json
from pathlib import Path
import unittest
from unittest.mock import patch

workflow = Path(__file__).resolve().parents[2] / '.github/workflows/attribution.yml'
text = workflow.read_text().split("          python3 - <<'PYCODE'\n", 1)[1].split('          PYCODE\n', 1)[0]
namespace = {'__name__': 'attribution_test'}
exec('\n'.join(line[10:] if line.startswith('          ') else line for line in text.splitlines()), namespace)


def commit(n, message='ordinary prose', name='A Person', email='person@example.com'):
    return {'sha': f'{n:040x}', 'commit': {'message': message, 'author': {'name': name, 'email': email}}}


class AttributionTests(unittest.TestCase):
    def test_ai_trailers(self):
        for identity in ['Claude Opus 5.5 <noreply@anthropic.com>', 'Hermes Agent <x@y>', 'Grok Build <x@y>', 'Copilot <123+copilot@users.noreply.github.com>', 'OpenAI Codex <x@y>', 'Gemini <x@y>', 'Cursor <x@y>']:
            with self.subTest(identity=identity):
                self.assertTrue(namespace['check_commit'](commit(1, 'subject\n\n  cO-aUtHoReD-bY : ' + identity)))

    def test_humans_and_prose(self):
        for message in ['Claude Opus 5.5 was tested', 'Model-family: openai', 'Signed-off-by: Human <a@b>', 'Co-authored-by: Claude Smith <claude@example.com>', 'this is Co-authored-by: Copilot <x@y>']:
            self.assertFalse(namespace['check_commit'](commit(1, message)), message)
        self.assertTrue(namespace['check_commit'](commit(2, name='Grok Build')))
        self.assertTrue(namespace['check_commit'](commit(3, email='noreply@anthropic.com')))

    def test_pagination_and_incomplete(self):
        commits = [commit(n) for n in range(1, 202)]
        with patch.dict(namespace, {'api': lambda path: commits[(int(path.rsplit('=', 1)[1])-1)*100:int(path.rsplit('=', 1)[1])*100]}):
            self.assertEqual(namespace['collect']('/pulls/1/commits', 201), commits)
            with self.assertRaises(ValueError):
                namespace['collect']('/pulls/1/commits', 202)
        with patch.dict(namespace, {'api': lambda path: [commit(1)]}):
            with self.assertRaises(ValueError):
                namespace['collect']('/pulls/1/commits', 101)

    def test_non_head_commit_and_compare(self):
        commits = [commit(1, 'Co-authored-by: Hermes Agent <x@y>'), commit(2)]
        with patch.dict(namespace, {'api': lambda path: {'total_commits': 2, 'commits': commits}}):
            found = namespace['collect']('/compare/a...b', 2, compare=True)
            self.assertEqual([c['sha'] for c in found if namespace['check_commit'](c)], [commits[0]['sha']])
        with patch.dict(namespace, {'api': lambda path: {'total_commits': 3, 'commits': commits}}):
            with self.assertRaises(ValueError):
                namespace['collect']('/compare/a...b', 2, compare=True)

    def test_malformed(self):
        for item in [{}, {'sha': 'bad', 'commit': {}}, commit(1, None), commit(1, name='')]:
            with self.assertRaises((ValueError, KeyError, TypeError)):
                namespace['check_commit'](item)

    def test_actual_3243_if_provided(self):
        import os
        path = os.environ.get('ATTRIBUTION_3243_FIXTURE')
        if not path:
            self.skipTest('set ATTRIBUTION_3243_FIXTURE to API fixture')
        for item in json.loads(Path(path).read_text()):
            self.assertTrue(namespace['check_commit'](item), item['sha'])


if __name__ == '__main__':
    unittest.main()

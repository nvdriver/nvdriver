import json
from pathlib import Path
import unittest
from unittest.mock import Mock, patch

workflow = Path(__file__).resolve().parents[2] / '.github/workflows/attribution.yml'
text = workflow.read_text().split("          python3 - <<'PYCODE'\n", 1)[1].split('          PYCODE\n', 1)[0]
namespace = {'__name__': 'attribution_test'}
exec('\n'.join(line[10:] if line.startswith('          ') else line for line in text.splitlines()), namespace)


def commit(n, message='ordinary prose', name='A Person', email='person@example.com'):
    return {'sha': f'{n:040x}', 'commit': {'message': message, 'author': {'name': name, 'email': email}}}


class AttributionTests(unittest.TestCase):
    def test_ai_trailers(self):
        for identity in ['Claude Opus 5.5 <noreply@anthropic.com>', 'Claude 4 <noreply@example.com>', 'Gemini 2.5 Pro <x@y>', 'Gemini AI <x@y>', 'A Person <123+gemini[bot]@users.noreply.github.com>', 'Hermes Agent <x@y>', 'Grok Build <x@y>', 'Copilot <123+copilot@users.noreply.github.com>', 'OpenAI Codex <x@y>', 'Gemini <x@y>', 'Cursor <x@y>']:
            with self.subTest(identity=identity):
                self.assertTrue(namespace['check_commit'](commit(1, 'subject\n\n  cO-aUtHoReD-bY : ' + identity)))

    def test_humans_and_prose(self):
        for message in ['Claude Opus 5.5 was tested', 'Model-family: openai', 'Signed-off-by: Human <a@b>', 'Co-authored-by: Claude Smith <claude@example.com>', 'Co-authored-by: Gemini Smith <human@example.com>', 'Co-authored-by: Gemini Jones <gemini@example.com>', 'this is Co-authored-by: Copilot <x@y>']:
            self.assertFalse(namespace['check_commit'](commit(1, message)), message)
        self.assertFalse(namespace['check_commit'](commit(1, name='Gemini Smith')))
        self.assertFalse(namespace['check_commit'](commit(1, name='Claude Smith')))
        self.assertTrue(namespace['check_commit'](commit(2, name='Grok Build')))
        self.assertTrue(namespace['check_commit'](commit(2, name='Claude 4')))
        self.assertTrue(namespace['check_commit'](commit(3, email='noreply@anthropic.com')))

    def test_trailer_line_endings(self):
        for before, after in (('\n\n', '\n'), ('\r\n\r\n', '\r\n'),
                              ('\n\r\n', '\r\n'), ('\r\n\r\n', '\n'),
                              ('\r\n\r\n', ''), ('\r\r', '\r')):
            with self.subTest(before=before, after=after):
                template = 'Subject' + before + '\tCo-Authored-By : {}' + after
                self.assertTrue(namespace['check_commit'](commit(1, template.format('Claude 4 <noreply@example.com>'))))
                self.assertFalse(namespace['check_commit'](commit(1, template.format('Gemini Smith <human@example.com>'))))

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

    def test_base_policy_and_failure(self):
        import base64
        import os
        import urllib.error
        base = 'a' * 40
        event = {'pull_request': {'base': {'sha': base}}}
        source = "          python3 - <<'PYCODE'\n          raise ValueError('base executed')\n          PYCODE\n"
        payload = {'type': 'file', 'encoding': 'base64', 'content': base64.b64encode(source.encode()).decode()}
        with patch.dict(os.environ, {}, clear=True), patch.dict(namespace, {'api': lambda path: payload}):
            with self.assertRaisesRegex(ValueError, 'base executed'):
                namespace['run_base_policy'](event, 'pull_request')
        def missing(path):
            if path.startswith('/contents/.github/workflows/attribution.yml'):
                raise urllib.error.HTTPError(path, 404, 'missing', {}, None)
            if path.startswith('/commits/'):
                return {'sha': base}
            return [{'name': 'other.yml'}]
        with patch.dict(os.environ, {}, clear=True), patch.dict(namespace, {'api': missing}):
            self.assertFalse(namespace['run_base_policy'](event, 'pull_request'))
        def inconsistent(path):
            if path.startswith('/contents/.github/workflows?'):
                return [{'name': 'attribution.yml'}]
            return missing(path)
        with patch.dict(os.environ, {}, clear=True), patch.dict(namespace, {'api': inconsistent}):
            with self.assertRaises(ValueError):
                namespace['run_base_policy'](event, 'pull_request')
        with patch.dict(os.environ, {}, clear=True), patch.dict(namespace, {'api': lambda path: (_ for _ in ()).throw(OSError('API unavailable'))}):
            with self.assertRaises(OSError):
                namespace['run_base_policy'](event, 'pull_request')

    def test_pr_sha_and_non_head_commit(self):
        import os
        import tempfile
        base, head, merge = 'a' * 40, 'b' * 40, 'c' * 40
        event = {'number': 42, 'pull_request': {'base': {'sha': base}, 'head': {'sha': head}}}
        pr = {'base': {'sha': base}, 'head': {'sha': head}, 'title': 'Normal title', 'body': '', 'commits': 2}
        commits = [commit(1), commit(2)]
        commits[1]['sha'] = head
        run_commit = {'sha': merge, 'parents': [{'sha': base}, {'sha': head}]}

        def api(path):
            if path == '/commits/' + merge:
                return run_commit
            if path == '/pulls/42':
                return pr
            raise AssertionError(path)

        with tempfile.NamedTemporaryFile(mode='w', encoding='utf-8') as f:
            env = {'GITHUB_EVENT_PATH': f.name, 'GITHUB_EVENT_NAME': 'pull_request', 'GITHUB_SHA': merge}
            replacements = {'run_base_policy': lambda event, kind: False, 'api': api, 'collect': lambda path, count: commits}
            with patch.dict(os.environ, env, clear=True), patch.dict(namespace, replacements):
                for stale in (None, 'd' * 40):
                    with self.subTest(merge_commit_sha=stale):
                        event['pull_request']['merge_commit_sha'] = stale
                        f.seek(0)
                        json.dump(event, f)
                        f.truncate()
                        f.flush()
                        namespace['main']()

                for field, prefix, suffix in (('title', '', '\r\n'), ('body', 'Summary\n\r\n', '\r\n')):
                    with self.subTest(field=field):
                        with patch.dict(pr, {field: prefix + 'Co-authored-by: Copilot <x@y>' + suffix}):
                            with self.assertRaisesRegex(ValueError, 'AI co-author in PR title or body'):
                                namespace['main']()
                        with patch.dict(pr, {field: prefix + 'Co-authored-by: Claude Smith <human@example.com>' + suffix}):
                            namespace['main']()

                for parents in ([head, base], [base, 'e' * 40], [base], [base, head, head]):
                    with self.subTest(parents=parents), patch.dict(run_commit, parents=[{'sha': sha} for sha in parents]):
                        with self.assertRaisesRegex(ValueError, 'does not match event base and head'):
                            namespace['main']()
                with patch.dict(run_commit, sha='f' * 40):
                    with self.assertRaisesRegex(ValueError, 'does not match event base and head'):
                        namespace['main']()
                with patch.dict(run_commit, {'sha': merge}, clear=True):
                    with self.assertRaises(KeyError):
                        namespace['main']()
                with patch.dict(namespace, {'api': Mock(side_effect=OSError('API unavailable'))}):
                    with self.assertRaisesRegex(OSError, 'API unavailable'):
                        namespace['main']()
                changed_pr = {**pr, 'head': {'sha': 'e' * 40}}
                with patch.dict(namespace, {'api': Mock(side_effect=[run_commit, changed_pr])}):
                    with self.assertRaisesRegex(ValueError, 'PR refs changed'):
                        namespace['main']()
                with patch.dict(namespace, {'api': Mock(side_effect=[run_commit, pr, changed_pr])}):
                    with self.assertRaisesRegex(ValueError, 'PR changed during check'):
                        namespace['main']()
                commits[0]['commit']['message'] = 'Co-authored-by: Claude 4 <noreply@example.com>'
                with self.assertRaisesRegex(ValueError, 'AI author or co-author'):
                    namespace['main']()
                commits[1]['sha'] = 'e' * 40
                with self.assertRaisesRegex(ValueError, 'head missing'):
                    namespace['main']()

    def test_merge_group_sha(self):
        import os
        import tempfile
        event = {'merge_group': {'base_sha': 'a' * 40, 'head_sha': 'b' * 40}}
        with tempfile.NamedTemporaryFile(mode='w', encoding='utf-8') as f:
            json.dump(event, f)
            f.flush()
            env = {'GITHUB_EVENT_PATH': f.name, 'GITHUB_EVENT_NAME': 'merge_group', 'GITHUB_SHA': 'c' * 40}
            with patch.dict(os.environ, env, clear=True), patch.dict(namespace, {'run_base_policy': lambda event, kind: False}):
                with self.assertRaisesRegex(ValueError, 'merge group refs'):
                    namespace['main']()

    def test_actual_3243_if_provided(self):
        import os
        path = os.environ.get('ATTRIBUTION_3243_FIXTURE')
        if not path:
            self.skipTest('set ATTRIBUTION_3243_FIXTURE to API fixture')
        for item in json.loads(Path(path).read_text()):
            self.assertTrue(namespace['check_commit'](item), item['sha'])
            message = item['commit']['message'].rstrip('\r\n')
            for eol in ('\n', '\r\n'):
                with self.subTest(sha=item['sha'], eol=eol):
                    converted = eol.join(message.splitlines()) + eol
                    with patch.dict(item['commit'], message=converted):
                        self.assertTrue(namespace['check_commit'](item), item['sha'])


if __name__ == '__main__':
    unittest.main()

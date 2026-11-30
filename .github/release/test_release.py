import copy
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

SCRIPT = Path(__file__).with_name('release.sh').resolve()
REPO = 'project-minigraf/minigraf'
INDEX_URL = 'https://index.crates.io/mi/ni/minigraf'
SHA = '8ef9d46c6b3d0023cea7a9a4613f20032d484866'
OLD_SHA = 'cbd56af5bb32b8201a4c3c4bbfd636042c93b9f3'
WORKFLOWS = {
    'rust.yml': 'Rust', 'wasm.yml': 'WASM', 'lint.yml': 'Lint',
    'coverage-gates.yml': 'Coverage Gates', 'policy.yml': 'Policy',
    'binary-size.yml': 'Binary Size',
}
RUN112 = {
    'id': 44262102627, 'run_number': 112, 'workflow_id': 260892425,
    'name': 'Release', 'path': '.github/workflows/release.yml',
    'event': 'push', 'status': 'completed', 'conclusion': 'success',
    'head_branch': 'v2.0.12', 'head_sha': SHA,
    'repository': {'full_name': REPO, 'fork': False},
    'head_repository': {'full_name': REPO, 'fork': False},
}

# Only external commands are replaced; jq and the release script run normally.
FAKE = '''#!/usr/bin/env python3
import json, os, pathlib, sys
root = pathlib.Path(os.environ['FIXTURE'])
state = json.loads((root / 'state.json').read_text())
tool = pathlib.Path(sys.argv[0]).name
args = sys.argv[1:]
if tool == 'gh':
    assert args[0] == 'api', args
    endpoint = args[1]
    if endpoint.endswith('/dispatches'):
        with (root / 'events.jsonl').open('a') as f:
            f.write(json.dumps('dispatch') + '\\n')
        with (root / 'dispatches.jsonl').open('a') as f:
            f.write(json.dumps(args) + '\\n')
        sys.exit(0)
    if endpoint not in state['api']:
        sys.exit('Unexpected API request: ' + endpoint)
    response = state['api'][endpoint]
    if response == 'ERROR':
        sys.exit(1)
    if '/runs?' in endpoint:
        assert args[2:] == ['--paginate', '--slurp'], args
    print(json.dumps(response))
elif tool == 'curl':
    with (root / 'curl.jsonl').open('a') as f:
        f.write(json.dumps(args) + '\\n')
    url = args[-1]
    with (root / 'events.jsonl').open('a') as f:
        f.write(json.dumps(url) + '\\n')
    if url == 'https://index.crates.io/mi/ni/minigraf':
        responses = state['index']
    elif url.startswith('https://crates.io/api/v1/crates/minigraf/'):
        responses = state['crates']
    else:
        sys.exit('Unexpected curl request: ' + url)
    response = responses.pop(0) if len(responses) > 1 else responses[0]
    (root / 'state.json').write_text(json.dumps(state))
    if response == 'ERROR':
        sys.exit(22)
    if url == 'https://index.crates.io/mi/ni/minigraf':
        sys.stdout.write(response['body'])
        if '--write-out' in args:
            sys.stdout.write(args[args.index('--write-out') + 1]
                             .replace('%{http_code}', str(response['status'])))
        sys.exit(response['exit_code'])
    else:
        print(json.dumps(response))
elif tool == 'sleep':
    seconds = int(args[0])
    with (root / 'sleeps').open('a') as f:
        f.write(str(seconds) + '\\n')
    state['clock'] += seconds
    (root / 'state.json').write_text(json.dumps(state))
elif tool == 'date':
    assert args == ['+%s'], args
    print(state['clock'])
'''


def runs_url(filename, sha=SHA):
    return f'repos/{REPO}/actions/workflows/{filename}/runs?head_sha={sha}&event=push&per_page=100'


def index_response(*rows, status=200, exit_code=0):
    return {'body': ''.join(json.dumps(row) + '\n' for row in rows),
            'status': status, 'exit_code': exit_code}


class ReleaseTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        for tool in ['gh', 'curl', 'sleep', 'date']:
            path = self.root / tool
            path.write_text(FAKE)
            path.chmod(0o755)
        self.env = dict(os.environ, PATH=f'{self.root}:{os.environ["PATH"]}',
                        FIXTURE=str(self.root), GITHUB_REPOSITORY=REPO,
                        GITHUB_EVENT_NAME='workflow_run',
                        GITHUB_EVENT_PATH=str(self.root / 'event.json'),
                        GITHUB_OUTPUT=str(self.root / 'output'))
        self.event = {'workflow_run': copy.deepcopy(RUN112)}
        api = {
            f'repos/{REPO}/commits/refs%2Ftags%2Fv2.0.12': {'sha': SHA},
            f'repos/{REPO}/actions/workflows/release.yml': {'id': 260892425},
            f'repos/{REPO}/contents/.github/workflows?ref={SHA}':
                [{'name': filename} for filename in WORKFLOWS],
            runs_url('release.yml'): [{'workflow_runs': [RUN112]}],
        }
        for filename, name in WORKFLOWS.items():
            run = dict(RUN112, id=100, name=name, path=f'.github/workflows/{filename}',
                       head_branch='main')
            api[runs_url(filename)] = [{'workflow_runs': [run]}]
        self.state = {'api': api, 'clock': 0, 'crates': [{'version': {'num': '2.0.12'}}]}
        self.state['index'] = [index_response({'vers': '2.0.12', 'yanked': False})]

    def run_script(self, *args):
        (self.root / 'state.json').write_text(json.dumps(self.state))
        (self.root / 'event.json').write_text(json.dumps(self.event))
        result = subprocess.run(['bash', str(SCRIPT), *args], env=self.env,
                                text=True, capture_output=True, timeout=10)
        self.state = json.loads((self.root / 'state.json').read_text())
        return result

    def cascade(self):
        result = self.run_script('prepare')
        output = self.root / 'output'
        if result.returncode or not output.exists():
            return result
        fields = dict(line.split('=', 1) for line in output.read_text().splitlines())
        result = self.run_script('wait', fields['tag'])
        if result.returncode:
            return result
        return self.run_script('dispatch', fields['tag'])

    def dispatches(self):
        path = self.root / 'dispatches.jsonl'
        return [json.loads(line) for line in path.read_text().splitlines()] if path.exists() else []

    def assert_successful_dispatch(self, tag='v2.0.12'):
        result = self.cascade()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.dispatches(), [
            ['api', f'repos/{REPO.rsplit("/", 1)[0]}/{repo}/dispatches',
             '-f', 'event_type=core-release', '-f', f'client_payload[version]={tag}']
            for repo in ['minigraf-python', 'minigraf-node', 'minigraf-wasm',
                         'minigraf-java', 'minigraf-android', 'minigraf-swift', 'minigraf-c']
        ])

    def test_cancelled_release_111_dispatches_nothing(self):
        self.event['workflow_run'].update(id=44260756151, run_number=111,
                                         head_sha=OLD_SHA, conclusion='cancelled')
        result = self.cascade()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.dispatches(), [])
        self.assertFalse((self.root / 'curl.jsonl').exists())

    def test_successful_release_112_preserves_payload(self):
        self.assert_successful_dispatch()

    def test_delayed_indexing_including_http_failure_and_wrong_version(self):
        self.state['index'] = [
            index_response(status=404, exit_code=22), index_response(),
            index_response({'vers': '2.0.11', 'yanked': False}),
            index_response({'vers': '2.0.12', 'yanked': False}),
        ]
        self.assert_successful_dispatch()
        self.assertEqual((self.root / 'sleeps').read_text(), '10\n20\n40\n')
        calls = [json.loads(line) for line in (self.root / 'curl.jsonl').read_text().splitlines()]
        self.assertEqual(len(calls), 4)
        for args in calls:
            self.assertIn(INDEX_URL, args)
            self.assertIn('User-Agent: minigraf-cascade/1.0', args)
            self.assertIn('Cache-Control: no-cache', args)

    def test_indexing_timeout_dispatches_nothing(self):
        self.state['index'] = [index_response()]
        result = self.cascade()
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.dispatches(), [])
        self.assertEqual(self.state['clock'], 3600)

    def test_invalid_release_provenance(self):
        mutations = [
            {'event': 'pull_request'}, {'event': 'workflow_dispatch'},
            {'head_branch': 'main'}, {'head_branch': 'v3.0.0-;echo bad'},
            {'head_sha': OLD_SHA}, {'workflow_id': 99},
            {'path': '.github/workflows/imposter.yml'},
            {'repository': {'full_name': 'fork/minigraf', 'fork': True}},
            {'head_repository': {'full_name': 'fork/minigraf', 'fork': True}},
            {'head_repository': {'full_name': REPO, 'fork': True}},
        ]
        for mutation in mutations:
            with self.subTest(mutation=mutation):
                self.event['workflow_run'] = dict(RUN112, **mutation)
                result = self.cascade()
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(self.dispatches(), [])

    def prepare_alpha(self):
        self.event['workflow_run']['head_branch'] = 'v3.0.0-alpha'
        self.state['api'][f'repos/{REPO}/commits/refs%2Ftags%2Fv3.0.0-alpha'] = {'sha': SHA}
        self.state['crates'] = [{'version': {'num': '3.0.0-alpha'}}]

    def test_api_ready_cascade_waits_for_sparse_index(self):
        self.prepare_alpha()
        self.state['index'] = [
            index_response({'vers': '2.0.12', 'yanked': False}),
            index_response({'vers': '2.0.12', 'yanked': False},
                           {'vers': '3.0.0-alpha', 'yanked': False},
                           {'vers': '3.0.0-alpha2', 'yanked': False}),
        ]
        self.assert_successful_dispatch('v3.0.0-alpha')
        events = [json.loads(line) for line in (self.root / 'events.jsonl').read_text().splitlines()]
        self.assertEqual(events, [INDEX_URL, INDEX_URL] + ['dispatch'] * 7)
        self.assertEqual((self.root / 'sleeps').read_text(), '10\n')

    def test_yanked_alpha_dispatches_nothing(self):
        self.prepare_alpha()
        self.state['index'] = [index_response({'vers': '3.0.0-alpha', 'yanked': True})]
        result = self.cascade()
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.dispatches(), [])
        self.assertEqual(self.state['clock'], 3600)

    def test_near_miss_alpha_dispatches_nothing(self):
        self.prepare_alpha()
        self.state['index'] = [index_response({'vers': '3.0.0-alpha2', 'yanked': False})]
        result = self.cascade()
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.dispatches(), [])
        self.assertEqual(self.state['clock'], 3600)

    def test_http_errors_and_partial_index_responses_are_retried(self):
        ready = index_response({'vers': '2.0.12', 'yanked': False})
        self.state['index'] = [
            dict(ready, status=500, exit_code=22),
            dict(ready, status=206),
            dict(ready, exit_code=18),
            dict(ready, body=ready['body'] + '{"vers":'),
            ready,
        ]
        self.assert_successful_dispatch()
        events = [json.loads(line) for line in (self.root / 'events.jsonl').read_text().splitlines()]
        self.assertEqual(events, [INDEX_URL] * 5 + ['dispatch'] * 7)
        self.assertEqual((self.root / 'sleeps').read_text(), '10\n20\n40\n80\n')

    def test_manual_recovery_requires_successful_release(self):
        self.env['GITHUB_EVENT_NAME'] = 'workflow_dispatch'
        self.event = {'inputs': {'tag': 'v2.0.12'}}
        self.assert_successful_dispatch()

    def test_manual_recovery_without_release_dispatches_nothing(self):
        self.env['GITHUB_EVENT_NAME'] = 'workflow_dispatch'
        self.event = {'inputs': {'tag': 'v2.0.12'}}
        self.state['api'][runs_url('release.yml')] = [{'workflow_runs': []}]
        result = self.cascade()
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.dispatches(), [])

    def test_gate_rejects_unsuccessful_or_wrong_commit_ci(self):
        for mutation in [
            {'conclusion': 'failure'}, {'conclusion': 'cancelled'},
            {'conclusion': 'skipped'}, {'status': 'in_progress', 'conclusion': None},
            {'head_sha': OLD_SHA}, {'event': 'schedule'},
            {'head_repository': {'full_name': 'fork/minigraf', 'fork': True}},
        ]:
            with self.subTest(mutation=mutation):
                runs = self.state['api'][runs_url('policy.yml')][0]['workflow_runs']
                runs[:] = [dict(RUN112, id=100, name='Policy',
                                path='.github/workflows/policy.yml', **mutation)]
                result = self.run_script('gate', 'v2.0.12', SHA)
                self.assertNotEqual(result.returncode, 0)

    def test_gate_rejects_missing_run_and_api_failure(self):
        for response in [{'workflow_runs': []}, 'ERROR']:
            self.state['api'][runs_url('wasm.yml')] = [response] if isinstance(response, dict) else response
            self.assertNotEqual(self.run_script('gate', 'v2.0.12', SHA).returncode, 0)

    def test_gate_uses_latest_run_across_pages(self):
        old = copy.deepcopy(self.state['api'][runs_url('rust.yml')][0]['workflow_runs'][0])
        newer = dict(old, id=101, conclusion='failure')
        self.state['api'][runs_url('rust.yml')] = [
            {'workflow_runs': [old]}, {'workflow_runs': [newer]}]
        self.assertNotEqual(self.run_script('gate', 'v2.0.12', SHA).returncode, 0)

    def test_gate_skips_workflows_absent_from_tagged_commit(self):
        self.state['api'][f'repos/{REPO}/contents/.github/workflows?ref={SHA}'] = [{'name': 'rust.yml'}]
        result = self.run_script('gate', 'v2.0.12', SHA)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn('Skipping WASM', result.stdout)

    def test_failed_ci_blocks_cascade_before_crates_io(self):
        self.state['api'][runs_url('lint.yml')][0]['workflow_runs'][0]['conclusion'] = 'failure'
        result = self.cascade()
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.dispatches(), [])
        self.assertFalse((self.root / 'curl.jsonl').exists())

    def test_no_required_workflows_cannot_pass_vacuously(self):
        self.state['api'][f'repos/{REPO}/contents/.github/workflows?ref={SHA}'] = []
        self.assertNotEqual(self.run_script('gate', 'v2.0.12', SHA).returncode, 0)

    def test_gate_checks_tag_sha(self):
        self.assertNotEqual(self.run_script('gate', 'v2.0.12', OLD_SHA).returncode, 0)


if __name__ == '__main__':
    unittest.main()

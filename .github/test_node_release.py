import hashlib
import base64
import io
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch
import zipfile
import tarfile
import shutil
from urllib.error import HTTPError
from urllib.parse import quote

import node_release as pipeline
import release
import storage


class NodeArtifacts(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)

    def tarballs(self, version='3.0.0-alpha'):
        for name in pipeline.SETTINGS['packages']:
            package = {'name': name, 'version': version}
            entries = {}
            if name == 'minigraf':
                package['optionalDependencies'] = {p: version for p in pipeline.SETTINGS['packages'] if p != name}
                entries = {'package/minigraf.js': b'loader', 'package/minigraf.d.ts': b'types'}
            else:
                entries['package/minigraf.' + name.split('/')[1] + '.node'] = b'native'
            entries['package/package.json'] = json.dumps(package).encode()
            path = self.root / (name.replace('@', '').replace('/', '-') + '-' + version + '.tgz')
            with tarfile.open(path, 'w:gz') as archive:
                for key, data in entries.items():
                    info = tarfile.TarInfo(key)
                    info.size = len(data)
                    archive.addfile(info, io.BytesIO(data))
        return self.root

    def test_exact_five_package_set_and_embedded_versions(self):
        self.tarballs()
        result = pipeline.check_tarballs(self.root, '3.0.0-alpha')
        self.assertEqual(sorted(result), sorted(pipeline.SETTINGS['packages']))
        with self.assertRaisesRegex(release.ReleaseError, 'version'):
            pipeline.check_tarballs(self.root, '3.0.0-beta')
        (self.root / 'minigraf-linux-x64-gnu-3.0.0-alpha.tgz').unlink()
        with self.assertRaisesRegex(release.ReleaseError, 'package set'):
            pipeline.check_tarballs(self.root, '3.0.0-alpha')

    def test_root_binary_and_wrong_optional_dependency_are_rejected(self):
        for change in ['binary', 'dependency']:
            self.tarballs()
            path = self.root / 'minigraf-3.0.0-alpha.tgz'
            pkg = {'name': 'minigraf', 'version': '3.0.0-alpha', 'optionalDependencies':
                   {p: '3.0.0-alpha' for p in pipeline.SETTINGS['packages'] if p != 'minigraf'}}
            if change == 'dependency':
                pkg['optionalDependencies']['@minigraf/linux-x64-gnu'] = '2.0.12'
            with tarfile.open(path, 'w:gz') as archive:
                data = json.dumps(pkg).encode()
                info = tarfile.TarInfo('package/package.json'); info.size = len(data)
                archive.addfile(info, io.BytesIO(data))
                if change == 'binary':
                    archive.addfile(tarfile.TarInfo('package/stale.node'), io.BytesIO(b''))
            with self.subTest(change=change), self.assertRaises(release.ReleaseError):
                pipeline.check_tarballs(self.root, '3.0.0-alpha')

    def test_stamp_keeps_existing_five_package_script_and_readme_sync(self):
        repo = Path(__file__).resolve().parent.parent
        for name in ['scripts', 'packages', 'consumer-test']:
            shutil.copytree(repo / name, self.root / name)
        for name in ['package.json', 'README.md']:
            shutil.copy2(repo / name, self.root / name)
        for tag, expected in [('v3.0.0-alpha', 'npm install minigraf@3.0.0-alpha'),
                              ('v3.0.0', 'npm install minigraf')]:
            pipeline.stamp_node(self.root, release.version(tag))
            pkg = json.loads((self.root / 'package.json').read_text())
            self.assertEqual(pkg['version'], tag[1:])
            self.assertEqual(set(pkg['optionalDependencies'].values()), {tag[1:]})
            install = re.search(r'^npm install minigraf.*$', (self.root / 'README.md').read_text(), re.M)[0]
            self.assertEqual(install, expected)
            subprocess.run([sys.executable, '-I', 'consumer-test/readme_sync.py', 'README.md',
                            'consumer-test/quickstart.mjs'], cwd=self.root, check=True, capture_output=True)

    def test_sealing_rejects_missing_or_different_consumer_artifacts(self):
        dist = self.tarballs()
        receipts = self.root / 'receipts'
        artifacts = storage.digests(dist, '*.tgz')
        plan = dict(release.version('v3.0.0-alpha'), prepared_sha='c' * 40,
                    dependency={'features': ['default']})
        for leg in pipeline.SETTINGS['platforms']:
            storage.write_json(receipts / f'consumer-{leg}.json', dict(leg=leg, result='success', mode='local',
                version='3.0.0-alpha', prepared_sha='c' * 40, artifacts=artifacts))
            storage.write_json(dist / f'provenance-{leg}.json', dict(prepared_sha='c' * 40, dependency=plan['dependency']))
        self.assertEqual(pipeline.seal(plan, dist, receipts)['artifacts'], artifacts)
        receipt = receipts / 'consumer-windows-latest.json'
        value = json.loads(receipt.read_text()); value['artifacts'] = {}
        storage.write_json(receipt, value)
        with self.assertRaisesRegex(release.ReleaseError, 'windows-latest'):
            pipeline.seal(plan, dist, receipts)
        receipt.unlink()
        with self.assertRaisesRegex(release.ReleaseError, 'windows-latest'):
            pipeline.seal(plan, dist, receipts)


class NodeBuild(unittest.TestCase):
    def test_windows_uses_npm_command_launcher(self):
        with patch.object(sys, 'platform', 'win32'), patch('shutil.which', return_value='C:/node/npm.cmd'), patch('subprocess.run',
                return_value=subprocess.CompletedProcess([], 0, '')) as run:
            pipeline.command(['npm', 'test'])
        self.assertEqual(run.call_args.args[0], ['C:/node/npm.cmd', 'test'])

    def fixture(self, root, main):
        storage.write_json(root / 'package.json', {'main': main, 'scripts': {'test': 'node --test',
                           **({'test:types': 'tsc -p test/tsconfig.json'} if main == 'minigraf.js' else {})}})
        (root / 'Cargo.lock').write_text('lock')
        for name in ['minigraf.js', 'minigraf.d.ts', 'test/tsconfig.json', 'consumer-test/incoming_refs.ts']:
            path = root / name; path.parent.mkdir(exist_ok=True); path.touch()

    def test_source_contract_runs_types_on_v3_and_not_v2(self):
        for entry in ['index.js', 'minigraf.js']:
            with self.subTest(entry=entry), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp); self.fixture(root, entry)
                calls = []
                def run(args, **kwargs):
                    calls.append(args)
                    return subprocess.CompletedProcess(args, 0, '')
                with patch('subprocess.run', side_effect=run):
                    pipeline.test_source(root, 'Linux')
                self.assertEqual(calls, [['npx', 'napi', 'build', '--platform', '--release', '--no-js', '--', '--locked'],
                    ['cargo', 'test', '--locked'], ['npm', 'test']] +
                    ([['npm', 'run', 'test:types']] if entry == 'minigraf.js' else []))

    def test_missing_v3_types_check_or_fixture_fails_before_build(self):
        for missing in ['script', 'test/tsconfig.json', 'consumer-test/incoming_refs.ts']:
            with self.subTest(missing=missing), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp); self.fixture(root, 'minigraf.js')
                if missing == 'script':
                    storage.write_json(root / 'package.json', {'main': 'minigraf.js', 'scripts': {'test': 'node --test'}})
                else:
                    (root / missing).unlink()
                with patch('subprocess.run', side_effect=AssertionError('build must not start')):
                    with self.assertRaisesRegex(release.ReleaseError, '3.x'):
                        pipeline.test_source(root, 'Linux')

    def test_lock_mutation_stops_before_tests(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp); self.fixture(root, 'index.js')
            calls = []
            def run(args, **kwargs):
                calls.append(args); (root / 'Cargo.lock').write_text('changed')
                return subprocess.CompletedProcess(args, 0, '')
            with patch('subprocess.run', side_effect=run):
                with self.assertRaisesRegex(release.ReleaseError, 'Cargo.lock'):
                    pipeline.test_source(root, 'Linux')
            self.assertEqual(len(calls), 1)

    def test_universal_build_locks_both_targets_and_requires_both_slices(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp); self.fixture(root, 'minigraf.js')
            for name in ['minigraf.darwin-arm64.node', 'minigraf.darwin-x64.node']:
                (root / name).touch()
            calls = []
            def run(args, **kwargs):
                calls.append(args)
                return subprocess.CompletedProcess(args, 0, 'arm64 x86_64')
            with patch('subprocess.run', side_effect=run):
                pipeline.build_native(root, 'universal-apple-darwin')
            self.assertEqual(calls[:2], [['npx', 'napi', 'build', '--platform', '--release', '--no-js',
                '--target', target, '--', '--locked'] for target in ['aarch64-apple-darwin', 'x86_64-apple-darwin']])
            for name in ['minigraf.darwin-arm64.node', 'minigraf.darwin-x64.node']:
                (root / name).touch()
            with patch('subprocess.run', return_value=subprocess.CompletedProcess([], 0, 'arm64')):
                with self.assertRaisesRegex(release.ReleaseError, 'slice'):
                    pipeline.build_native(root, 'universal-apple-darwin')


class NpmRegistry(unittest.TestCase):
    def test_registry_digest_is_checked_against_original_bytes(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / 'original.tgz'; path.write_bytes(b'original')
            metadata = {'name': 'minigraf', 'version': '3.0.0-alpha', 'dist': {
                'integrity': 'sha512-' + base64.b64encode(hashlib.sha512(b'original').digest()).decode(),
                'shasum': hashlib.sha1(b'original').hexdigest()}}
            pipeline.verify_npm_digest('minigraf', '3.0.0-alpha', path, metadata)
            for key, value in [('integrity', 'sha512-' + base64.b64encode(b'wrong').decode()), ('shasum', '0' * 40)]:
                bad = dict(metadata, dist=dict(metadata['dist'], **{key: value}))
                with self.subTest(key=key), self.assertRaisesRegex(release.ReleaseError, 'recovery-conflict.*minigraf'):
                    pipeline.verify_npm_digest('minigraf', '3.0.0-alpha', path, bad)
            with self.assertRaisesRegex(release.ReleaseError, 'digest'):
                pipeline.verify_npm_digest('minigraf', '3.0.0-alpha', path, dict(metadata, dist={}))

    def test_registry_errors_are_never_missing_versions_or_channels(self):
        for operation in [lambda: pipeline.npm_version('@minigraf/linux-x64-gnu', '2.0.12'),
                          lambda: pipeline.npm_channels()]:
            for status in [401, 429, 500]:
                with patch('urllib.request.urlopen', side_effect=HTTPError('url', status, 'failure', {}, None)):
                    with self.assertRaisesRegex(release.ReleaseError, f'HTTP {status}'):
                        operation()
        with patch('urllib.request.urlopen', side_effect=HTTPError('url', 404, 'absent', {}, None)):
            self.assertIsNone(pipeline.npm_version('minigraf', '2.0.12'))
            self.assertEqual(pipeline.npm_channels(), {p: {} for p in pipeline.SETTINGS['packages']})


class NpmPublication(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(); self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.version = '3.0.0-alpha'
        self.calls = []
        self.channels = {p: {'latest': '2.0.12'} for p in pipeline.SETTINGS['packages']}
        self.published = {}

    def evidence(self):
        NodeArtifacts.tarballs(self, self.version)
        pointer, responses = EvidenceRecovery().fixture()
        identity = pointer['identity']
        identity.update(release.version('v' + self.version), source_branch='main', write_target='main',
                        artifacts=storage.digests(self.root, '*.tgz'))
        archive = io.BytesIO()
        with zipfile.ZipFile(archive, 'w') as out:
            out.writestr('release.json', json.dumps(identity))
            for path in self.root.glob('*.tgz'):
                out.writestr('dist/' + path.name, path.read_bytes())
        digest = hashlib.sha256(archive.getvalue()).hexdigest()
        pointer['artifact_digest'] = digest
        responses['/repos/owner/repo/actions/artifacts/99']['digest'] = 'sha256:' + digest
        responses['/repos/owner/repo/actions/artifacts/99/zip'] = archive.getvalue()
        responses['/repos/owner/repo/git/ref/tags/v' + self.version] = {'object': {'type': 'tag', 'sha': 'e' * 40}}
        responses['/repos/owner/repo/git/tags/' + 'e' * 40] = {
            'object': {'type': 'commit', 'sha': 'c' * 40}, 'message': json.dumps(pointer)}
        self.responses = responses
        return dict(identity, default_branch='main')

    def metadata(self, name):
        path = self.root / (name.replace('@', '').replace('/', '-') + '-' + self.version + '.tgz')
        return {'name': name, 'version': self.version, 'dist': {
            'integrity': 'sha512-' + base64.b64encode(hashlib.sha512(path.read_bytes()).digest()).decode()}}

    def response(self, request, **kwargs):
        url = request.full_url
        if url.startswith('https://api.github.com'):
            value = self.responses[url.removeprefix('https://api.github.com')]
        else:
            for name in pipeline.SETTINGS['packages']:
                if url == 'https://registry.npmjs.org/' + quote(name, safe='') + '/' + self.version:
                    value = self.published.get(name)
                    if value is None:
                        raise HTTPError(url, 404, 'missing', {}, None)
                    break
                if url == 'https://registry.npmjs.org/-/package/' + quote(name, safe='') + '/dist-tags':
                    value = self.channels[name]
                    break
            else:
                raise AssertionError('unexpected URL ' + url)
        return io.BytesIO(value if isinstance(value, bytes) else json.dumps(value).encode())

    def run_command(self, args, **kwargs):
        self.calls.append(args)
        if args[:2] == ['npm', 'publish']:
            with tarfile.open(args[2]) as archive:
                name = json.load(archive.extractfile('package/package.json'))['name']
            self.published[name] = self.metadata(name)
            self.channels[name][args[args.index('--tag') + 1]] = self.version
        elif args[:3] == ['npm', 'dist-tag', 'add']:
            name, version = args[3].rsplit('@', 1)
            self.channels[name][args[4]] = version
        else:
            raise AssertionError('unexpected command ' + repr(args))
        return subprocess.CompletedProcess(args, 0, '')

    def publish(self, plan):
        with patch('urllib.request.urlopen', side_effect=self.response), patch('subprocess.run', side_effect=self.run_command):
            return pipeline.publish_release(plan, self.root / ('attempt-' + self.version + '-' + str(len(self.calls))))

    def test_partial_upload_uses_original_bytes_platforms_first_and_explicit_next(self):
        plan = self.evidence()
        self.published['@minigraf/linux-x64-gnu'] = self.metadata('@minigraf/linux-x64-gnu')
        result = self.publish(plan)
        uploads = [c for c in self.calls if c[:2] == ['npm', 'publish']]
        self.assertEqual(len(uploads), 4)
        self.assertTrue(uploads[-1][2].endswith('/minigraf-3.0.0-alpha.tgz'))
        self.assertEqual([c[c.index('--tag') + 1] for c in uploads], ['next'] * 4)
        self.assertEqual(self.channels, {p: {'latest': '2.0.12', 'next': self.version} for p in pipeline.SETTINGS['packages']})
        self.assertEqual(result['channel'], 'next')

    def test_nothing_to_upload_still_repairs_channels_and_keeps_newer_next(self):
        plan = self.evidence()
        self.published = {p: self.metadata(p) for p in pipeline.SETTINGS['packages']}
        self.channels['minigraf']['next'] = '3.0.0-beta'
        result = self.publish(plan)
        self.assertEqual(len(self.calls), 4)
        self.assertTrue(all(c[:3] == ['npm', 'dist-tag', 'add'] for c in self.calls))
        self.assertEqual(self.channels['minigraf']['next'], '3.0.0-beta')
        self.assertEqual(result['disagreements']['next']['minigraf'], '3.0.0-beta')
        self.assertEqual(result['disagreements']['next']['@minigraf/linux-x64-gnu'], '3.0.0-alpha')

    def test_conflict_in_last_package_prevents_all_uploads_and_channel_writes(self):
        plan = self.evidence()
        self.published['minigraf'] = dict(self.metadata('minigraf'), dist={'shasum': 'f' * 40})
        with self.assertRaisesRegex(release.ReleaseError, 'recovery-conflict.*minigraf'):
            self.publish(plan)
        self.assertEqual(self.calls, [])

    def test_competitors_reread_next_and_latest_inside_each_serialized_call(self):
        for old, newer, channel in [('3.0.0-alpha', '3.0.0-beta', 'next'), ('3.0.0', '3.1.0', 'latest')]:
            with self.subTest(channel=channel):
                for path in self.root.glob('*.tgz'):
                    path.unlink()
                self.version = old
                plan = self.evidence()
                self.published = {p: self.metadata(p) for p in pipeline.SETTINGS['packages']}
                self.publish(plan)
                self.calls.clear()
                self.channels = {p: {'latest': '2.0.12', channel: newer} for p in pipeline.SETTINGS['packages']}
                self.publish(plan)
                self.assertEqual(self.calls, [])
                self.assertEqual({tags[channel] for tags in self.channels.values()}, {newer})

    def test_interrupted_publish_records_partial_channel_disagreement(self):
        plan = self.evidence()
        def interrupted(args, **kwargs):
            if len(self.calls) == 1:
                raise subprocess.CalledProcessError(1, args)
            return self.run_command(args, **kwargs)
        summary = self.root / 'summary'
        with patch.dict(os.environ, {'GITHUB_STEP_SUMMARY': str(summary)}), \
                patch('urllib.request.urlopen', side_effect=self.response), \
                patch('subprocess.run', side_effect=interrupted):
            with self.assertRaises(subprocess.CalledProcessError):
                pipeline.publish_release(plan, self.root / 'attempt')
        result = json.loads((self.root / 'attempt/npm.json').read_text())
        self.assertEqual(result['result'], 'failure')
        self.assertEqual(result['disagreements']['next']['@minigraf/linux-x64-gnu'], '3.0.0-alpha')
        self.assertIsNone(result['disagreements']['next']['minigraf'])
        self.assertIn('failure', summary.read_text())

    def test_partial_stable_release_selects_maintenance_for_every_package(self):
        self.version = '2.0.13'
        plan = self.evidence()
        self.channels['minigraf']['latest'] = '3.0.0'
        before = {name: tags.copy() for name, tags in self.channels.items()}
        result = self.publish(plan)
        self.assertEqual(result['channel'], 'maintenance-v2')
        self.assertEqual(self.channels, {name: dict(tags, **{'maintenance-v2': '2.0.13'})
                                        for name, tags in before.items()})
        self.assertEqual([c[c.index('--tag') + 1] for c in self.calls],
                         ['maintenance-v2'] * len(pipeline.SETTINGS['packages']))

    def test_missing_older_package_uses_holding_tag_and_preserves_newer_channel(self):
        for version, channel, newer in [('3.0.0-alpha', 'next', '3.0.0-beta'),
                                        ('3.0.0', 'latest', '3.1.0'),
                                        ('2.0.13', 'maintenance-v2', '2.0.14')]:
            with self.subTest(channel=channel):
                for path in self.root.glob('*.tgz'):
                    path.unlink()
                self.version = version
                plan = self.evidence()
                self.calls.clear()
                self.published = {p: self.metadata(p) for p in pipeline.SETTINGS['packages'] if p != 'minigraf'}
                self.channels = {p: {'latest': '3.0.0' if version == '2.0.13' else '2.0.12'}
                                 for p in pipeline.SETTINGS['packages']}
                self.channels['minigraf'][channel] = newer
                result = self.publish(plan)
                self.assertEqual(result['uploaded'], ['minigraf'])
                self.assertEqual(self.calls[0][self.calls[0].index('--tag') + 1], 'release-' + version)
                self.assertEqual(self.channels['minigraf'][channel], newer)
                self.assertEqual(self.channels['minigraf']['release-' + version], version)
                self.assertEqual({p: tags[channel] for p, tags in self.channels.items()},
                                 {p: newer if p == 'minigraf' else version for p in pipeline.SETTINGS['packages']})
                self.assertEqual(result['disagreements'][channel]['minigraf'], newer)
                self.calls.clear()
                self.publish(plan)
                self.assertEqual(self.calls, [])

    def test_dist_tag_permission_failure_names_package_tag_and_required_permission(self):
        plan = self.evidence()
        self.published = {p: self.metadata(p) for p in pipeline.SETTINGS['packages']}
        denied = pipeline.SETTINGS['packages'][0]
        for name in self.channels:
            if name != denied:
                self.channels[name]['next'] = self.version
        before = {name: tags.copy() for name, tags in self.channels.items()}
        def forbidden(args, **kwargs):
            raise subprocess.CalledProcessError(1, args, stderr='E403 trusted publisher cannot manage dist-tags')
        with patch('urllib.request.urlopen', side_effect=self.response), patch('subprocess.run', side_effect=forbidden):
            with self.assertRaisesRegex(release.ReleaseError, denied + '.*next.*Allow npm dist-tag'):
                pipeline.publish_release(plan, self.root / 'denied')
        self.assertEqual(self.channels, before)
        self.assertEqual(json.loads((self.root / 'denied/npm.json').read_text())['result'], 'failure')

    def test_first_stable_and_pre_v3_maintenance_use_latest_for_the_whole_set(self):
        for version in ['2.0.13', '3.0.0']:
            with self.subTest(version=version):
                for path in self.root.glob('*.tgz'):
                    path.unlink()
                self.version = version
                plan = self.evidence()
                self.calls.clear()
                self.published.clear()
                self.channels = {p: {'latest': '2.0.12'} for p in pipeline.SETTINGS['packages']}
                result = self.publish(plan)
                self.assertEqual(result['channel'], 'latest')
                self.assertEqual(self.channels, {p: {'latest': version} for p in pipeline.SETTINGS['packages']})


class Planning(unittest.TestCase):
    def setUp(self):
        self.env = dict(GITHUB_EVENT_NAME='workflow_dispatch', GITHUB_REPOSITORY='owner/repo',
                        GITHUB_WORKFLOW_REF='owner/repo/.github/workflows/release.yml@refs/heads/feature',
                        GITHUB_WORKFLOW_SHA='a' * 40, GITHUB_RUN_ID='123', GITHUB_RUN_ATTEMPT='1')

    def test_invalid_version_fails_before_any_network_access(self):
        with patch('urllib.request.urlopen', side_effect=AssertionError('network called')):
            with self.assertRaisesRegex(release.ReleaseError, 'v4.0.0'):
                pipeline.plan_release({'inputs': {'version': 'v4.0.0'}}, self.env)

    def test_cli_rejects_invalid_dispatch_before_source_selection(self):
        with tempfile.TemporaryDirectory() as tmp:
            event = Path(tmp) / 'event.json'
            event.write_text('{"inputs":{"version":"v4.0.0"}}')
            result = subprocess.run([sys.executable, str(Path(pipeline.__file__).resolve()), 'plan'],
                                    cwd=tmp, env=dict(os.environ, **self.env, GITHUB_EVENT_PATH=str(event)),
                                    text=True, capture_output=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn('v4.0.0', result.stderr)
            self.assertFalse((Path(tmp) / 'prepared').exists())

    def test_feature_branch_rehearsal_routes_alias_and_reports_existing_tag(self):
        responses = [dict(default_branch='main'), {'object': {'sha': 'c' * 40, 'type': 'commit'}},
                     {'object': {'sha': 'b' * 40}}]
        def response(request, **kwargs):
            return io.BytesIO(json.dumps(responses.pop(0)).encode())
        event = {'inputs': {'version': 'v3.0.0-alpha', 'rehearsal': 'true', 'source_alias': 'v3', 'candidate': 'd' * 40}}
        with patch('urllib.request.urlopen', side_effect=response):
            result = pipeline.plan_release(event, self.env)
        self.assertEqual((result['source_branch'], result['write_target'], result['production_decision'], result['resume']),
                         ('v3', 'v3', 'resume', False))
        self.assertEqual(result['source_sha'], 'b' * 40)

    def test_repository_dispatch_cannot_enable_rehearsal(self):
        event = {'client_payload': {'version': 'v3.0.0-alpha', 'rehearsal': True}}
        env = dict(self.env, GITHUB_EVENT_NAME='repository_dispatch')
        with patch('urllib.request.urlopen', return_value=io.BytesIO(b'{"default_branch":"main"}')):
            with self.assertRaisesRegex(release.ReleaseError, 'default workflow'):
                pipeline.plan_release(event, env)

    def test_recovery_conflict_retains_reporting_outputs(self):
        for tag_type in ['commit', 'tag']:
            with self.subTest(tag_type=tag_type), tempfile.TemporaryDirectory() as tmp:
                output = Path(tmp) / 'output'
                output.touch()
                env = dict(self.env, GITHUB_OUTPUT=str(output),
                           GITHUB_WORKFLOW_REF='owner/repo/.github/workflows/release.yml@refs/heads/main')
                responses = {
                    '/repos/owner/repo': {'default_branch': 'main'},
                    '/repos/owner/repo/git/ref/heads/main': {'object': {'sha': 'b' * 40}},
                    '/repos/owner/repo/git/ref/tags/v3.0.0-alpha': {'object': {'sha': 'c' * 40, 'type': tag_type}},
                    '/repos/owner/repo/git/tags/' + 'c' * 40: {'message': 'invalid pointer', 'object': {'type': 'commit'}},
                }
                def response(request, **kwargs):
                    from urllib.parse import urlparse
                    return io.BytesIO(json.dumps(responses[urlparse(request.full_url).path]).encode())
                with patch.dict(os.environ, env), patch('urllib.request.urlopen', side_effect=response):
                    with self.assertRaisesRegex(release.ReleaseError, 'recovery-conflict'):
                        pipeline.plan_release({'inputs': {'version': 'v3.0.0-alpha'}}, env)
                self.assertEqual(dict(line.split('=', 1) for line in output.read_text().splitlines()),
                                 {'tag': 'v3.0.0-alpha', 'semver': '3.0.0-alpha', 'rehearsal': 'false', 'resume': 'true'})


class FailureReporting(unittest.TestCase):
    def test_report_condition_only_covers_possible_publication(self):
        workflow = Path(__file__).with_name('workflows').joinpath('release.yml').read_text()
        report = workflow.split('\n  report:\n', 1)[1]
        condition = report.split('    if:', 1)[1].split('    runs-on:', 1)[0].strip()
        condition = condition.removeprefix('>').strip().replace('&&', ' and ').replace('||', ' or ')
        condition = re.sub(r'needs\.([\w-]+)\.(outputs\.[\w-]+|result)',
                           lambda m: 'values[' + repr(m[0]) + ']', condition)
        jobs = ['prepare', 'test', 'seal', 'tag', 'publish', 'verify-published']
        for rehearsal in ['true', 'false', '']:
            for resume in ['true', 'false', '']:
                for failed in [None, *jobs]:
                    with self.subTest(rehearsal=rehearsal, resume=resume, failed=failed):
                        values = {f'needs.{job}.result': 'failure' if job == failed else 'skipped' for job in jobs}
                        if failed != 'prepare':
                            values['needs.prepare.result'] = 'success'
                        values.update({'needs.prepare.outputs.rehearsal': rehearsal,
                                       'needs.prepare.outputs.resume': resume})
                        actual = eval(' '.join(condition.split()), {'__builtins__': {}},
                                      {'values': values, 'failure': lambda: failed is not None})
                        expected = (failed is not None and rehearsal == 'false'
                                    and (resume == 'true' or failed in ['publish', 'verify-published']))
                        self.assertEqual(actual, expected)


class EvidenceRecovery(unittest.TestCase):
    def fixture(self):
        from test_release import Recovery
        fixture = Recovery()
        fixture.setUp()
        identity = dict(fixture.identity, artifacts={'one.tgz': hashlib.sha256(b'wheel').hexdigest()})
        archive = io.BytesIO()
        with zipfile.ZipFile(archive, 'w') as out:
            out.writestr('release.json', json.dumps(identity))
            out.writestr('dist/one.tgz', b'wheel')
        digest = hashlib.sha256(archive.getvalue()).hexdigest()
        pointer = {'identity': identity, 'artifact_id': 99, 'artifact_digest': digest, 'prepared_sha': 'c' * 40}
        artifact = dict(fixture.artifact, digest='sha256:' + digest)
        responses = {
            '/repos/owner/repo/actions/workflows/release.yml': {'id': 5},
            '/repos/owner/repo/actions/runs/123': fixture.run,
            '/repos/owner/repo/actions/artifacts/99': artifact,
            '/repos/owner/repo/actions/runs/123/attempts/1/jobs?per_page=100&page=1': {'jobs': fixture.jobs},
            '/repos/owner/repo/actions/artifacts/99/zip': archive.getvalue(),
        }
        return pointer, responses

    def test_restore_authenticates_then_checks_original_bytes(self):
        pointer, responses = self.fixture()
        def response(request, **kwargs):
            value = responses[request.full_url.removeprefix('https://api.github.com')]
            return io.BytesIO(value if isinstance(value, bytes) else json.dumps(value).encode())
        with tempfile.TemporaryDirectory() as tmp, patch('urllib.request.urlopen', side_effect=response):
            root = Path(tmp)
            result = pipeline.restore(pointer, 'owner/repo', 'main', root)
            self.assertEqual(result, pointer['identity'])
            self.assertEqual((root / 'dist/one.tgz').read_bytes(), b'wheel')

    def test_forged_run_never_downloads_or_restores_archive(self):
        pointer, responses = self.fixture()
        responses['/repos/owner/repo/actions/runs/123']['event'] = 'pull_request'
        del responses['/repos/owner/repo/actions/artifacts/99/zip']
        def response(request, **kwargs):
            return io.BytesIO(json.dumps(responses[request.full_url.removeprefix('https://api.github.com')]).encode())
        with tempfile.TemporaryDirectory() as tmp, patch('urllib.request.urlopen', side_effect=response):
            with self.assertRaisesRegex(release.ReleaseError, 'recovery-conflict'):
                pipeline.restore(pointer, 'owner/repo', 'main', Path(tmp))
            self.assertEqual(list(Path(tmp).iterdir()), [])

    def test_expired_unavailable_and_changed_originals_fail_closed(self):
        for change in ['expired', 'missing', 'changed']:
            pointer, responses = self.fixture()
            if change == 'expired':
                responses['/repos/owner/repo/actions/artifacts/99']['expired'] = True
            elif change == 'changed':
                responses['/repos/owner/repo/actions/artifacts/99/zip'] = b'changed'
            def response(request, **kwargs):
                path = request.full_url.removeprefix('https://api.github.com')
                if change == 'missing' and path.endswith('/zip'):
                    from urllib.error import HTTPError
                    raise HTTPError(request.full_url, 410, 'expired', {}, None)
                value = responses[path]
                return io.BytesIO(value if isinstance(value, bytes) else json.dumps(value).encode())
            with self.subTest(change=change), tempfile.TemporaryDirectory() as tmp, patch('urllib.request.urlopen', side_effect=response):
                with self.assertRaisesRegex(release.ReleaseError, 'recovery-conflict'):
                    pipeline.restore(pointer, 'owner/repo', 'main', Path(tmp))


class CargoResolution(unittest.TestCase):
    def test_unplanned_guard_accepts_both_source_lines(self):
        from test_release import lock_fixture, graph_fixture
        sha = '38b10383d6c94c1ae39091ef34e75f68d3d8c76f'
        git_source = f'git+{pipeline.SETTINGS["core_url"]}?rev={sha}#{sha}'
        cases = [
            ('"2.0.12"', '2.0.12', release.CRATES_IO, 'registry'),
            ('{version = "2.0.12"}', '2.0.13', release.CRATES_IO, 'registry'),
            (f'{{git = "{pipeline.SETTINGS["core_url"]}", rev = "{sha}"}}', '2.0.5', git_source, 'candidate'),
        ]
        for declaration, version, source, kind in cases:
            with self.subTest(declaration=declaration), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                (root / 'Cargo.toml').write_text('[dependencies]\nminigraf = ' + declaration + '\n')
                (root / 'Cargo.lock').write_text(lock_fixture(version, source))
                graph = graph_fixture()
                graph['packages'][0].update(version=version, source=source)
                with patch('subprocess.run', return_value=subprocess.CompletedProcess([], 0, json.dumps(graph))):
                    result = pipeline.check_source(root, 'x86_64-unknown-linux-gnu')
                self.assertEqual(result, dict(version=version, source=source, kind=kind, features=['default'],
                                              **({'git_sha': sha} if kind == 'candidate' else {'checksum': 'a' * 64})))

    def test_unplanned_guard_rejects_wrong_sources_and_inexact_git(self):
        from test_release import lock_fixture, graph_fixture
        sha = 'b' * 40
        url = pipeline.SETTINGS['core_url']
        cases = [
            ('"2.0.12"', f'git+{url}?rev={sha}#{sha}'),
            ('{version = "2.0.12", path = "../core"}', None),
            ('{version = "2.0.12", registry = "private"}', release.CRATES_IO),
            (f'{{git = "{url}", rev = "{sha}"}}', f'git+{url}?rev={sha}#' + 'c' * 40),
            (f'{{git = "{url}", branch = "v3"}}', f'git+{url}?branch=v3#{sha}'),
            (f'{{git = "{url}", rev = "bbbbbbb"}}', f'git+{url}?rev=bbbbbbb#{sha}'),
        ]
        for declaration, source in cases:
            with self.subTest(declaration=declaration), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                (root / 'Cargo.toml').write_text('[dependencies]\nminigraf = ' + declaration + '\n')
                lock = lock_fixture('2.0.12', source or release.CRATES_IO)
                if source is None:
                    lock = lock.replace(f'source = "{release.CRATES_IO}"\n', '')
                (root / 'Cargo.lock').write_text(lock)
                graph = graph_fixture()
                graph['packages'][0].update(version='2.0.12', source=source)
                with patch('subprocess.run', return_value=subprocess.CompletedProcess([], 0, json.dumps(graph))):
                    with self.assertRaisesRegex(release.ReleaseError, 'minigraf'):
                        pipeline.check_source(root, 'x86_64-unknown-linux-gnu')

    def test_release_plan_still_requires_exact_registry_declaration(self):
        from test_release import lock_fixture, graph_fixture
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / 'Cargo.toml').write_text('[dependencies]\nminigraf = "3.0.0-alpha"\n')
            (root / 'Cargo.lock').write_text(lock_fixture())
            for rehearsal in [False, True]:
                with self.subTest(rehearsal=rehearsal):
                    with patch('subprocess.run', return_value=subprocess.CompletedProcess([], 0, json.dumps(graph_fixture()))):
                        with self.assertRaisesRegex(release.ReleaseError, 'exactly crates.io'):
                            pipeline.check_source(root, 'x86_64-unknown-linux-gnu',
                                                  {'semver': '3.0.0-alpha', 'candidate': '', 'rehearsal': rehearsal})

    def test_graph_uses_locked_target_filtered_metadata(self):
        from test_release import lock_fixture, graph_fixture
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / 'Cargo.toml').write_text('[dependencies]\nminigraf = "=3.0.0-alpha"\n')
            (root / 'Cargo.lock').write_text(lock_fixture())
            calls = []
            def run(args, **kwargs):
                calls.append(args)
                return subprocess.CompletedProcess(args, 0, json.dumps(graph_fixture()))
            with patch('subprocess.run', side_effect=run):
                result = pipeline.check_source(root, 'x86_64-unknown-linux-gnu', {'semver': '3.0.0-alpha', 'candidate': ''})
            self.assertEqual(calls, [['cargo', 'metadata', '--locked', '--format-version', '1',
                                     '--filter-platform', 'x86_64-unknown-linux-gnu']])
            self.assertEqual(result['features'], ['default'])

    def test_registry_wait_requires_exact_unyanked_sparse_index_entry(self):
        bodies = [b'{"vers":"3.0.0-alpha2","yanked":false}\n',
                  b'{"vers":"3.0.0-alpha","yanked":true}\n',
                  b'{"vers":"3.0.0-alpha","yanked":false}\n']
        sleeps = []
        with patch('urllib.request.urlopen', side_effect=lambda *a, **k: io.BytesIO(bodies.pop(0))), patch('time.sleep', side_effect=sleeps.append):
            pipeline.wait_registry('3.0.0-alpha', attempts=3)
        self.assertEqual(sleeps, [15, 15])
        with patch('urllib.request.urlopen', return_value=io.BytesIO(b'{"vers":"3.0.0-alpha","yanked":true}\n')):
            with self.assertRaisesRegex(release.ReleaseError, '3.0.0-alpha'):
                pipeline.wait_registry('3.0.0-alpha', attempts=1)


class Preparation(unittest.TestCase):
    def test_registry_conversion_uses_manifest_pin_not_git_precise_revision(self):
        from test_release import graph_fixture, lock_fixture
        with tempfile.TemporaryDirectory() as tmp:
            source = Path(tmp)
            (source / 'Cargo.toml').write_text('[dependencies]\nminigraf = {git = "old", rev = "old"}\n')
            (source / 'Cargo.lock').write_text(lock_fixture('2.0.5', 'git+old#old'))
            (source / 'package.json').write_text('{"version":"1.0.0"}')
            (source / 'README.md').write_text('npm install minigraf\n')
            calls = []
            def run(args, **kwargs):
                calls.append(args)
                output = ''
                if args[:2] == ['cargo', 'update']:
                    self.assertEqual(args, ['cargo', 'update', '-p', 'minigraf'])
                    (source / 'Cargo.lock').write_text(lock_fixture('2.0.12'))
                elif args[:2] == ['cargo', 'metadata']:
                    graph = graph_fixture()
                    graph['packages'][0]['version'] = '2.0.12'
                    output = json.dumps(graph)
                elif args[:2] == ['rustc', '-vV']:
                    output = 'host: x86_64-unknown-linux-gnu'
                elif args[:2] == ['git', 'rev-parse']:
                    output = 'c' * 40
                return subprocess.CompletedProcess(args, 0, output)
            plan = dict(release.version('v2.0.12'), candidate='', resume=False)
            with patch('subprocess.run', side_effect=run), patch('urllib.request.urlopen',
                    return_value=io.BytesIO(b'{"vers":"2.0.12","yanked":false}\n')):
                result = pipeline.prepare(plan, source, source / 'prepared')
            self.assertEqual(result['dependency'], dict(version='2.0.12', source=release.CRATES_IO,
                             checksum='a' * 64, kind='registry', features=['default']))
            self.assertEqual(release.dependency((source / 'Cargo.toml').read_text()), {'version': '=2.0.12'})

    def test_candidate_prepare_keeps_features_and_emits_bundle_without_remote_writes(self):
        from test_release import graph_fixture, lock_fixture
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            source, transport = root / 'source', root / 'prepared'
            source.mkdir()
            (source / 'Cargo.toml').write_text('[dependencies]\nminigraf = {git = "old", rev = "old"}\n')
            (source / 'Cargo.lock').write_text('')
            (source / 'package.json').write_text('{"version":"1.0.0"}')
            (source / 'README.md').write_text('npm install minigraf\n')
            sha = 'd' * 40
            core_source = f'git+{pipeline.SETTINGS["core_url"]}?rev={sha}#{sha}'
            plan = dict(release.version('v3.0.0-alpha'), rehearsal=True, resume=False, candidate=sha,
                        source_sha='a' * 40, source_branch='v3', write_target='v3')
            calls = []
            def run(args, **kwargs):
                calls.append(args)
                output, status = '', 0
                if args[:2] == ['cargo', 'update']:
                    (source / 'Cargo.lock').write_text(lock_fixture('2.0.5', core_source))
                elif args[:2] == ['rustc', '-vV']:
                    output = 'host: x86_64-unknown-linux-gnu'
                elif args[:2] == ['cargo', 'metadata']:
                    graph = graph_fixture()
                    graph['packages'][0].update(source=core_source, version='2.0.5')
                    output = json.dumps(graph)
                elif args[:3] == ['git', 'diff', '--cached']:
                    status = 1
                elif args[:2] == ['git', 'rev-parse']:
                    output = 'c' * 40
                elif args[:3] == ['git', 'bundle', 'create']:
                    Path(args[3]).write_bytes(b'bundle')
                return subprocess.CompletedProcess(args, status, output)
            with patch('subprocess.run', side_effect=run):
                result = pipeline.prepare(plan, source, transport)
            self.assertEqual(result['prepared_sha'], 'c' * 40)
            self.assertEqual(result['dependency']['git_sha'], sha)
            self.assertEqual((transport / 'source.bundle').read_bytes(), b'bundle')
            self.assertEqual(json.loads((transport / 'plan.json').read_text()), result)
            self.assertFalse(any(args[:2] == ['git', 'push'] for args in calls))
            self.assertEqual(release.dependency((source / 'Cargo.toml').read_text()),
                             {'git': pipeline.SETTINGS['core_url'], 'rev': sha})

    def test_tag_conflict_or_non_containment_prevents_any_write(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            plan = dict(release.version('v2.0.13'), rehearsal=False, resume=True, candidate='',
                        prepared_sha='c' * 40, source_branch='v2.x')
            calls = []
            def run(args, **kwargs):
                calls.append(args)
                return subprocess.CompletedProcess(args, 1 if args[:2] == ['git', 'merge-base'] else 0, '')
            with patch('subprocess.run', side_effect=run):
                with self.assertRaisesRegex(release.ReleaseError, 'recovery-conflict'):
                    pipeline.prepare(plan, root, root / 'prepared')
            self.assertFalse(any(args[0] == 'cargo' or args[:2] in [['git', 'commit'], ['git', 'push']] for args in calls))

    def test_rehearsal_cannot_enter_tag_or_publication_adapter(self):
        for function in [pipeline.tag_release, pipeline.publish_release]:
            with self.subTest(function=function.__name__), tempfile.TemporaryDirectory() as tmp:
                with patch('subprocess.run', side_effect=AssertionError('external command')):
                    with patch('urllib.request.urlopen', side_effect=AssertionError('network')):
                        with self.assertRaisesRegex(release.ReleaseError, 'rehearsal'):
                            function({'rehearsal': True}, Path(tmp))


class Publication(unittest.TestCase):
    def test_atomic_tag_and_branch_push_follows_saved_evidence(self):
        plan = dict(release.version('v2.0.13'), rehearsal=False, resume=False,
                    repository='owner/repo', source_sha='a' * 40, prepared_sha='c' * 40,
                    source_branch='v2.x', write_target='v2.x', pointer={'artifact_id': 99})
        calls = []
        def run(args, **kwargs):
            calls.append(args)
            output = ('a' * 40 + '\trefs/heads/v2.x\n') if args[:2] == ['git', 'ls-remote'] else ''
            return subprocess.CompletedProcess(args, 0, output)
        from urllib.error import HTTPError
        with tempfile.TemporaryDirectory() as tmp, patch('subprocess.run', side_effect=run):
            with patch('urllib.request.urlopen', side_effect=HTTPError('url', 404, 'missing', {}, None)):
                pipeline.tag_release(plan, Path(tmp))
        pushes = [args for args in calls if args[:2] == ['git', 'push']]
        self.assertEqual(pushes, [['git', 'push', '--atomic', 'origin',
                                 'c' * 40 + ':refs/heads/v2.x', 'refs/tags/v2.0.13:refs/tags/v2.0.13']])
        self.assertFalse(any('--force' in args for args in calls))

    def test_advanced_source_branch_prevents_public_tag(self):
        plan = dict(release.version('v2.0.13'), rehearsal=False, resume=False,
                    repository='owner/repo', source_sha='a' * 40, prepared_sha='c' * 40,
                    source_branch='v2.x', write_target='v2.x', pointer={'artifact_id': 99})
        calls = []
        def run(args, **kwargs):
            calls.append(args)
            return subprocess.CompletedProcess(args, 0, 'b' * 40 + '\trefs/heads/v2.x\n')
        from urllib.error import HTTPError
        with tempfile.TemporaryDirectory() as tmp, patch('subprocess.run', side_effect=run):
            with patch('urllib.request.urlopen', side_effect=HTTPError('url', 404, 'missing', {}, None)):
                with self.assertRaisesRegex(release.ReleaseError, 'v2.x'):
                    pipeline.tag_release(plan, Path(tmp))
        self.assertFalse(any(args[:2] == ['git', 'push'] for args in calls))

class ConsumerExecution(unittest.TestCase):
    def test_semver_and_source_contract_used_even_without_source_helpers(self):
        for returncode in [0, 1]:
            with tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                source = root / 'old-source'
                source.mkdir()
                calls = []
                def run(args, **kwargs):
                    calls.append(args)
                    if args[0] == 'git':
                        return subprocess.CompletedProcess(args, 0, 'c' * 40)
                    if returncode:
                        raise subprocess.CalledProcessError(returncode, args)
                    return subprocess.CompletedProcess(args, 0, '')
                with patch('subprocess.run', side_effect=run):
                    if returncode:
                        with self.assertRaises(subprocess.CalledProcessError):
                            pipeline.consumer(source, 'local', root / 'dist', '3.0.0-alpha', 'linux', root / 'receipt.json')
                    else:
                        pipeline.consumer(source, 'local', root / 'dist', '3.0.0-alpha', 'linux', root / 'receipt.json')
                self.assertEqual(calls[1], ['bash', 'consumer-test/run.sh', 'local', str(root / 'dist'), '3.0.0-alpha'])
                self.assertEqual(json.loads((root / 'receipt.json').read_text()),
                                 {'leg': 'linux', 'result': 'failure' if returncode else 'success',
                                  'prepared_sha': 'c' * 40, 'version': '3.0.0-alpha', 'mode': 'local', 'artifacts': {}})

    def test_materialize_uses_bundle_sha_then_checks_lock_digest(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            source, prepared = root / 'source', root / 'prepared'
            source.mkdir()
            prepared.mkdir()
            (source / 'Cargo.lock').write_bytes(b'lock')
            (prepared / 'source.bundle').write_bytes(b'bundle')
            storage.write_json(prepared / 'plan.json', {'prepared_sha': 'c' * 40,
                               'lock_digest': storage.sha256(source / 'Cargo.lock')})
            calls = []
            def run(args, **kwargs):
                calls.append(args)
                return subprocess.CompletedProcess(args, 0, 'c' * 40)
            with patch('subprocess.run', side_effect=run):
                pipeline.materialize(source, prepared)
            self.assertEqual(calls[:2], [['git', 'fetch', str((prepared / 'source.bundle').resolve()), 'HEAD'],
                                         ['git', 'checkout', '--detach', 'c' * 40]])
            (source / 'Cargo.lock').write_bytes(b'changed')
            with patch('subprocess.run', side_effect=run), self.assertRaisesRegex(release.ReleaseError, 'Cargo.lock'):
                pipeline.materialize(source, prepared)



class CrossPlatformExecution(unittest.TestCase):
    def test_windows_commands_use_the_path_selected_executable(self):
        import sys
        for tool in ['python', 'python3', 'bash', 'npm', 'npx', 'cargo', 'rustc', 'git', 'gh', 'maturin']:
            resolved = 'C:/selected tools/' + tool + ('.cmd' if tool in {'npm', 'npx'} else '.exe')
            def spawn(args, **kwargs):
                if args[0] != resolved:
                    raise FileNotFoundError('Windows selected an application-directory or System32 executable')
                return subprocess.CompletedProcess(args, 0, 'selected PATH tool\n')
            with self.subTest(tool=tool), patch.object(sys, 'platform', 'win32'), \
                    patch('shutil.which', return_value=resolved), patch('subprocess.run', side_effect=spawn):
                self.assertEqual(pipeline.command([tool, '--version'], capture=True), 'selected PATH tool')

    def test_missing_windows_tool_fails_before_spawning(self):
        import sys
        with patch.object(sys, 'platform', 'win32'), patch('shutil.which', return_value=None), \
                patch('subprocess.run', side_effect=AssertionError('must not spawn')):
            with self.assertRaisesRegex(pipeline.ReleaseError, 'missing-tool'):
                pipeline.command(['missing-tool'])

    def test_materialize_accepts_git_crlf_but_rejects_content_changes(self):
        import hashlib
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            source, prepared = root / 'source', root / 'prepared'
            source.mkdir()
            prepared.mkdir()
            text = b'version = 4\n[[package]]\nname = "minigraf"\n'
            plan = dict(prepared_sha='c' * 40, lock_digest=hashlib.sha256(text).hexdigest())
            (prepared / 'plan.json').write_text(json.dumps(plan))
            def spawn(args, **kwargs):
                return subprocess.CompletedProcess(args, 0, 'c' * 40)
            with patch('subprocess.run', side_effect=spawn):
                (source / 'Cargo.lock').write_bytes(text.replace(b'\n', b'\r\n'))
                pipeline.materialize(source, prepared)
                for changed in [text.replace(b'minigraf', b'other'), text + b'\n', text.replace(b'\n', b'\r')]:
                    (source / 'Cargo.lock').write_bytes(changed)
                    with self.assertRaisesRegex(pipeline.ReleaseError, 'Cargo.lock'):
                        pipeline.materialize(source, prepared)


if __name__ == '__main__':
    unittest.main()


class CheckoutEol(unittest.TestCase):
    def test_workflow_checkout_ignores_runner_git_eol_settings(self):
        import os
        repo = Path(__file__).resolve().parents[1]
        with tempfile.TemporaryDirectory() as tmp:
            config = Path(tmp) / 'gitconfig'
            config.write_text('[core]\n    autocrlf = true\n    eol = crlf\n')
            for name in ['ci', 'package', 'release', 'verify-published']:
                text = (repo / f'.github/workflows/{name}.yml').read_text()
                match = re.search(r'^env:\n((?:  .*\n|\n)*)', text, re.MULTILINE)
                settings = dict(line.strip().split(': ', 1) for line in match[1].splitlines()
                                if line.strip().startswith('GIT_CONFIG_')) if match else {}
                env = dict(os.environ, GIT_CONFIG_GLOBAL=str(config), GIT_CONFIG_NOSYSTEM='1',
                           **{key: value.strip("'\"") for key, value in settings.items()})
                for file in ['Cargo.lock', 'README.md', 'consumer-test/run.sh']:
                    with self.subTest(workflow=name, file=file):
                        blob = subprocess.check_output(['git', 'cat-file', 'blob', 'HEAD:' + file], cwd=repo)
                        checkout = subprocess.check_output(['git', 'cat-file', '--filters', 'HEAD:' + file], cwd=repo, env=env)
                        self.assertEqual(checkout, blob)

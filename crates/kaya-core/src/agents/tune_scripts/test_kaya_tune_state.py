"""临时HOME中的行为验收；真实Python独立进程，绝不加载用户git配置。"""
import concurrent.futures
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import types
import unittest
from unittest.mock import patch

SOURCE = Path(sys.argv.pop(1)).resolve()

class StateTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.home = self.root / 'home'
        self.home.mkdir()
        self.kaya = self.home / '.kaya'
        self.env = {'HOME': str(self.home), 'PATH': '/usr/bin:/bin', 'LANG': 'en_US.UTF-8',
                    'KAYA_TUNE_HOME': str(self.kaya), 'GIT_CONFIG_NOSYSTEM': '1',
                    'GIT_CONFIG_GLOBAL': '/dev/null', 'CLAUDE_CODE_MAX_CONTEXT_TOKENS': '1000000'}
        self.mod = types.ModuleType('tune')
        exec(compile(SOURCE.read_text().split('\ntry:\n    main()', 1)[0], str(SOURCE), 'exec'), self.mod.__dict__)

    def render(self, payload):
        proc = subprocess.run([sys.executable, '-I', str(SOURCE), 'claude-code', 'statusline', 'statusline'],
                              env=dict(self.env, KAYA_TUNE_JSON=json.dumps(payload)), capture_output=True, text=True, timeout=5)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual(len(proc.stdout.splitlines()), 1)
        return proc.stdout

    def git(self, cwd, *args):
        return subprocess.check_output(['/usr/bin/git', '-C', str(cwd), *args], env=self.env, stderr=subprocess.DEVNULL, text=True).strip()

    def repo(self, name='repo'):
        path = self.root / name
        path.mkdir()
        self.git(path, 'init', '-q')
        self.git(path, 'symbolic-ref', 'HEAD', 'refs/heads/main')
        return path

    def test_unknown_and_explicit_zero(self):
        self.assertIn('ctx — (?/1M)', self.render({}))
        self.assertIn('ctx 0% (0/1M)', self.render({'context_window': {'used_tokens': 0}}))
        self.assertIn('ctx 0% (?/1M)', self.render({'context_window': {'used_percentage': 0}}))
        for value in [True, -1, float('nan'), float('inf')]:
            self.assertIn('ctx —', self.render({'context_window': {'used_percentage': value}}))

    def test_no_session_does_not_read_or_write_shared_state(self):
        states = self.kaya / 'agent-state'
        states.mkdir(parents=True)
        old = states / 'claude-code-unknown.json'
        old.write_text(json.dumps({'context_pct': 42}))
        for value in [10, 90]:
            self.assertIn('ctx %d%%' % value, self.render({'context_window': {'used_percentage': value}}))
        for _ in range(100):
            self.assertIn('ctx —', self.render({}))
        self.assertEqual(json.loads(old.read_text()), {'context_pct': 42})
        self.assertEqual(len(list(states.iterdir())), 1)
        self.render({'session_id': 'real', 'context_window': {'used_percentage': 42}})
        self.assertIn('ctx 42%', self.render({'session_id': 'real'}))
        self.assertIn('ctx —', self.render({'session_id': 'different'}))
        self.assertEqual((states / 'claude-code-real.json').stat().st_mode & 0o777, 0o600)

    def test_real_git_normal_linked_separate_and_detached(self):
        repo = self.repo('repo with space')
        self.assertNotIn('worktree ', self.render({'cwd': str(repo)}))
        self.assertIn('branch main', self.render({'cwd': str(repo)}))
        self.git(repo, '-c', 'user.name=Fixture', '-c', 'user.email=fake@example.invalid', 'commit', '--allow-empty', '-qm', 'fixture')
        linked = self.root / 'linked'
        self.git(repo, 'worktree', 'add', '--detach', str(linked))
        line = self.render({'cwd': str(linked)})
        self.assertIn('worktree linked', line)
        self.assertIn('branch ' + self.git(repo, 'rev-parse', 'HEAD')[:7], line)
        separate = self.root / 'separate'
        separate.mkdir()
        self.git(separate, 'init', '-q', '--separate-git-dir', str(self.root / 'metadata'))
        self.assertNotIn('worktree ', self.render({'cwd': str(separate)}))

    def fake_git_counter(self):
        bin_dir = self.root / 'bin'
        bin_dir.mkdir()
        counter = self.root / 'calls'
        shim = bin_dir / 'git'
        shim.write_text('#!/bin/sh\nprintf x >> "' + str(counter) + '"\nexec /usr/bin/git "$@"\n')
        shim.chmod(0o700)
        self.env['PATH'] = str(bin_dir) + ':/usr/bin:/bin'
        # macOS首次执行新临时脚本可能做系统检查；先在测试准备阶段完成。
        subprocess.run([str(shim), '--version'], env=self.env, check=True, capture_output=True, timeout=5)
        counter.unlink()
        return counter

    def test_independent_process_cache_and_head_change(self):
        repo = self.repo()
        counter = self.fake_git_counter()
        self.render({'cwd': str(repo)})
        self.render({'cwd': str(repo)})
        self.assertEqual(counter.read_text(), 'x')
        (repo / '.git/HEAD').write_text('ref: refs/heads/next\n')
        self.assertIn('branch next', self.render({'cwd': str(repo)}))
        self.assertEqual(counter.read_text(), 'x')
        shutil.rmtree(repo)
        self.assertNotIn('branch ', self.render({'cwd': str(repo)}))

    def test_head_only_accepts_legal_ref_or_full_oid(self):
        repo = self.repo()
        for text, expected in [('ref: refs/heads/a/b\n', 'a/b'), ('a' * 40 + '\n', 'a' * 7), ('b' * 64 + '\n', 'b' * 7)]:
            (repo / '.git/HEAD').write_text(text)
            self.assertIn('branch ' + expected, self.render({'cwd': str(repo)}))
        for text in ['arbitrary-text', 'a' * 39, 'ref: refs/heads/../bad', 'ref: refs/heads/x.lock',
                     'ref: refs/heads/x//y', 'ref: refs/heads/x@{y', 'ref: refs/heads/x y',
                     'ref: refs/heads/x\ny', 'ref: refs/heads/x\\y', 'ref: refs/heads/.x']:
            (repo / '.git/HEAD').write_text(text)
            self.assertNotIn('branch ', self.render({'cwd': str(repo)}), text)

    def test_cache_ttl_bound_corruption_and_concurrency(self):
        repo = self.repo()
        with patch.dict(os.environ, self.env, clear=True), patch.object(self.mod.time, 'time', return_value=100):
            self.mod._git_project(str(repo))
            with patch.object(self.mod, '_run_git', wraps=self.mod._run_git) as query:
                self.mod._git_project(str(repo))
                self.assertEqual(query.call_count, 0)
            with patch.object(self.mod.time, 'time', return_value=106), patch.object(self.mod, '_run_git', wraps=self.mod._run_git) as query:
                self.mod._git_project(str(repo))
                self.assertEqual(query.call_count, 1)
            for number in range(40):
                absent = self.root / str(number)
                absent.mkdir()
                self.mod._git_project(str(absent))
        cache = self.kaya / 'agent-tune/git-metadata-cache.json'
        self.assertLessEqual(len(json.loads(cache.read_text())['entries']), 32)
        self.assertEqual(cache.stat().st_mode & 0o777, 0o600)
        cache.write_text('{bad')
        self.assertIn('branch main', self.render({'cwd': str(repo)}))
        with concurrent.futures.ThreadPoolExecutor(max_workers=4) as pool:
            list(pool.map(lambda _: self.render({'cwd': str(repo)}), range(4)))
        self.assertIsInstance(json.loads(cache.read_text())['entries'], dict)
        with patch.dict(os.environ, self.env, clear=True), patch.object(self.mod.os, 'replace', side_effect=OSError('fixture')):
            cache.unlink()
            self.assertEqual(self.mod._git_project(str(repo))[1], 'main')

    def test_git_failure_missing_binary_and_unwritable_cache_keep_one_line(self):
        repo = self.repo()
        self.env['PATH'] = '/nonexistent-fixture-bin'
        self.assertIn('ctx —', self.render({'cwd': str(repo)}))
        self.assertNotIn('branch ', self.render({'cwd': str(repo)}))
        with patch.dict(os.environ, self.env, clear=True), patch.object(self.mod.subprocess, 'run', side_effect=subprocess.TimeoutExpired('git', .5)):
            self.assertIsNone(self.mod._run_git(str(repo), self.mod.time.monotonic() + .5, 'rev-parse'))
        with patch.dict(os.environ, self.env, clear=True), patch.object(self.mod.os, 'makedirs', side_effect=PermissionError('fixture')):
            self.mod._write_git_cache(str(self.root / 'denied/cache.json'), {})
        self.assertFalse((self.root / 'denied/cache.json').exists())

    def test_total_git_deadline_and_negative_cache(self):
        repo = self.repo()
        with patch.dict(os.environ, self.env, clear=True), patch.object(self.mod.time, 'monotonic', return_value=5):
            with patch.object(self.mod.subprocess, 'run') as run:
                self.mod._run_git(str(repo), 5.2, 'rev-parse')
                self.assertAlmostEqual(run.call_args.kwargs['timeout'], .2)
                self.mod._run_git(str(repo), 4.9, 'rev-parse')
                self.assertEqual(run.call_count, 1)
        absent = self.root / 'non-git'
        absent.mkdir()
        with patch.dict(os.environ, self.env, clear=True), patch.object(self.mod.time, 'time', return_value=100), patch.object(self.mod, '_run_git', return_value=None) as query:
            self.assertEqual(self.mod._git_project(str(absent)), (None, None))
            self.assertEqual(self.mod._git_project(str(absent)), (None, None))
            self.assertEqual(query.call_count, 1)
            with patch.object(self.mod.time, 'time', return_value=102):
                self.mod._git_project(str(absent))
                self.assertEqual(query.call_count, 2)

if __name__ == '__main__':
    unittest.main()

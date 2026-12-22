"""Black-box Git read checks. Run: python -I -S -B -X utf8 qa/git_read.py PATH_TO_EXE

Repositories and configuration are synthetic and confined to a temporary directory.
"""
from pathlib import Path
import os
import shutil
import subprocess
import sys
import tempfile

sys.path.insert(0, str(Path(__file__).resolve().parent))
from composition import server


def regressions(client, base, git):
    def run(cwd, *args):
        p = subprocess.run([git, '--no-optional-locks', '--literal-pathspecs', '-c',
                            'color.ui=false', '-c', 'status.relativePaths=false',
                            '-c', 'diff.relative=false', *args], cwd=cwd,
                           capture_output=True, encoding='utf-8', check=True)
        return p.stdout.splitlines()

    repo = base / 'relative-repo'
    repo.mkdir()
    run(repo, 'init', '-b', 'main')
    run(repo, 'config', 'user.name', 'QA')
    run(repo, 'config', 'user.email', 'qa@example.invalid')
    run(repo, 'config', 'core.autocrlf', 'false')
    run(repo, 'config', 'diff.relative', 'true')
    (repo / 'nested').mkdir()
    (repo / 'a').write_text('first\n', encoding='utf-8')
    run(repo, 'add', '--', 'a')
    run(repo, 'commit', '-m', 'first')
    (repo / 'a').write_text('first\nsecond\n', encoding='utf-8')
    run(repo, 'add', '--', 'a')
    (repo / 'a').write_text('first\nsecond\nthird\n', encoding='utf-8')
    outside = base / 'outside'
    outside.mkdir()
    for name in ('a', 'b'):
        (outside / name).write_text('same\n', encoding='utf-8')
    unborn = base / 'unborn'
    unborn.mkdir()
    run(unborn, 'init', '-b', 'main')

    failures = []
    def check(label, fn):
        try:
            fn()
        except AssertionError as exc:
            failures.append((label, str(exc)[:500]))

    def relative():
        index = repo / '.git' / 'index'
        before = index.read_bytes()
        result = client.call('git', dict(path='relative-repo/nested', status=True,
                                         diff='both', paths=['../a']))
        assert index.read_bytes() == before, 'index changed'
        expected = dict(status=run(repo, 'status', '--short', '--branch', '--', 'a'),
                        worktree=run(repo, 'diff', '--numstat', '--', 'a'),
                        staged=run(repo, 'diff', '--cached', '--numstat', '--', 'a'))
        assert all(result.get(k) == v for k, v in expected.items()), (result, expected)

    def nonrepo():
        client.call('git', dict(path='outside', diff='worktree', paths=['a', 'b']), error=True)

    def invalid_unborn():
        good = client.call('git', dict(path='unborn', log=1, paths=['a']))
        assert good['log'] == [], good
        client.call('git', dict(path='unborn', log=1, paths=['../x']), error=True)

    check('nested relative paths', relative)
    check('non-repository diff', nonrepo)
    check('unborn invalid path', invalid_unborn)
    assert not failures, failures


def main(binary):
    with tempfile.TemporaryDirectory(prefix='files-git-qa-') as temp:
        base = Path(temp)
        home = base / 'home'
        home.mkdir()
        os.environ.update(HOME=str(home), USERPROFILE=str(home), XDG_CONFIG_HOME=str(home))
        repo = base / 'repo'
        repo.mkdir()
        git = shutil.which('git')
        assert git, 'Git is required'

        def run(*args, cwd=repo):
            p = subprocess.run([git, '--no-optional-locks', '--literal-pathspecs', '-c',
                                'color.ui=false', *args], cwd=cwd, capture_output=True,
                               encoding='utf-8', check=True)
            assert not p.stderr or args[0] in ('init', 'commit', 'add'), p.stderr
            return p.stdout.splitlines()

        run('init', '-b', 'main')
        run('config', 'user.name', 'QA')
        run('config', 'user.email', 'qa@example.invalid')
        run('config', 'core.autocrlf', 'false')
        run('config', 'core.quotePath', 'false')

        def snapshot():
            index = repo / '.git' / 'index'
            return index.read_bytes() if index.exists() else None

        with server(binary, base) as client:
            def call(**args):
                before = snapshot()
                result = client.call('git', dict(path='repo', **args))
                assert snapshot() == before, 'read changed index'
                return result

            empty = call(status=True, diff='both', log=3)
            assert empty['status'] == run('status', '--short', '--branch'), empty
            assert empty['worktree'] == empty['staged'] == empty['log'] == [], empty
            names = ['空 格.txt', '-选项.txt', '普通.txt']
            for name in names:
                (repo / name).write_text('one\n', encoding='utf-8')
            run('add', '--', *names)
            run('commit', '-m', 'first')
            clean = call(status=True, diff='both', log=2)
            assert clean['status'] == run('status', '--short', '--branch'), clean
            assert clean['worktree'] == clean['staged'] == [], clean
            assert clean['log'] == run('log', '--oneline', '-n', '2'), clean
            for name in names:
                (repo / name).write_text('one\ntwo\n', encoding='utf-8')
            run('add', '--', *names)
            for name in names:
                (repo / name).write_text('one\ntwo\nthree\n', encoding='utf-8')
            (repo / '未跟踪.txt').write_text('new\n', encoding='utf-8')
            for paths in (None, ['空 格.txt'], ['-选项.txt'], ['不存在']):
                opts = {} if paths is None else {'paths': paths}
                result = call(status=True, diff='both', log=2, **opts)
                tail = ['--', *(paths or [])]
                assert result['status'] == run('status', '--short', '--branch', *tail), result
                assert result['worktree'] == run('diff', '--no-ext-diff', '--no-textconv', '--numstat', *tail), result
                assert result['staged'] == run('diff', '--cached', '--no-ext-diff', '--no-textconv', '--numstat', *tail), result
                assert result['log'] == run('log', '--oneline', '-n', '2', *tail), result

            for args in ({'diff': 'wrong'}, {'log': 0}, {'log': -1}, {'status': False},
                         {'paths': []}, {'paths': ['']}, {'offset': -1}, {'unknown': True}):
                client.call('git', dict(path='repo', **args), error=True)
            client.call('git', {'path': '.', 'status': True}, error=True)

            # All sections span pages; compare each line with native Git.
            many = [f'长文件名-{i:04d}-' + 'x' * 65 for i in range(180)]
            for name in many:
                (repo / name).write_text('one\n', encoding='utf-8')
            run('add', '--', *many)
            for name in many:
                (repo / name).write_text('one\ntwo\n', encoding='utf-8')
            expected = {
                'status': run('status', '--short', '--branch'),
                'worktree': run('diff', '--no-ext-diff', '--no-textconv', '--numstat'),
                'staged': run('diff', '--cached', '--no-ext-diff', '--no-textconv', '--numstat'),
                'log': run('log', '--oneline', '-n', '2'),
            }
            actual = {key: [] for key in expected}
            offset = 0
            pages = 0
            while True:
                page = call(status=True, diff='both', log=2, offset=offset)
                pages += 1
                for key in actual:
                    actual[key].extend(page.get(key, []))
                if 'next' not in page:
                    break
                assert page['next'] > offset, page
                offset = page['next']
            assert pages > 2 and actual == expected, (pages, {k: (len(actual[k]), len(v)) for k, v in expected.items()})

            # A configured clean filter must never execute or silently report clean.
            (repo / 'filter-test.txt').write_text('aaaa\n', encoding='utf-8')
            run('add', '--', 'filter-test.txt')
            (repo / '.gitattributes').write_text('filter-test.txt filter=demo\n', encoding='utf-8')
            run('config', 'filter.demo.clean', 'echo unsafe')
            (repo / 'filter-test.txt').write_text('bbbb\n', encoding='utf-8')
            before = snapshot()
            diagnostic = client.call('git', dict(path='repo', status=True), error=True)
            assert 'filter' in diagnostic.lower(), diagnostic
            assert snapshot() == before, 'failed read changed index'
            # Staged data is still available without invoking the worktree filter.
            staged = call(diff='staged', paths=['filter-test.txt'])
            assert staged['staged'] == run('diff', '--cached', '--no-ext-diff', '--no-textconv',
                                            '--numstat', '--', 'filter-test.txt'), staged
            regressions(client, base, git)
        print('Git read protocol checks passed')


if __name__ == '__main__':
    main(Path(sys.argv[1]).resolve())

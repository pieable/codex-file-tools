"""Black-box composition checks. Run: python -B qa/composition.py PATH_TO_EXE.

Uses only synthetic files in a temporary directory and closes both stdio servers.
"""
from contextlib import contextmanager
from pathlib import Path
import hashlib
import json
import os
import subprocess
import sys
import tempfile


class Client:
    def __init__(self, binary, root, *flags):
        self.proc = subprocess.Popen([str(binary), *flags], cwd=root, stdin=subprocess.PIPE,
                                     stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                     creationflags=subprocess.CREATE_NO_WINDOW if os.name == 'nt' else 0)
        self.sequence = 0

    def request(self, method, params):
        self.sequence += 1
        msg = dict(jsonrpc='2.0', id=self.sequence, method=method, params=params)
        self.proc.stdin.write(json.dumps(msg, ensure_ascii=False).encode('utf-8') + b'\n')
        self.proc.stdin.flush()
        line = self.proc.stdout.readline()
        assert line, 'server disconnected'
        reply = json.loads(line)
        assert reply['id'] == self.sequence, reply
        return reply

    def start(self):
        prefix = 'io.modelcontextprotocol/'
        result = self.request('server/discover', {'_meta': {
            prefix+'protocolVersion': '2026-07-28', prefix+'clientCapabilities': {},
            prefix+'clientInfo': {'name': 'composition-qa', 'version': '1'}}})
        assert result['result']['supportedVersions'] == ['2026-07-28']

    def call(self, name, args, error=False, structured=True):
        reply = self.request('tools/call', dict(name=name, arguments=args))
        assert 'result' in reply, reply
        result = reply['result']
        assert bool(result.get('isError')) == error, (name, str(result)[:400])
        text = result['content'][0]['text']
        assert len(text.encode('utf-8')) <= 11776, (name, 'oversized reply')
        if error:
            assert 'structuredContent' not in result, result
            return text
        if structured:
            data = result['structuredContent']
            assert json.loads(text) == data, (name, 'text and structured output differ')
            return data
        return text

    def close(self):
        self.proc.stdin.close()
        try:
            assert self.proc.wait(timeout=5) == 0, 'server failed'
            assert not self.proc.stderr.read(), 'server wrote stderr'
        finally:
            if self.proc.poll() is None:
                self.proc.kill()
                self.proc.wait()
            self.proc.stdout.close()
            self.proc.stderr.close()


@contextmanager
def server(binary, root):
    c = Client(binary, root)
    try:
        c.start()
        yield c
    finally:
        c.close()


def revision(raw):
    return hashlib.sha256(raw).hexdigest()[:16]


def exercise(binary, root):
    source = root / '课程.txt'
    source.write_bytes('开头\r\n取消期限=15\r\n结尾'.encode())
    (root / '其他.txt').write_text('无关内容', encoding='utf-8')
    with server(binary, root) as c:
        found = c.call('find', dict(pattern='*.txt', out='data'))
        assert {v['path'] for v in found['items']} == {'课程.txt', '其他.txt'}, found
        by_name = c.call('find', dict(pattern='课程.txt', then_read=1))
        assert by_name['result']['items'][0]['path'] == '课程.txt'
        assert '开头' in by_name['read'] and '取消期限' not in by_name['read']
        hits = c.call('grep', dict(pattern='取消期限=15', out='data'))
        hit = hits['items'][0]
        assert hit['path'] == '课程.txt' and hit['line'] == 2, hit
        read = c.call('read', dict(files=[dict(path=hit['path'], start=hit['line'], end=hit['line'])], out='data'))
        item = read['items'][0]
        rev = item['rev']
        assert rev == revision(source.read_bytes()) and item['complete'], item
        combined = c.call('grep', dict(pattern='取消期限=15', then_read=1))
        assert '取消期限=15' in combined['read'] and '结尾' not in combined['read']
        assert combined['result']['items'][0]['path'] == hit['path']
        missing = c.call('grep', dict(pattern='不存在的标记', then_read=2))
        assert missing['result']['items'] == [] and missing['read_skipped'] and 'read' not in missing
        before = source.read_bytes()
        patch = dict(path=hit['path'], old='取消期限=15', new='取消期限=25', rev=rev)
        dry = c.call('edit', dict(**patch, dry_run=True, then_read=1))
        assert dry['read_skipped'] and 'read' not in dry and 'proposed' in dry['result']
        assert source.read_bytes() == before
        edited = c.call('edit', dict(**patch, then_read=1))
        expected = before.replace(b'=15', b'=25')
        assert source.read_bytes() == expected
        assert edited['result']['rev'] == revision(expected) and '取消期限=25' in edited['read']
        c.call('edit', dict(**patch, then_read=1), error=True)
        assert source.read_bytes() == expected
        c.call('write', dict(path=hit['path'], text='bad', rev=rev, then_read=1), error=True)
        assert source.read_bytes() == expected
        created = c.call('write', dict(path='新建.txt', text='第一行\n第二行\n第三行', then_read=2))
        assert created['result']['rev'] == revision((root/'新建.txt').read_bytes())
        assert '第二行' in created['read'] and '第三行' not in created['read']
        c.call('write', dict(path='拒绝.txt', text='bad', out='data', then_read=1), error=True)
        assert not (root/'拒绝.txt').exists()
        c.call('write', dict(path='拒绝.txt', text='bad', then_read=0), error=True)
        assert not (root/'拒绝.txt').exists()
        c.call('grep', dict(pattern='[', then_read=1), error=True)

        raw = '"\\\r\n\t\x01中文🙂\r\n' * 4000
        saved = c.call('read', dict(stash=raw))
        key = saved['ref']
        assert saved['bytes'] == len(raw.encode())
        with server(binary, root) as other:
            other.call('read', {'ref': key}, error=True)
            own = other.call('read', {'stash': '独立'})
            assert other.call('read', {'ref': own['ref']})['text'] == '独立'
            c.call('read', {'ref': own['ref']}, error=True)
        c.call('read', {'ref': key, 'offset': 7}, error=True)  # inside a UTF-8 scalar
        c.call('read', {'ref': key, 'budget': 0}, error=True)
        parts, offset = [], 0
        for _ in range(1000):
            page = c.call('read', {'ref': key, 'offset': offset, 'budget': 701})
            assert page['offset'] == offset and page['bytes'] == saved['bytes']
            parts.append(page['text'])
            if 'next' not in page:
                break
            nxt = page['next']
            assert nxt > offset and nxt == offset + len(page['text'].encode())
            offset = nxt
        else:
            raise AssertionError('recall did not terminate')
        assert len(parts) > 1 and ''.join(parts) == raw
        # Exercise the server's own cap even when the caller asks for more.
        page = c.call('read', {'ref': key, 'budget': 1000000})
        assert 'next' in page and len(page['text'].encode()) < len(raw.encode())
        c.call('read', {'stash': 'x', 'files': ['课程.txt']}, error=True)
    print('PASS: search/read, write/read, rejection, dry run, recall, isolation and limits')


def snapshot(binary, root):
    file = root / 'snapshot.txt'
    file.write_text('prefix\nneedle original\nend', encoding='utf-8')
    with server(binary, root) as c:
        found = c.call('find', dict(pattern='snapshot.txt', out='ref'))
        grep = c.call('grep', dict(path='snapshot.txt', pattern='needle', out='ref'))
        file.write_text('replacement', encoding='utf-8')
        find_text = c.call('read', {'ref': found['ref']})['text']
        grep_text = c.call('read', {'ref': grep['ref']})['text']
        assert find_text.strip() == 'snapshot.txt', find_text
        assert 'snapshot.txt:2: needle original' in grep_text, grep_text


def partial_read(binary, root):
    (root/'good.txt').write_text('SECRET_BODY_729', encoding='utf-8')
    with server(binary, root) as c:
        for mode in ('data', 'ref'):
            result = c.call('read', dict(files=['good.txt', 'missing.txt'], out=mode), error=True)
            assert 'SECRET_BODY_729' not in result, (mode, result)


def invalid_utf8(binary, root):
    (root/'bad.txt').write_bytes(bytes([0xff, 0x0a, 0x78, 0x0a, 0x78, 0x0a]))
    with server(binary, root) as c:
        failures = []
        for mode in ('lines', 'files', 'count'):
            for follow in (False, True):
                args = dict(path='bad.txt', pattern='x', limit=1, mode=mode)
                if follow:
                    args['then_read'] = 1
                reply = c.request('tools/call', dict(name='grep', arguments=args))
                result = reply['result']
                text = result['content'][0]['text']
                if not result.get('isError') or 'invalid UTF-8' not in text or 'search succeeded' in text:
                    failures.append((mode, follow, text[:200]))
        assert not failures, failures


def first_match(binary, root):
    (root/'hits.txt').write_text('unrelated\nother\nneedle first\nneedle second', encoding='utf-8')
    with server(binary, root) as c:
        results = []
        for mode in ('files', 'count'):
            result = c.call('grep', dict(path='hits.txt', pattern='needle', mode=mode, then_read=1))
            results.append((mode, result))
        for mode, result in results:
            assert result['result']['items'][0].get('line') == 3, (mode, result)
            assert 'needle first' in result['read'] and 'unrelated' not in result['read'], result
            assert 'needle second' not in result['read'], result


def visible_hits(binary, root):
    folder = root/'many'
    folder.mkdir()
    for i in range(32):
        (folder/f'{i:02}.txt').write_text('x' * 500 + f'NEEDLE_{i:02}\n', encoding='utf-8')
    with server(binary, root) as c:
        offset, seen = 0, []
        for _ in range(32):
            page = c.call('grep', dict(path='many', pattern='NEEDLE', then_read=1,
                                       limit=32, offset=offset))
            items = page['result']['items']
            for item in items:
                name = Path(item['path']).name
                marker = 'NEEDLE_' + Path(name).stem
                assert marker in page['read'], (name, page)
                seen.append(name)
            if 'next' not in page['result']:
                break
            nxt = page['result']['next']
            assert nxt > offset, page
            offset = nxt
        else:
            raise AssertionError('search pagination did not terminate')
        assert sorted(seen) == [f'{i:02}.txt' for i in range(32)], seen


def many_short_targets(binary, root):
    folder = root/'short-targets'
    folder.mkdir()
    for i in range(70):
        (folder/f'{i:02}.txt').write_text(f'NEEDLE_{i:02}\n', encoding='utf-8')
    with server(binary, root) as c:
        for tool, args in [('find', dict(path=folder.name, pattern='*.txt')),
                           ('grep', dict(path=folder.name, pattern='NEEDLE'))]:
            page = c.call(tool, dict(**args, then_read=1, limit=70))
            assert len(page['result']['items']) == 70 and 'next' not in page['result'], page
            assert all(f'NEEDLE_{i:02}' in page['read'] for i in range(70)), page
            c.call(tool, dict(**args, then_read=0), error=True)


def recall_seek(binary, root):
    text = '前言🙂\r\n错误一\r\n中间\r\n错误二'
    with server(binary, root) as c:
        key = c.call('read', {'stash': text})['ref']
        first = c.call('read', {'ref': key, 'seek': '错误', 'budget': len('错误一\r\n'.encode())})
        assert first['matched'] and first['offset'] == len('前言🙂\r\n'.encode()), first
        assert first['text'] == '错误一\r\n', first
        second = c.call('read', {'ref': key, 'seek': '错误', 'offset': first['next']})
        assert second['matched'] and second['offset'] == len('前言🙂\r\n错误一\r\n中间\r\n'.encode()), second
        assert second['text'] == '错误二' and 'next' not in second, second
        absent = c.call('read', {'ref': key, 'seek': '不存在'})
        assert absent == {'matched': False, 'bytes': len(text.encode())}, absent
        c.call('read', {'ref': key, 'seek': '错误', 'offset': 1}, error=True)
        c.call('read', {'ref': key, 'seek': ''}, error=True)


def project_edit(binary, root):
    with server(binary, root) as c:
        path = 'course/guide.txt'
        receipt = c.call('write', dict(path=path, text='期限=15\n费用=20\n结束\n'), structured=False)
        file = root/path
        rev = revision(file.read_bytes())
        assert 'saved rev=' + rev in receipt, receipt
        hit = c.call('grep', dict(path='course', pattern='期限=15|费用=20', then_read=2))
        assert len(hit['result']['items']) == 2, hit
        assert all(hit['read'].count(s) == 1 for s in ('期限=15', '费用=20', '结束')), hit
        edits = [['期限=15', '期限=25'], ['费用=20', '费用=30']]
        before = file.read_bytes()
        c.call('edit', dict(path=path, edits=edits + [['缺失', '错误']]), error=True)
        assert file.read_bytes() == before
        for invalid in ([], ['期限=15'], ['期限=15', 1], ['期限=15', '新', '2'], ['期限=15', '新', 1, 2]):
            c.call('edit', dict(path=path, edits=[invalid]), error=True)
            assert file.read_bytes() == before
        changed = c.call('edit', dict(path=path, edits=edits, rev=rev, then_read=3))
        expected = '期限=25\n费用=30\n结束\n'.encode()
        assert file.read_bytes() == expected and changed['result']['rev'] == revision(expected), changed
        assert '期限=25' in changed['read'] and '费用=30' in changed['read'], changed
        c.call('edit', dict(path=path, edits=[['期限=25', '期限=35']], rev=rev), error=True)
        assert file.read_bytes() == expected
        data = c.call('edit', dict(path=path, edits=[['期限=25', '期限=35']], out='data'))
        assert data['rev'] == revision(file.read_bytes()) and '期限=35' in file.read_text(encoding='utf-8'), data


def repeated_edit(binary, root):
    file = root/'repeat.txt'
    file.write_text('标记\n标记\n结尾\n', encoding='utf-8')
    with server(binary, root) as c:
        before = file.read_bytes()
        error = c.call('edit', dict(path='repeat.txt', edits=[['标记', '新标记']]), error=True)
        assert 'expected 1 matches' in error and 'lines 1,2' in error, error
        assert file.read_bytes() == before
        c.call('edit', dict(path='repeat.txt', edits=[['标记', '新标记', 2]]), structured=False)
        assert file.read_text(encoding='utf-8') == '新标记\n新标记\n结尾\n'


def paged_hits(binary, root):
    (root/'pages.txt').write_text(''.join(f'标记{i:02} ' + 'x' * 500 + '\n' for i in range(32)), encoding='utf-8')
    with server(binary, root) as c:
        offset, seen = 0, []
        for _ in range(32):
            page = c.call('grep', dict(path='pages.txt', pattern='标记[0-9]+', then_read=2, limit=32, offset=offset))
            for item in page['result']['items']:
                line = item['line']
                assert f'标记{line - 1:02}' in page['read'], (line, page['read'][:300])
                seen.append(line)
            if 'next' not in page['result']:
                break
            assert page['result']['next'] > offset, page['result']
            offset = page['result']['next']
        else:
            raise AssertionError('same-file pagination did not terminate')
        assert seen == list(range(1, 33)), seen


def batch_catalog(binary, root):
    folder = root/'catalog'
    folder.mkdir()
    a, b, cfile = (folder/name for name in ('courses.txt', 'prices.txt', 'notes.txt'))
    a.write_bytes('课程=入门\n状态=开放\n'.encode())
    b.write_bytes('取消期限  =  24\n费用=20\n'.encode())
    cfile.write_bytes('备注=旧\n'.encode())
    with server(binary, root) as client:
        catalog = client.request('tools/list', {})['result']['tools']
        edit = next(tool for tool in catalog if tool['name'] == 'edit')
        assert 'files' in edit['inputSchema']['properties'], edit
        rows = [['catalog/courses.txt', '课程=入门', '课程=进阶'],
                ['catalog/prices.txt', '取消期限 = 24', '取消期限=48'],
                ['catalog/courses.txt', '状态=开放', '状态=满额'],
                ['catalog/notes.txt', '备注=旧', '备注=新']]
        original = [p.read_bytes() for p in (a, b, cfile)]
        dry = client.call('edit', dict(files=rows[:1] + rows[2:3], dry_run=True, then_read=1))
        assert dry['read_skipped'] and a.read_bytes() == original[0], dry
        failure = client.call('edit', dict(files=rows, out='data'), error=True)
        assert '[1, 3]' in failure and '[2]' in failure and '[4]' in failure, failure
        assert '取消期限  =  24' in failure, failure
        assert a.read_bytes() == '课程=进阶\n状态=满额\n'.encode()
        assert b.read_bytes() == original[1] and cfile.read_bytes() == original[2]
        recovered = client.call('edit', dict(files=[
            ['catalog/prices.txt', '取消期限  =  24', '取消期限=48'],
            ['catalog/notes.txt', '备注=旧', '备注=新']], out='data'))
        assert [f['indices'] for f in recovered['files']] == [[1], [2]], recovered
        assert all(f['rev'] == revision(p.read_bytes()) for f, p in zip(recovered['files'], (b, cfile)))
        assert b.read_bytes() == '取消期限=48\n费用=20\n'.encode()
        assert cfile.read_bytes() == '备注=新\n'.encode()
        missing = client.call('edit', dict(files=[
            ['catalog/prices.txt', '不存在甲', '甲'],
            ['catalog/prices.txt', '不存在乙', '乙']]), error=True)
        assert 'edit 1' in missing and 'edit 2' in missing, missing
        assert b.read_bytes() == '取消期限=48\n费用=20\n'.encode()


def batch_insert(binary, root):
    a, b = root/'utf16.txt', root/'cr.txt'
    a.write_bytes(('\ufeff' + '序\r\n甲\r\n乙\r\n尾').encode('utf-16-le'))
    b.write_bytes('起\r丙\r丁\r终'.encode())
    with server(binary, root) as c:
        result = c.call('edit', dict(files=[
            ['utf16.txt', '甲\n乙', '\n插入', 'after'],
            ['cr.txt', '丙\n丁', '前\n', 'before']], then_read=2))
        assert a.read_bytes() == ('\ufeff' + '序\r\n甲\r\n乙\r\n插入\r\n尾').encode('utf-16-le')
        assert b.read_bytes() == '起\r前\r丙\r丁\r终'.encode()
        assert '插入' in result['read'] and '前' in result['read'], result
        before = b.read_bytes()
        c.call('edit', dict(files=[['cr.txt', '丙\n丁', 'X', 'before']], path='cr.txt'), error=True)
        assert b.read_bytes() == before


def grep_paths(binary, root):
    path = 'compact-grep.txt'
    (root/path).write_bytes(b'needle one\nneedle two\nneedle three\n')
    with server(binary, root) as c:
        compact = c.call('grep', dict(path=path, pattern='needle'), structured=False)
        lines = c.call('grep', dict(path=path, pattern='needle', mode='lines'), structured=False)
        assert compact.count(path) == 1 and lines.count(path) == 3, (compact, lines)
        assert all(s in compact and s in lines for s in ('needle one', 'needle two', 'needle three'))
        page = c.call('grep', dict(path=path, pattern='needle', limit=1, offset=1), structured=False)
        assert path in page and 'needle two' in page, page


def batch_failure_read(binary, root):
    paths = [root/f'partial-{i}.txt' for i in range(3)]
    originals = [b'prefix-private\nold-first\nread-next\nend-private\n',
                 b'second-private\n', b'unattempted-private\n']
    rows = [[paths[0].name, 'old-first', 'saved-first'],
            [paths[1].name, 'absent-second', 'replacement'],
            [paths[2].name, 'unattempted-private', 'changed']]
    with server(binary, root) as c:
        for options, first_fails, expect_read in [
            (dict(then_read=2), False, True),
            ({}, False, False),
            (dict(then_read=2, dry_run=True), False, False),
            (dict(then_read=2), True, False),
        ]:
            for path, content in zip(paths, originals):
                path.write_bytes(content)
            edits = [rows[1], rows[0], rows[2]] if first_fails else rows
            error = c.call('edit', dict(files=edits, **options), error=True)
            completed, failed, remaining = ('[]', '[1]', '[2, 3]') if first_fails else ('[1]', '[2]', '[3]')
            assert f'completed rows {completed}' in error, error
            assert f'failed group rows {failed}' in error and f'not attempted {remaining}' in error, error
            assert 'unattempted-private' not in error and 'second-private' not in error, error
            if expect_read:
                assert 'saved-first' in error and 'read-next' in error, error
                assert 'prefix-private' not in error and 'end-private' not in error, error
            else:
                assert 'saved-first' not in error and 'read-next' not in error, error
            expected = originals[0].replace(b'old-first', b'saved-first') if not first_fails and not options.get('dry_run') else originals[0]
            assert paths[0].read_bytes() == expected
            assert [p.read_bytes() for p in paths[1:]] == originals[1:]


def explicit_constraints(binary, root):
    file = root/'constraints.txt'
    original = b'private-body-constraint\n'
    file.write_bytes(original)
    with server(binary, root) as c:
        c.call('edit', dict(path=file.name, old='constraint', new='changed', rev=None), error=True)
        assert file.read_bytes() == original
        for mode in ('data', 'ref'):
            error = c.call('read', dict(files=[dict(path=file.name, rev=None)], out=mode), error=True)
            assert 'private-body-constraint' not in error, error
        read = c.call('read', dict(files=[file.name], out='data'))
        assert read['items'][0]['rev'] == revision(original), read


def binary_search_and_read_failure(binary, root):
    folder = root/'encodings'
    folder.mkdir()
    (folder/'wide.txt').write_bytes('宽字标记\n'.encode('utf-16-le'))
    with server(binary, root) as c:
        skipped = c.call('grep', dict(path=folder.name, pattern='宽字标记', out='data'))
        assert skipped['items'] == [] and skipped['skipped_binary']['count'] == 1, skipped
        assert 'encoding' in skipped['skipped_binary']['hint'], skipped
        hits = c.call('grep', dict(path=folder.name, pattern='宽字标记', encoding='utf-16le', out='data'))
        assert [Path(i['path']).name for i in hits['items']] == ['wide.txt'], hits
        (folder/'invalid.txt').write_bytes(b'\xffinvalid\n')
        error = c.call('find', dict(path=folder.name, pattern='invalid.txt', then_read=1), error=True)
        assert 'search succeeded' in error and 'read failed' in error, error


def snapshot_source_offsets(binary, root):
    file = root/'source-pages.txt'
    file.write_text('needle first\nneedle second\n', encoding='utf-8')
    with server(binary, root) as c:
        saved = c.call('grep', dict(path=file.name, pattern='needle', limit=1, out='ref'))
        assert saved['source']['next_offset'] == 1, saved
        page = c.call('read', dict(ref=saved['ref'], budget=5))
        assert page['source'] == saved['source'] and page['next'] == 5, page
        missing = c.call('read', dict(ref=saved['ref'], seek='needle second'))
        assert missing['matched'] is False and missing['source'] == saved['source'], missing
        assert 'next' not in missing, missing


def regressions(binary, root):
    failures = []
    for check in (snapshot, partial_read, invalid_utf8, first_match, visible_hits, many_short_targets, recall_seek,
                  project_edit, repeated_edit, paged_hits, batch_catalog, batch_insert, grep_paths,
                  batch_failure_read, explicit_constraints, binary_search_and_read_failure, snapshot_source_offsets):
        try:
            check(binary, root)
            print('PASS:', check.__name__)
        except AssertionError as exc:
            failures.append(check.__name__)
            print('FAIL:', check.__name__, str(exc)[:500])
    assert not failures, failures


if __name__ == '__main__':
    binary = Path(sys.argv[1]).resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix='files-composition-') as directory:
        exercise(binary, Path(directory))
        regressions(binary, Path(directory))

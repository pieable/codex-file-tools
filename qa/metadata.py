"""Black-box metadata checks. Run: python -B -S -X utf8 qa/metadata.py PATH_TO_EXE.

Imports the existing stdio client. All fixtures and servers are temporary.
"""
from pathlib import Path
import hashlib
import json
import sys
import tempfile

# Isolated Python (-I) excludes the script directory from sys.path.
sys.path.insert(0, str(Path(__file__).resolve().parent))
import accept


def call(client, name, args, fail=False):
    client.i += 1
    client.send(accept.cmd_request(client.i, name, args))
    reply = client.receive()
    assert reply['id'] == client.i, reply
    if 'error' in reply:
        assert fail, reply
        assert 'PRIVATE_BODY_725' not in reply['error']['message'], reply['error']
        return reply['error']['message']
    result = reply['result']
    assert bool(result.get('isError')) == fail, (name, str(result)[:400])
    text = result['content'][0]['text']
    assert len(text.encode()) <= 11776
    if fail:
        assert 'PRIVATE_BODY_725' not in text, text
        return text
    data = result['structuredContent']
    assert json.loads(text) == data
    return data


def check(root):
    project, sibling, docs = (root/n for n in ('project', 'sibling', 'docs'))
    for folder in (project, sibling, docs):
        folder.mkdir()
    (project/'a').write_bytes('中文🙂\r\n'.encode())
    (project/'b').write_bytes(bytes(range(256)))
    (project/'empty').write_bytes(b'')
    (project/'dir').mkdir()
    (project/'secret').write_text('PRIVATE_BODY_725', encoding='utf-8')
    (sibling/'outside').write_bytes(b'outside')
    (docs/'guide').write_bytes(b'guide')
    large = project/'large'
    with large.open('wb') as f:
        for _ in range(257):
            f.write(bytes(range(256)) * 256)
    with accept.peer(project, '--read-root', 'guide='+str(docs)) as c:
        discovery = c.start()
        assert discovery['supportedVersions'] == ['2026-07-28']
        c.send(dict(jsonrpc='2.0', id='tools', method='tools/list', params={}))
        tools = c.receive()['result']['tools']
        assert {t['name'] for t in tools} == {'read', 'find', 'grep', 'git', 'edit', 'write'}
        paths = ['a', {'path':'b'}, 'empty', 'dir', 'missing', 'target/release/app.exe',
                 '../sibling/outside', '@guide/guide']
        stat = call(c, 'read', dict(files=paths, out='stat'))['items']
        assert len(stat) == len(paths), stat
        for item, path, local in zip(stat, paths, [project/'a', project/'b', project/'empty',
                                                    project/'dir', project/'missing', project/'target/release/app.exe',
                                                    sibling/'outside', docs/'guide']):
            label = path if isinstance(path, str) else path['path']
            assert item['path'] == label, item
            if not local.exists():
                assert item['kind'] == 'missing' and 'bytes' not in item and 'mtime_ms' not in item, item
                continue
            assert item['kind'] == ('dir' if local.is_dir() else 'file'), item
            assert abs(item['mtime_ms'] - local.stat().st_mtime_ns // 1_000_000) <= 1, item
            if local.is_file():
                assert item['bytes'] == local.stat().st_size, item
            else:
                assert 'bytes' not in item, item
            assert 'rev' not in item and 'sha256' not in item, item
        files = ['a', 'b', 'empty', 'large', '../sibling/outside', '@guide/guide']
        hashes = call(c, 'read', dict(files=files, out='sha256'))['items']
        for item, local in zip(hashes, [project/'a', project/'b', project/'empty', large, sibling/'outside', docs/'guide']):
            assert item['kind'] == 'file' and item['bytes'] == local.stat().st_size, item
            assert item['sha256'] == hashlib.sha256(local.read_bytes()).hexdigest(), item
            assert 'rev' not in item, item
        assert len(hashes) == len(files)
        call(c, 'read', dict(files=['dir'], out='sha256'), fail=True)
        call(c, 'read', dict(files=['missing'], out='sha256'), fail=True)
        for bad in ('NUL.txt', 'a:stream', 'C:relative'):
            call(c, 'read', dict(files=[bad], out='stat'), fail=True)
        call(c, 'read', dict(files=['a/child'], out='stat'), fail=True)
        call(c, 'read', dict(files=['secret', 'NUL.txt'], out='sha256'), fail=True)
        full = call(c, 'read', dict(files=['empty'] * 32, out='stat'))['items']
        assert len(full) == 32 and all(item['kind'] == 'file' for item in full)
        for mode in ('stat', 'sha256'):
            full = call(c, 'read', dict(files=['empty'] * 70, out=mode))
            assert len(full['items']) == 70 and 'next' not in full
            assert all(item['path'] == 'empty' for item in full['items'])
            paths = ['a', {'path':'empty'}, 'b', 'empty'] * 140
            offset, seen, pages = 0, [], 0
            while True:
                page = call(c, 'read', dict(files=paths, out=mode, offset=offset))
                pages += 1
                seen.extend(item['path'] for item in page['items'])
                if 'next' not in page:
                    break
                assert page['next'] == len(seen) and page['next'] > offset, page
                offset = page['next']
            assert pages > 1 and seen == [p if isinstance(p, str) else p['path'] for p in paths]
        for invalid in (dict(files=[]), dict(files=['a'], offset=-1), dict(files=['a'], offset=2),
                        dict(files=[{'path':'a', 'start':1}])):
            call(c, 'read', dict(**invalid, out='stat'), fail=True)
        call(c, 'write', dict(path='a', text='bad', rev=hashes[0]['sha256']), fail=True)
        assert (project/'a').read_bytes() == '中文🙂\r\n'.encode()
        assert '中文' in c.run('read', dict(files=['a']))
        assert 'a' in c.run('find', dict(pattern='a'))
        # Search pages must retain a usable continuation when results exceed one reply.
        batch = project/'batch'
        batch.mkdir()
        for i in range(100):
            (batch/(f'{i:03}-' + '汉'*35)).write_bytes(b'x')
        offset, seen, pages = 0, [], 0
        for _ in range(100):
            page = call(c, 'find', dict(path='batch', out='stat', offset=offset, limit=100))
            pages += 1
            seen.extend(item['path'] for item in page['items'])
            assert all(item['kind'] == 'file' and item['bytes'] == 1 for item in page['items'])
            if 'next' not in page:
                break
            assert page['next'] > offset, page
            offset = page['next']
        else:
            raise AssertionError('find pagination did not terminate')
        assert len(seen) == len(set(seen)) == 100, len(seen)
        assert pages > 1, 'fixture did not exercise pagination'
    # Cancellation can race a completed read. Both outcomes must leave the session usable.
    with accept.peer(project) as c:
        c.start()
        c.send(accept.cmd_request('hash', 'read', dict(files=['large'] * 32, out='sha256')))
        c.send(dict(jsonrpc='2.0', method='notifications/cancelled', params={'requestId':'hash'}))
        c.send(dict(jsonrpc='2.0', method='ping', id='alive'))
        for _ in range(3):
            reply = c.receive()
            if reply['id'] == 'alive':
                assert 'result' in reply, reply
                break
            assert reply['id'] == 'hash', reply
        else:
            raise AssertionError('server did not acknowledge ping after cancellation')
    assert large.stat().st_size == 257 * 65536


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='files-metadata-') as d:
        check(Path(d))
    assert not Path(d).exists()
    print('PASS: metadata, hashes, paths, pagination and legacy calls')

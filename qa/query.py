"""Black-box JSON/JSONL queries through the public read tool.

Run: python -I -S -B -X utf8 qa/query.py PATH_TO_EXE
All input data is synthetic and confined to a temporary directory.
"""
from pathlib import Path
import json
import sys
import tempfile

sys.path.insert(0, str(Path(__file__).resolve().parent))
from composition import Client, server


def query(client, files, **options):
    return client.call('read', dict(files=files, query=options))


def fixture(root):
    rows = [
        {'课程': '中文入门', '地区': '上海', '开放': True, 'meta': {'a/b': {'~值': 1}}},
        {'课程': '绘画进阶', '地区': '北京', '开放': False, '备注': None},
        {'课程': '中文提高', '地区': '上海', '开放': True, '备注': '晚间'},
        {'课程': '未定课程', '开放': True, '备注': None},
    ]
    # One compact document, a nested array, and a BOM/CRLF JSONL stream.
    (root/'课程.json').write_text(json.dumps({'payload': {'items': rows}}, ensure_ascii=False,
                                            separators=(',', ':')), encoding='utf-8')
    lines = '\r\n'.join(json.dumps(row, ensure_ascii=False) for row in rows)
    (root/'课程.jsonl').write_bytes(('\ufeff\r\n' + lines + '\r\n  \r\n').encode())
    (root/'课程.ndjson').write_text('\n'.join(json.dumps(r, ensure_ascii=False) for r in rows),
                                   encoding='utf-8')
    return rows


def collect_pages(first, fetch, expected):
    collected = list(first.get('rows', []))
    page = first
    while 'next' in page:
        offset = page['next']
        assert offset == len(collected) and offset > 0, page
        page = fetch(offset)
        new_rows = page.get('rows', [])
        assert new_rows, page
        collected.extend(new_rows)
    assert collected == expected, len(collected)


def uneven_pages(client, root):
    rows = [{'t': 0, 'x': 'a' * 100}, {'t': 0, 'x': 'b' * 100}]
    rows += [{'t': i} for i in range(1, 15) for _ in range(2)]
    rows.append({'t': 15, 'x': 'c' * 11122})
    (root/'uneven.json').write_text(json.dumps(rows), encoding='utf-8')
    conditions = [{'t': i} for i in range(1, 16)] + [{'t': 0}]
    result = query(client, ['uneven.json'], where=conditions, select=['x'])
    assert len(json.dumps(result, ensure_ascii=False, separators=(',', ':')).encode()) <= 11776
    cases = result['cases']
    assert len(cases) == len(conditions), cases
    for case, condition in zip(cases, conditions):
        matches = [row for row in rows if row['t'] == condition['t']]
        expected = [{'x': row['x']} if 'x' in row else {} for row in matches]
        assert case['matched'] == len(matches), case
        collect_pages(case, lambda offset: query(client, ['uneven.json'], where=condition,
                                                 select=['x'], offset=offset), expected)


def expanded_queries(client, root, schema):
    # Check only the published limits that previously rejected valid queries.
    props = schema['properties']['query']['properties']
    where = {branch['type']: branch for branch in props['where']['oneOf']}
    assert 'maxItems' not in schema['properties']['files']
    assert 'maximum' not in props['limit'] and 'maxItems' not in props['select']
    assert 'maxProperties' not in where['object'] and 'maxItems' not in where['array']
    assert 'maxProperties' not in where['array']['items']
    fields = {f'f{i}': i for i in range(40)}
    (root/'wide.json').write_text(json.dumps([fields]), encoding='utf-8')
    paths = [f'part-{i}.json' for i in range(35)]
    for path in paths:
        (root/path).write_text(json.dumps([fields]), encoding='utf-8')
    items = query(client, paths)['items']
    assert [i['path'] for i in items] == paths and all(i['matched'] == 1 for i in items), items
    wide = query(client, ['wide.json'], where=fields, select=list(fields), limit=101)
    assert wide == {'matched': 1, 'rows': [fields]}, wide
    records = [{'i': i} for i in range(40)]
    (root/'filters.jsonl').write_text('\n'.join(json.dumps(r) for r in records), encoding='utf-8')
    cases = query(client, ['filters.jsonl'], where=records, select=['i'])['cases']
    assert [c['rows'] for c in cases] == [[r] for r in records], cases
    assert all(c['matched'] == 1 for c in cases), cases
    many = [{'i': i} for i in range(130)]
    (root/'small.json').write_text(json.dumps(many), encoding='utf-8')
    result = query(client, ['small.json'], select=['i'], limit=200)
    assert result == {'matched': 130, 'rows': many}, result
    # Large input options should not be mistaken for a large response.
    result = query(client, ['small.json'], where={'i': 129},
                   select=['i'] + [f'absent{i}' for i in range(1000)], limit=1_000_000)
    assert result == {'matched': 1, 'rows': [many[-1]]}, result

    # Shared byte budget, unequal row lengths, independent continuation offsets.
    records = [{'i': i, 'text': '界' * n} for i, n in enumerate((700, 1300, 300, 900, 1100))]
    for path in ('large-a.json', 'large-b.json'):
        (root/path).write_text(json.dumps(records, ensure_ascii=False), encoding='utf-8')
    result = query(client, ['large-a.json', 'large-b.json'], select=[''], limit=200)
    assert [i['matched'] for i in result['items']] == [5, 5], result
    for item in result['items']:
        collect_pages(item, lambda offset: query(client, [item['path']], select=[''], limit=200,
                                                  offset=offset), records)
    cases = query(client, ['large-a.json'], where=[{'i': 0}, {}, {'i': 4}],
                  select=[''], limit=200)['cases']
    assert [c['matched'] for c in cases] == [1, 5, 1], cases
    for case, condition in zip(cases, ({'i': 0}, {}, {'i': 4})):
        expected = [r for r in records if all(r[k] == v for k, v in condition.items())]
        collect_pages(case, lambda offset: query(client, ['large-a.json'], where=condition,
                                                 select=[''], limit=200, offset=offset), expected)
    (root/'oversized.json').write_text(json.dumps([{'text': '界' * 5000}], ensure_ascii=False), encoding='utf-8')
    client.call('read', dict(files=['oversized.json'], query={'select': ['']}), error=True)
    (root/'groups.json').write_text(json.dumps([{'g': str(i) + '界' * 100} for i in range(60)],
                                               ensure_ascii=False), encoding='utf-8')
    client.call('read', dict(files=['groups.json'], query={'group': 'g'}), error=True)
    uneven_pages(client, root)


def object_entries(client, root):
    (root/'图层.json').write_text(json.dumps({
        'a/b~': {'z': None, 'a/b': {'size': 2}, 'a~b': {'size': 3}}
    }), encoding='utf-8')
    (root/'其他图层.json').write_text('{"a/b~":{"b":{"size":2}}}', encoding='utf-8')
    opts = {'entries': True, 'from': '/a~1b~0'}
    first = query(client, ['图层.json'], **opts, select=['key', '/value/size'], limit=1)
    assert first == {'matched': 3, 'rows': [{'key': 'a/b', '/value/size': 2}], 'next': 1}, first
    second = query(client, ['图层.json'], **opts, select=['key', 'value'], offset=first['next'], limit=1)
    assert second == {'matched': 3, 'rows': [{'key': 'a~b', 'value': {'size': 3}}], 'next': 2}, second
    last = query(client, ['图层.json'], **opts, select=['key', 'value'], offset=second['next'])
    assert last == {'matched': 3, 'rows': [{'key': 'z', 'value': None}]}, last
    multi = query(client, ['图层.json', '其他图层.json'], **opts,
                  where=[{'/value/size': 2}, {}], group='/value/size', select=['key'])
    assert [item['path'] for item in multi['items']] == ['图层.json', '其他图层.json'], multi
    cases = multi['items'][0]['cases']
    assert cases[0]['rows'] == [{'key': 'a/b'}] and cases[0]['matched'] == 1, cases
    assert cases[1]['matched'] == 3, cases
    assert {'missing': True, 'count': 1} in cases[1]['groups'], cases
    assert multi['items'][1]['cases'][0]['rows'] == [{'key': 'b'}], multi
    legacy = query(client, ['图层.json'], entries=False, **{'from': '/a~1b~0'}, select=[''])
    assert legacy['rows'] == [{'z': None, 'a/b': {'size': 2}, 'a~b': {'size': 3}}], legacy
    (root/'大对象.json').write_text(json.dumps({'huge': 'x' * 20000}), encoding='utf-8')
    assert query(client, ['大对象.json'], entries=True, select=['key']) == {
        'matched': 1, 'rows': [{'key': 'huge'}]}
    client.call('read', dict(files=['大对象.json'], query={'entries': True, 'select': ['value']}), error=True)
    for file, options in [
        ('图层.json', {'entries': True, 'from': '/a~1b~0/z'}),
        ('图层.json', {'entries': True, 'from': 'missing'}),
        ('图层.json', {'entries': 'true'}),
        ('图层.json', {'entries': None}),
        ('课程.jsonl', {'entries': True}),
        ('课程.json', {'entries': True, 'from': '/payload/items'}),
    ]:
        client.call('read', dict(files=[file], query=options), error=True)


def exercise(binary, root):
    rows = fixture(root)
    with server(binary, root) as client:
        catalog = client.request('tools/list', {})['result']['tools']
        assert {tool['name'] for tool in catalog} == {'read', 'find', 'grep', 'git', 'edit', 'write'}
        schema = next(t for t in catalog if t['name'] == 'read')['inputSchema']
        assert 'query' in schema['properties'], schema

        # Nested JSON selection and automatic JSONL detection give the same records.
        expected = {'matched': 4, 'rows': rows}
        nested = query(client, ['课程.json'], **{'from': '/payload/items', 'select': ['']})
        assert nested == expected, nested
        for path in ('课程.jsonl', '课程.ndjson'):
            result = query(client, [path], select=[''])
            assert result == expected, result
        assert query(client, ['课程.jsonl']) == {'matched': 4}
        assert query(client, ['课程.jsonl'], where={'地区': '不存在'}) == {'matched': 0}

        # AND, exact scalar types, pointer escaping, and null versus missing.
        assert query(client, ['课程.jsonl'], where={'地区': '上海', '开放': True},
                     select=[''])['rows'] == [rows[0], rows[2]]
        assert query(client, ['课程.jsonl'], where={'/meta/a~1b/~0值': 1},
                     select=[''])['rows'] == [rows[0]]
        assert query(client, ['课程.jsonl'], where={'备注': None}, select=[''])['rows'] == [rows[1], rows[3]]
        assert query(client, ['课程.jsonl'], where={'开放': 1}) == {'matched': 0}
        assert query(client, ['课程.json'], **{'from': '/payload/items/0', 'select': ['']})['rows'] == [rows[0]]
        (root/'对象.json').write_bytes(('\ufeff' + json.dumps(rows[0], ensure_ascii=False)).encode())
        assert query(client, ['对象.json'], select=['']) == {'matched': 1, 'rows': [rows[0]]}
        assert client.call('read', dict(files=['课程.jsonl'], query={'select': ['']}, out='data')) == expected
        pointer = query(client, ['课程.jsonl'], select=['/meta/a~1b/~0值'], limit=1)
        assert pointer['rows'] == [{'/meta/a~1b/~0值': 1}], pointer
        projected = query(client, ['课程.jsonl'], select=['课程', '备注'])
        assert projected['rows'] == [
            {'课程': '中文入门'}, {'课程': '绘画进阶', '备注': None},
            {'课程': '中文提高', '备注': '晚间'}, {'课程': '未定课程', '备注': None}], projected

        grouped = query(client, ['课程.jsonl'], group='地区')
        assert grouped['matched'] == 4
        assert sorted(grouped['groups'], key=lambda g: str(g.get('value', ''))) == sorted(
            [{'value': '上海', 'count': 2}, {'value': '北京', 'count': 1}, {'missing': True, 'count': 1}],
            key=lambda g: str(g.get('value', ''))), grouped
        nulls = query(client, ['课程.jsonl'], group='备注')
        assert {'value': None, 'count': 2} in nulls['groups']
        assert {'missing': True, 'count': 1} in nulls['groups']

        # Each case counts independently, including overlapping matches.
        cases = query(client, ['课程.jsonl'], where=[{'开放': True}, {'地区': '上海'}, {'地区': '不存在'}],
                      select=[''], limit=1, offset=1)['cases']
        assert [case['matched'] for case in cases] == [3, 2, 0], cases
        assert cases[0]['rows'] == [rows[2]] and cases[0]['next'] == 2, cases
        assert cases[1]['rows'] == [rows[2]] and 'next' not in cases[1], cases
        assert not cases[2].get('rows'), cases

        multi = query(client, ['课程.jsonl', '课程.ndjson'], where={'开放': False}, select=[''])
        assert [item['path'] for item in multi['items']] == ['课程.jsonl', '课程.ndjson'], multi
        assert all(item['matched'] == 1 and item['rows'] == [rows[1]] for item in multi['items']), multi

        # The default page and explicit limits apply to returned rows only.
        many = [{'序号': i, '地区': '上海'} for i in range(125)]
        (root/'单行.json').write_text(json.dumps(many, ensure_ascii=False, separators=(',', ':')), encoding='utf-8')
        first = query(client, ['单行.json'], select=['序号'])
        assert first['matched'] == 125 and len(first['rows']) == 20 and first['next'] == 20, first
        second = query(client, ['单行.json'], select=['序号'], offset=first['next'], limit=100)
        assert second['matched'] == 125 and second['rows'][0] == {'序号': 20} and second['next'] == 120, second
        last = query(client, ['单行.json'], select=['序号'], offset=second['next'], limit=100)
        assert last['rows'] == [{'序号': i} for i in range(120, 125)] and 'next' not in last, last
        count = query(client, ['单行.json'], group='地区')
        assert count['matched'] == 125 and count['groups'] == [{'value': '上海', 'count': 125}], count

        # Explicit format wins when a filename alone is ambiguous.
        (root/'数组.jsonl').write_text(json.dumps(rows, ensure_ascii=False), encoding='utf-8')
        assert query(client, ['数组.jsonl'], format='json', select=['']) == expected
        (root/'流.txt').write_text('\n'.join(json.dumps(r, ensure_ascii=False) for r in rows), encoding='utf-8')
        assert query(client, ['流.txt'], format='jsonl', select=['']) == expected
        (root/'坏行.jsonl').write_bytes('{"课程":"正确"}\n\n{坏行}\n'.encode())
        error = client.call('read', dict(files=['坏行.jsonl'], query={'select': [''], 'limit': 1}), error=True)
        assert error, 'invalid JSONL must report an error'
        for invalid in ({'limit': 101}, {'select': [''], 'limit': 0}, {'select': [''], 'offset': -1}):
            client.call('read', dict(files=['课程.jsonl'], query=invalid), error=True)
        expanded_queries(client, root, schema)
        object_entries(client, root)

    # Query remains available when writes are disabled.
    client = Client(binary, root, '--read-only')
    try:
        client.start()
        assert query(client, ['课程.jsonl'], select=['']) == expected
    finally:
        client.close()


if __name__ == '__main__':
    binary = Path(sys.argv[1]).resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix='files-query-') as directory:
        exercise(binary, Path(directory))
    print('PASS: public JSON/JSONL queries')

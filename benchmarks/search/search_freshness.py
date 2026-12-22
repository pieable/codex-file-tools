"""Measure immediate literal search freshness in isolated synthetic Git roots."""
import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import time
sys.dont_write_bytecode = True
from search_lab import binary_identity, close_checked, init_repo, isolated_environment, load_benchmark


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('--files', required=True)
    parser.add_argument('--fff', required=True)
    parser.add_argument('--bench-dir', required=True)
    parser.add_argument('--work', required=True, help='parent directory for a new temporary experiment')
    parser.add_argument('--report', required=True)
    parser.add_argument('--samples', type=int, default=4)
    parser.add_argument('--window', type=float, default=3.0)
    parser.add_argument('--interval', type=float, default=0.05)
    args = parser.parse_args()
    if args.samples < 1 or args.window <= 0 or args.interval <= 0:
        parser.error('samples, window and interval must be positive')
    args.files = str(Path(args.files).resolve(strict=True))
    args.fff = str(Path(args.fff).resolve(strict=True))
    bench = load_benchmark(args.bench_dir)
    Path(args.work).mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix='search-freshness-', dir=args.work) as temporary, isolated_environment(Path(temporary) / 'state'):
        work = Path(temporary).resolve()
        report = run(bench, args, work)
        with Path(args.report).open('x', encoding='utf-8') as destination:
            json.dump(report, destination, indent=2, ensure_ascii=False)
            destination.write('\n')
        failures = sum(not row['recovered'] or any(o['error'] for o in row['observations']) or
                       row['old_token_explicitly_absent'] is False
                       for rows in report['results'].values() for row in rows)
        print(f'Completed; {failures} samples had errors or did not recover.')
        return 1 if failures else 0


def search(client, kind, root, token):
    params = ({'path': str(root), 'pattern': token, 'literal': True, 'mode': 'lines'}
              if kind == 'files' else
              {'path': '.', 'query': token, 'mode': 'literal', 'context': 0})
    try:
        result, _, _ = client.request('tools/call', {'name': 'grep', 'arguments': params})
    except Exception as exc:
        return {'hits': [], 'error': True, 'error_type': type(exc).__name__,
                'approximate': False, 'valid_exact_response': False, 'no_matches': False, 'text': ''}
    output = '\n'.join(x['text'] for x in result.get('content', []) if x.get('type') == 'text')
    output = output.replace(str(root), '<root>').replace(root.as_posix(), '<root>')
    # Responses should be relative to the repository. Never publish other absolute paths.
    output = re.sub(r'[A-Za-z]:[/\\][^\r\n]*', '<absolute path omitted>', output)
    hits = []
    current = None
    valid = bool(output.strip())
    no_matches = output.strip() in ('[no results]', '0 matches.')
    approximate = bool(re.search(r'\d+ approximate', output))
    for line in output.splitlines():
        if not line.strip() or no_matches:
            continue
        m = re.match(r'^(.+):(\d+):\s*(.*)$', line)
        if m and token in m.group(3):
            hits.append([m.group(1).replace('\\', '/'), int(m.group(2)), m.group(3)])
            continue
        m = re.match(r'^\s*(\d+):\s*(.*)$', line)
        if m and current and token in m.group(2):
            hits.append([current, int(m.group(1)), m.group(2)])
        elif re.fullmatch(r'[A-Za-z0-9_. /\\-]+\.txt', line):
            current = line.replace('\\', '/')
        else:
            valid = False
    valid = valid and (no_matches or bool(hits)) and not approximate
    error = bool(result.get('isError'))
    return {'hits': hits, 'error': error,
            'approximate': approximate, 'valid_exact_response': valid,
            'no_exact_matches': not error and (no_matches or bool(re.match(r'^0 exact matches\. \d+ approximate:', output))),
            'no_matches': no_matches, 'text': output}


def run(bench, args, work):
    report = {'samples_per_operation': args.samples, 'window_seconds': args.window,
              'poll_interval_seconds': args.interval,
              'observation': 'Correct means target token and path match, or an explicit no-match response for deletion; it does not establish global index freshness. First search follows filesystem operation; subsequent calls sleep interval after response. Window bounds start times, not call completion. Timing uses perf_counter.',
              'binaries': {kind: binary_identity(getattr(args, kind)) for kind in ('files', 'fff')},
              'results': {}, 'negative_controls': {}}
    for kind in ('files', 'fff'):
        root = work / (kind + '-repo')
        init_repo(root)
        (root / 'anchor.txt').write_text('ANCHOR_READY\n', encoding='utf-8')
        command = ([args.files, '--read-only', '--root', str(root)] if kind == 'files' else
                   [args.fff, '--no-update-check', '--log-file', str(work / 'state' / 'logs' / 'fff.log')])
        client = bench.Client(command, 20, cwd=root)
        rows = []
        try:
            deadline = time.monotonic() + 20
            while True:
                ready = search(client, kind, root, 'ANCHOR_READY')
                if (ready['valid_exact_response'] and not ready['error'] and
                        ready['hits'] == [['anchor.txt', 1, 'ANCHOR_READY']]):
                    break
                if time.monotonic() >= deadline:
                    raise RuntimeError('Index did not become ready')
                time.sleep(args.interval)
            negative = search(client, kind, root, 'ABSENT_CONTROL_XYZ')
            report['negative_controls'][kind] = negative
            if negative['error'] or not negative['no_exact_matches']:
                raise RuntimeError('Negative control did not report zero exact matches')
            for op in ('rewrite', 'replace', 'create', 'rename', 'delete'):
                for n in range(args.samples):
                    stem = f'{op}_{n:02d}'
                    old = f'OLD_{stem}'
                    new = f'NEW_{stem}'
                    path = root / (stem + '.txt')
                    target = root / (stem + '_renamed.txt')
                    if op != 'create':
                        path.write_text(old + '\n', encoding='utf-8')
                        deadline = time.monotonic() + 20
                        while True:
                            baseline = search(client, kind, root, old)
                            if (baseline['valid_exact_response'] and not baseline['error'] and
                                    baseline['hits'] == [[path.name, 1, old]]):
                                break
                            if time.monotonic() >= deadline:
                                raise RuntimeError('Baseline not indexed')
                            time.sleep(args.interval)
                    if op == 'rewrite':
                        with path.open('r+b') as f:
                            f.write((new + '\n').encode())
                            f.truncate()
                    elif op == 'replace':
                        temp = root / (stem + '.tmp')
                        temp.write_text(new + '\n', encoding='utf-8')
                        os.replace(temp, path)
                    elif op == 'create':
                        path.write_text(new + '\n', encoding='utf-8')
                    elif op == 'rename':
                        path.rename(target)
                    else:
                        path.unlink()
                    start = time.perf_counter()
                    token = old if op in ('rename', 'delete') else new
                    expected = ([] if op == 'delete' else
                                [[target.name if op == 'rename' else path.name, 1, token]])
                    observations = []
                    while True:
                        elapsed = time.perf_counter() - start
                        result = search(client, kind, root, token)
                        correct = (not result['error'] and result['valid_exact_response'] and
                                   result['hits'] == expected and (bool(expected) or result['no_matches']))
                        observations.append({'start_ms': round(elapsed * 1000, 3),
                                             'end_ms': round((time.perf_counter() - start) * 1000, 3),
                                             'correct': correct, **result})
                        if correct or time.perf_counter() - start + args.interval > args.window:
                            break
                        time.sleep(args.interval)
                    # Verify the filesystem after the immediate search and polling.
                    disk_path = target if op == 'rename' else path
                    if op == 'delete':
                        assert not path.exists()
                    else:
                        assert disk_path.read_text(encoding='utf-8') == ((old if op == 'rename' else new) + '\n')
                        if op == 'rename':
                            assert not path.exists()
                    old_check = search(client, kind, root, old) if op in ('rewrite', 'replace') else None
                    old_absent = old_check.get('no_exact_matches', False) if old_check is not None else None
                    rows.append({'operation': op, 'sample': n, 'expected': expected,
                                 'first_correct': observations[0]['correct'],
                                 'recovered': observations[-1]['correct'],
                                 'old_token_check_after_polling': old_check,
                                 'old_token_explicitly_absent': old_absent if old_check is not None else None,
                                 'observations': observations})
        finally:
            close_checked(client)
        report['results'][kind] = rows
    return report


if __name__ == '__main__':
    try:
        sys.exit(main())
    except Exception as exc:
        print(f'Experiment failed: {type(exc).__name__}', file=sys.stderr)
        sys.exit(1)

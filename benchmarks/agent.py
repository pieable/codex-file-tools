"""Run paired Codex trials on synthetic files. See --help; --run uses model quota."""
import argparse
import hashlib
import json
from pathlib import Path
import queue
import random
import re
import subprocess
import sys
import tempfile
import threading
import time


def sample(root, task, seed):
    rng = random.Random(seed)

    def token():
        return f'{rng.getrandbits(48):012x}'

    def write(name, lines):
        path = root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text('\n'.join(lines) + '\n', encoding='utf-8')

    if task == 'search_calls':
        target = f'handle_{token()}'
        value = token()
        names = [f'handler_{i}' for i in range(45)] + [target]
        rng.shuffle(names)
        write('src/dispatch.py', [f'from handlers.part_{i} import {name}' for i, name in enumerate(names)] +
              [f'{name}()' for name in names for _ in range(3)])
        write('src/handlers/__init__.py', [''])
        for i, name in enumerate(names):
            write(f'src/handlers/part_{i}.py',
                  [f'# Reference to {target}()', f'def {name}():',
                   f'    return "{value if name == target else token()}"'])
        write('src/notes.py', [f'# {target}() returns "{token()}"'] +
              [f'# reference {name}' for name in names])
        prompt = f'查明被调用的 {target} 函数在声明中直接返回的字符串，只输出该字符串。'
        answers = [value]
    elif task == 'search_path':
        value = token()
        locations = [(token(), token()) for _ in range(16)]
        selected = rng.randrange(len(locations))
        for i, (parent, child) in enumerate(locations):
            category = 'settled' if i == selected else rng.choice(['pending', 'reversed'])
            write(f'{parent}/{child}/settlement_{token()}.txt',
                  [f'status={category}', f'value={value if i == selected else token()}'])
            write(f'{parent}/{child}/archive_{token()}.txt',
                  ['status=settled', f'value={token()}'])
        prompt = '在文件名含 settlement_ 的记录中，找到正文 status 为 settled 的记录，只输出其 value。'
        answers = [value]
    elif task == 'search_absent':
        symbols = [f'handle_{token()}', f'handle_{token()}']
        missing = seed % 2
        value = token()
        write('src/calls.py', [f'{name}()' for name in symbols for _ in range(4)])
        write('src/handlers.py', [f'def decoy_{i}():\n    return "{token()}"' for i in range(40)] +
              [f'def {symbols[1 - missing]}():\n    return "{value}"'])
        prompt = (f'核实 {symbols[0]} 和 {symbols[1]} 的函数声明。按此顺序输出各自直接返回的字符串，'
                  '没有声明的输出 MISSING，用英文逗号分隔，只输出结果。')
        answers = ['MISSING' if i == missing else value for i in range(2)]
    elif task == 'documents':
        answers = []
        for name in ('alpha.txt', 'beta.txt', 'gamma.txt'):
            value = token()
            write(name, ['记录说明', '标识如下', value, '结束'])
            answers.append(value)
        prompt = '读取 alpha.txt、beta.txt、gamma.txt，按此顺序输出各文件第三行的标识，使用英文逗号分隔，只输出标识。'
    elif task == 'manifest':
        entries, answers = [], []
        for name in ('north.txt', 'south.txt'):
            lines = [token() for _ in range(35)]
            indices = sorted(rng.sample(range(1, 36), 5))
            write(name, lines)
            entries.append({'path': name, 'lines': indices})
            answers.extend(lines[i - 1] for i in indices)
        write('manifest.json', [json.dumps(entries, ensure_ascii=False)])
        prompt = '读取 manifest.json，按清单顺序取各文件指定行号的标识（行号从 1 开始），按清单及行号顺序用英文逗号分隔，只输出标识。'
    else:
        rows = []
        answers = []
        for group in 'ABC':
            count = 0
            for _ in range(110):
                active = rng.choice([True, False])
                priority = rng.choice(['low', 'medium', 'high'])
                rows.append(json.dumps({'id': token(), 'group': group, 'active': active, 'priority': priority}))
                count += active and priority == 'high'
            answers.append(str(count))
        rng.shuffle(rows)
        write('events.jsonl', rows)
        prompt = '统计 events.jsonl 中 active 为 true 且 priority 为 high 的记录，按 group A、B、C 顺序输出数量，使用英文逗号分隔，只输出数字。'
    return prompt + ' 仅使用当前目录中的题目文件，不访问其他文件。', ','.join(answers)


def files_shape(item):
    """Return only bounded categories; never retain argument values or names."""
    operation = item.get('tool')
    operation = operation if operation in ('read', 'find', 'grep', 'git') else 'unknown'
    fields = {'read': ('array',), 'find': ('array', 'fuzzy', 'then_read'),
              'grep': ('multi_terms', 'multi_paths', 'definitions', 'context', 'then_read'),
              'git': ('array',), 'unknown': ()}
    shape = {'operation': operation, **{k: 'unknown' for k in fields[operation]}}
    args = item.get('arguments')
    if isinstance(args, str):
        try:
            args = json.loads(args)
        except ValueError:
            return shape
    if not isinstance(args, dict) or operation == 'unknown':
        return shape
    def classify(key, valid, enabled):
        if key not in args:
            return 'no'
        value = args[key]
        return ('yes' if enabled(value) else 'no') if valid(value) else 'unknown'

    integer = lambda v: type(v) is int
    if 'array' in shape:
        key = {'read': 'files', 'find': 'queries', 'git': 'paths'}[operation]
        shape['array'] = classify(key, lambda v: isinstance(v, list), bool)
    if 'fuzzy' in shape:
        shape['fuzzy'] = classify('fuzzy', lambda v: isinstance(v, str), bool)
    if 'then_read' in shape:
        shape['then_read'] = classify('then_read', integer, lambda v: v > 0)
    if operation == 'grep':
        for field, key in (('multi_terms', 'pattern'), ('multi_paths', 'paths')):
            shape[field] = classify(key, lambda v: isinstance(v, (str, list)),
                                    lambda v: isinstance(v, list) and len(v) > 1)
        shape['definitions'] = classify('definitions', lambda v: type(v) is bool, bool)
        context = args.get('context')
        if 'context' not in args:
            shape['context'] = 'absent'
        elif integer(context) and context >= 0:
            shape['context'] = 'symmetric'
        elif (isinstance(context, list) and len(context) == 2
              and all(integer(v) and v >= 0 for v in context)):
            shape['context'] = 'symmetric' if context[0] == context[1] else 'asymmetric'
    return shape


class Events:
    def __init__(self, diagnostic_values=None):
        self.started = self.completed = self.first = None
        self.outer_first = None
        self.open = {}
        self.intervals = []
        self.counts = {'shell': 0, 'files': 0, 'other_mcp': 0}
        self.flags = set()
        self.answer = None
        self.usage = {}
        self.output_bytes = 0
        self.bytes_known = True
        self.trace = []
        self.records = {}
        self.outer_trace = []
        self.targets = tuple(diagnostic_values) if diagnostic_values is not None else None
        self.first_matches = {}
        self.output_unknown = False

    def observe_output(self, texts, complete, record, now):
        if self.targets is None:
            return
        if not complete or record['start'] is None:
            self.output_unknown = True
        for value in self.targets:
            if value not in self.first_matches and any(value in text for text in texts):
                self.first_matches[value] = {
                    'call': record['call'],
                    'receipt_s': round(now - self.started, 3) if self.started is not None else None}

    def diagnostic(self, expected):
        if self.targets is None:
            return None
        known = (bool(self.trace) and not self.open and not self.output_unknown
                 and self.started is not None and self.completed is not None
                 and not self.flags.intersection({'timeout', 'launch_failure', 'process_failure',
                     'turn_error', 'incomplete_turn', 'invalid_event', 'missing_tool_start',
                     'missing_tool_id', 'missing_tool_result', 'duplicate_tool_start'}))
        matches = [{'status': 'seen', **self.first_matches[v]} if v in self.first_matches
                   else {'status': 'not_seen' if known else 'unknown', 'call': None, 'receipt_s': None}
                   for v in self.targets]
        answer = self.answer.strip() if self.answer is not None else ''
        pattern = r'\s*,\s*'.join(re.escape(part) for part in expected.split(','))
        if not answer:
            answer_status = 'no_answer'
        elif answer == expected:
            answer_status = 'exact'
        elif re.search(pattern, answer):
            answer_status = 'expected_with_extra'
        else:
            answer_status = 'different'
        return {'receipts': matches, 'answer_status': answer_status}

    def accept(self, event, now):
        kind = event.get('type')
        if kind == 'turn.started':
            self.started = now
        elif kind == 'turn.completed':
            self.completed = now
            usage = event.get('usage') or {}
            self.usage = {k: usage[k] for k in ('input_tokens', 'cached_input_tokens', 'output_tokens', 'reasoning_output_tokens') if isinstance(usage.get(k), int)}
        elif kind in ('turn.failed', 'error'):
            self.flags.add('turn_error')
        if kind == 'refusal':
            self.flags.add('refusal')
        if kind == 'item.updated':
            item = event.get('item') or {}
            if item.get('type') == 'refusal' or item.get('status') in ('declined', 'denied'):
                self.flags.add('refusal')
        if kind not in ('item.started', 'item.completed'):
            return
        item = event.get('item') or {}
        typ = item.get('type')
        if kind == 'item.started' and typ in ('tool_call', 'command_execution', 'mcp_tool_call') and self.outer_first is None:
            self.outer_first = now
        if typ == 'tool_call':
            self.outer_trace.append((kind, now))
            if item.get('status') in ('declined', 'denied', 'failed', 'cancelled'):
                self.flags.add('tool_failure')
        if typ == 'refusal' or item.get('status') in ('declined', 'denied'):
            self.flags.add('refusal')
        if typ == 'agent_message' and kind == 'item.completed' and item.get('phase') == 'final_answer':
            self.answer = item.get('text', '')
        if typ == 'command_execution':
            category = 'shell'
        elif typ == 'mcp_tool_call':
            category = 'files' if item.get('server') == 'files' else 'other_mcp'
        else:
            return  # tool_call can wrap the inner call and must not be counted twice
        key = (category, item.get('id'))
        if item.get('id') is None:
            self.flags.add('missing_tool_id')
            key = (category, object())
        if kind == 'item.started' and self.first is None:
            self.first = now
        if kind == 'item.started':
            if key not in self.open:
                self.open[key] = now
                self.counts[category] += 1
                record = {'call': len(self.trace) + 1, 'tool': category, 'start': now, 'end': None, 'outcome': 'incomplete'}
                if category == 'files':
                    record['shape'] = files_shape(item)
                self.trace.append(record)
                self.records[key] = record
            else:
                self.flags.add('duplicate_tool_start')
        else:
            if key in self.open:
                self.intervals.append((self.open.pop(key), now))
                record = self.records.pop(key)
                record['end'] = now
            else:
                self.counts[category] += 1
                self.flags.add('missing_tool_start')
                record = {'call': len(self.trace) + 1, 'tool': category, 'start': None, 'end': now, 'outcome': 'incomplete'}
                self.trace.append(record)
            if category == 'files' and ('arguments' in item or 'shape' not in record):
                record['shape'] = files_shape(item)
            result = item.get('result')
            record['outcome'] = 'returned'
            if item.get('status') in ('failed', 'cancelled', 'declined', 'denied') or item.get('exit_code') not in (None, 0) or item.get('error') or (isinstance(result, dict) and result.get('isError')):
                self.flags.add('tool_failure')
                record['outcome'] = 'failed'
            elif (category == 'shell' and item.get('exit_code') is None) or (category != 'shell' and result is None):
                self.flags.add('missing_tool_result')
                record['outcome'] = 'unknown'
            if category == 'shell':
                output = item.get('aggregated_output')
                self.observe_output([output] if isinstance(output, str) else [],
                                    isinstance(output, str), record, now)
                if isinstance(output, str):
                    self.output_bytes += len(output.encode('utf-8'))
                else:
                    self.bytes_known = False
            else:
                content = result.get('content') if isinstance(result, dict) else None
                texts = [c['text'] for c in content if isinstance(c, dict)
                         and c.get('type') == 'text' and isinstance(c.get('text'), str)] if isinstance(content, list) else []
                self.observe_output(texts, isinstance(content, list) and len(texts) == len(content),
                                    record, now)
                if isinstance(content, list) and all(isinstance(c, dict) and c.get('type') == 'text' and isinstance(c.get('text'), str) for c in content):
                    self.output_bytes += sum(len(c['text'].encode('utf-8')) for c in content)
                else:
                    self.bytes_known = False

    def timing(self):
        """Intervals use observed JSON arrival times, in seconds from turn start."""
        def relative(t):
            return round(t - self.started, 3) if t is not None and self.started is not None else None

        trace = [{'call': i, 'tool': r['tool'], 'start_s': relative(r['start']),
                  'end_s': relative(r['end']), 'outcome': r['outcome'],
                  **({'shape': r['shape']} if 'shape' in r else {}),
                  'duration_s': round(r['end'] - r['start'], 3)
                  if r['start'] is not None and r['end'] is not None else None}
                 for i, r in enumerate(self.trace, 1)]
        missing = set(self.flags.intersection(
            {'missing_tool_start', 'missing_tool_id', 'duplicate_tool_start',
             'timeout', 'incomplete_turn', 'invalid_event', 'turn_error'}))
        if self.started is None or self.completed is None:
            missing.add('missing_turn_boundary')
        if not self.trace:
            missing.add('no_inner_tool')
        if self.open or any(r['start'] is None or r['end'] is None for r in self.trace):
            missing.add('unpaired_inner_tool')
        if self.started is not None and self.completed is not None:
            if self.completed < self.started or any(
                    r['start'] is not None and r['end'] is not None
                    and not self.started <= r['start'] <= r['end'] <= self.completed
                    for r in self.trace):
                missing.add('outside_turn')
        segments = None
        if not missing:
            intervals = sorted(self.intervals)
            first = intervals[0][0]
            last = max(b for _, b in intervals)
            merged = merge_intervals(intervals)
            busy = sum(b - a for a, b in merged)
            segments = {'before_first_s': round(first - self.started, 3),
                        'tool_union_s': round(busy, 3),
                        'between_tools_s': round(last - first - busy, 3),
                        'after_last_s': round(self.completed - last, 3)}
        return {'tools': trace, 'outer': [{'event': k, 'at_s': relative(t)}
                                         for k, t in self.outer_trace],
                'segments': segments, 'segment_missing': sorted(missing)}


def merge_intervals(intervals):
    merged = []
    for a, b in sorted(intervals):
        if merged and a <= merged[-1][1]:
            merged[-1] = (merged[-1][0], max(b, merged[-1][1]))
        else:
            merged.append((a, b))
    return merged


def run_trial(codex, files, model, enabled, root, prompt, expected, timeout, diagnostic_values=None):
    cmd = [codex, 'exec', '--ignore-user-config', '--no-subagents', '--ephemeral', '--json',
           '--skip-git-repo-check', '--approve-for-me', '-m', model,
           '-c', 'project_doc_max_bytes=0', '-c', 'model_reasoning_effort=low']
    if enabled:
        config = 'mcp_servers.files={command=' + json.dumps(files, ensure_ascii=True) + ',args=["--read-only"],required=true}'
        cmd += ['-c', config]
    cmd += ['--', prompt]
    events = Events(diagnostic_values)
    messages = queue.Queue()
    start = time.perf_counter()
    proc = None
    try:
        proc = subprocess.Popen(cmd, cwd=root, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                                text=True, encoding='utf-8', errors='replace')

        def read():
            try:
                for line in proc.stdout:
                    messages.put((time.perf_counter(), line))
            finally:
                messages.put((time.perf_counter(), None))

        threading.Thread(target=read, daemon=True).start()
        deadline = start + timeout
        while True:
            remaining = deadline - time.perf_counter()
            if remaining <= 0:
                raise TimeoutError
            try:
                stamp, line = messages.get(timeout=remaining)
            except queue.Empty:
                raise TimeoutError from None
            if line is None:
                break
            try:
                event = json.loads(line)
                if isinstance(event, dict):
                    events.accept(event, stamp)
            except (ValueError, TypeError, AttributeError):
                events.flags.add('invalid_event')
        proc.wait(timeout=max(0.01, deadline - time.perf_counter()))
        if proc.returncode:
            events.flags.add('process_failure')
    except (TimeoutError, subprocess.TimeoutExpired):
        events.flags.add('timeout')
        if proc:
            proc.kill()
            proc.wait()
    except OSError:
        events.flags.add('launch_failure')
    end = time.perf_counter()
    if events.completed is None or events.started is None:
        events.flags.add('incomplete_turn')
    if events.open:
        events.flags.add('incomplete_tool')
    if not sum(events.counts.values()):
        events.flags.add('no_tool')
    if events.counts['other_mcp'] or (not enabled and events.counts['files']):
        events.flags.add('unexpected_mcp')
    correct = events.answer is not None and events.answer.strip() == expected
    if not correct:
        events.flags.add('wrong_answer')
    path = '+'.join(k for k, n in events.counts.items() if n) or 'none'
    if events.flags.intersection({'timeout', 'launch_failure', 'process_failure', 'turn_error',
                                  'incomplete_turn', 'incomplete_tool', 'missing_tool_start',
                                  'missing_tool_id', 'missing_tool_result', 'invalid_event',
                                  'duplicate_tool_start'}):
        path = 'unconfirmed'
    elapsed = lambda t, origin: round(t - origin, 3) if t is not None and origin is not None else None
    timing = events.timing()
    result = {'correct': correct, 'flags': sorted(events.flags), 'path': path, 'calls': events.counts,
            'tool_wait_s': timing['segments']['tool_union_s'] if timing['segments'] else None,
            'timing': timing, 'start_to_completed_s': elapsed(events.completed, start),
            'turn_s': elapsed(events.completed, events.started), 'first_tool_s': elapsed(events.first, start),
            'turn_to_first_outer_tool_s': elapsed(events.outer_first, events.started),
            'tool_output_utf8_bytes': events.output_bytes if events.trace and events.bytes_known and not events.open and 'missing_tool_start' not in events.flags else None,
            'exit_s': elapsed(end, start), 'usage': events.usage}
    if diagnostic_values is not None:
        result['diagnostic'] = events.diagnostic(expected)
    return result


def version(executable, expected_name=None):
    try:
        result = subprocess.run([executable, '--version'], stdin=subprocess.DEVNULL,
                                stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, timeout=10,
                                encoding='utf-8', errors='replace', check=False)
        if expected_name:
            match = re.fullmatch(re.escape(expected_name) + r' (\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?)',
                                 result.stdout.strip())
            return match.group(1) if result.returncode == 0 and match else None
        match = re.search(r'(?<![\w.])\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?(?![\w.])', result.stdout)
        return match.group() if result.returncode == 0 and match else None
    except (OSError, subprocess.TimeoutExpired):
        return None


def file_identity(path):
    release = version(str(path), 'codex-files')
    if release is None:
        raise ValueError('executable must report codex-files and a version')
    digest = hashlib.sha256()
    try:
        with open(path, 'rb') as stream:
            for block in iter(lambda: stream.read(1024 * 1024), b''):
                digest.update(block)
    except OSError as exc:
        raise ValueError('cannot hash codex-files executable') from exc
    return {'version': release, 'sha256': digest.hexdigest()}


def validate_files_pair(files, baseline):
    if Path(files).samefile(baseline):
        raise ValueError('files executables must be different files')
    current = file_identity(files)
    previous = file_identity(baseline)
    if current['sha256'] == previous['sha256']:
        raise ValueError('files executables must have different SHA-256 values')
    if current['version'] == previous['version']:
        raise ValueError('files executables must report different versions')
    return {'files': current, 'baseline_files': previous}


def main():
    parser = argparse.ArgumentParser(description='Paired synthetic Codex benchmark. --run consumes model quota.')
    parser.add_argument('--files', required=True, help='Absolute path to codex-files executable')
    parser.add_argument('--baseline-files', help='Use this older codex-files executable as baseline instead of native tools')
    parser.add_argument('--suite', choices=('default', 'search'), default='default')
    parser.add_argument('--codex', default='codex')
    parser.add_argument('--model', default='gpt-6-luna')
    parser.add_argument('--pairs', type=int, default=2)
    parser.add_argument('--seed', type=int, default=20261219)
    parser.add_argument('--temp-parent', default=None)
    parser.add_argument('--timeout', type=float, default=180)
    parser.add_argument('--run', action='store_true', help='Actually call the model and consume quota')
    args = parser.parse_args()
    if not args.run:
        parser.error('模型调用会消耗额度，确认后使用 --run')
    if args.pairs < 1 or args.timeout <= 0:
        parser.error('--pairs and --timeout must be positive')
    if args.suite == 'search' and not args.baseline_files:
        parser.error('--suite search requires --baseline-files')
    if args.suite == 'default' and args.baseline_files:
        parser.error('--baseline-files is supported only with --suite search')
    files = str(Path(args.files).resolve())
    if not Path(files).is_file():
        parser.error('--files must name an existing executable')
    baseline = str(Path(args.baseline_files).resolve()) if args.baseline_files else None
    if baseline and not Path(baseline).is_file():
        parser.error('--baseline-files must name an existing executable')
    identities = None
    if baseline:
        try:
            identities = validate_files_pair(files, baseline)
        except (ValueError, OSError) as exc:
            parser.error(str(exc))
    versions = {'codex': version(args.codex),
                'files': identities['files']['version'] if identities else version(files)}
    if baseline:
        versions['baseline_files'] = identities['baseline_files']['version']
    results = []
    tasks = ('documents', 'manifest', 'logs') if args.suite == 'default' else ('search_calls', 'search_path', 'search_absent')
    for task_index, task in enumerate(tasks):
        for pair in range(args.pairs):
            seed = args.seed + task_index * 100000 + pair
            for enabled in ((False, True) if pair % 2 == 0 else (True, False)):
                mode = 'files' if enabled else ('baseline_files' if baseline else 'native')
                print(f'{task} pair {pair + 1} {mode}', file=sys.stderr, flush=True)
                with tempfile.TemporaryDirectory(dir=args.temp_parent) as temp:
                    root = Path(temp).resolve()
                    prompt, expected = sample(root, task, seed)
                    options = {}
                    if args.suite == 'search':
                        options['diagnostic_values'] = [v for v in expected.split(',') if v != 'MISSING']
                    result = run_trial(args.codex, files if enabled else baseline or files, args.model,
                                       enabled or bool(baseline), root, prompt, expected, args.timeout, **options)
                results.append(dict(task=task, pair=pair + 1, seed=seed, mode=mode, **result))
                print(f"  {result['exit_s']}s {','.join(result['flags']) or 'ok'}", file=sys.stderr, flush=True)
    report = {'model': args.model, 'versions': versions, 'results': results}
    if identities is not None:
        report['file_identities'] = identities
    print(json.dumps(report, ensure_ascii=False, indent=2))


if __name__ == '__main__':
    main()

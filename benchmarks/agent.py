"""Run paired Codex trials on synthetic files. See --help; --run uses model quota."""
import argparse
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
        (root / name).write_text('\n'.join(lines) + '\n', encoding='utf-8')

    if task == 'documents':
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


def union_seconds(intervals):
    end = None
    total = 0.0
    for a, b in sorted(intervals):
        if end is None or a > end:
            total += b - a
        elif b > end:
            total += b - end
        end = b if end is None else max(end, b)
    return round(total, 3)


class Events:
    def __init__(self):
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
        if kind not in ('item.started', 'item.completed'):
            return
        item = event.get('item') or {}
        typ = item.get('type')
        if typ in ('tool_call', 'command_execution', 'mcp_tool_call') and self.outer_first is None:
            self.outer_first = now
        if typ == 'agent_message' and kind == 'item.completed' and item.get('phase') == 'final_answer':
            self.answer = item.get('text', '')
        if typ == 'command_execution':
            category = 'shell'
        elif typ == 'mcp_tool_call':
            category = 'files' if item.get('server') == 'files' else 'other_mcp'
        else:
            return  # tool_call can wrap the inner call and must not be counted twice
        key = (category, item.get('id'))
        if self.first is None:
            self.first = now
        if kind == 'item.started':
            if key not in self.open:
                self.open[key] = now
                self.counts[category] += 1
        else:
            if key in self.open:
                self.intervals.append((self.open.pop(key), now))
            else:
                self.counts[category] += 1
                self.flags.add('missing_tool_start')
            result = item.get('result')
            if item.get('status') in ('failed', 'cancelled', 'declined', 'denied') or item.get('exit_code') not in (None, 0) or item.get('error') or (isinstance(result, dict) and result.get('isError')):
                self.flags.add('tool_failure')
            if category == 'shell':
                output = item.get('aggregated_output')
                if isinstance(output, str):
                    self.output_bytes += len(output.encode('utf-8'))
                else:
                    self.bytes_known = False
            else:
                content = result.get('content') if isinstance(result, dict) else None
                if isinstance(content, list) and all(isinstance(c, dict) and c.get('type') == 'text' and isinstance(c.get('text'), str) for c in content):
                    self.output_bytes += sum(len(c['text'].encode('utf-8')) for c in content)
                else:
                    self.bytes_known = False


def run_trial(codex, files, model, enabled, root, prompt, expected, timeout):
    cmd = [codex, 'exec', '--ignore-user-config', '--no-subagents', '--ephemeral', '--json',
           '--skip-git-repo-check', '--approve-for-me', '-m', model,
           '-c', 'project_doc_max_bytes=0', '-c', 'model_reasoning_effort=low']
    if enabled:
        config = 'mcp_servers.files={command=' + json.dumps(files, ensure_ascii=True) + ',args=["--read-only"]}'
        cmd += ['-c', config]
    cmd += ['--', prompt]
    events = Events()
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
    elapsed = lambda t, origin: round(t - origin, 3) if t is not None and origin is not None else None
    return {'correct': correct, 'flags': sorted(events.flags), 'path': path, 'calls': events.counts,
            'tool_wait_s': union_seconds(events.intervals), 'start_to_completed_s': elapsed(events.completed, start),
            'turn_s': elapsed(events.completed, events.started), 'first_tool_s': elapsed(events.first, start),
            'turn_to_first_outer_tool_s': elapsed(events.outer_first, events.started),
            'tool_output_utf8_bytes': events.output_bytes if events.bytes_known and not events.open and 'missing_tool_start' not in events.flags else None,
            'exit_s': elapsed(end, start), 'usage': events.usage}


def version(executable):
    try:
        result = subprocess.run([executable, '--version'], stdin=subprocess.DEVNULL,
                                stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, timeout=10,
                                encoding='utf-8', errors='replace', check=False)
        match = re.search(r'(?<![\w.])\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?(?![\w.])', result.stdout)
        return match.group() if result.returncode == 0 and match else None
    except (OSError, subprocess.TimeoutExpired):
        return None


def main():
    parser = argparse.ArgumentParser(description='Paired synthetic Codex benchmark. --run consumes model quota.')
    parser.add_argument('--files', required=True, help='Absolute path to codex-files executable')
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
    files = str(Path(args.files).resolve())
    if not Path(files).is_file():
        parser.error('--files must name an existing executable')
    versions = {'codex': version(args.codex), 'files': version(files)}
    results = []
    for task_index, task in enumerate(('documents', 'manifest', 'logs')):
        for pair in range(args.pairs):
            seed = args.seed + task_index * 100000 + pair
            for enabled in ((False, True) if pair % 2 == 0 else (True, False)):
                mode = 'files' if enabled else 'native'
                print(f'{task} pair {pair + 1} {mode}', file=sys.stderr, flush=True)
                with tempfile.TemporaryDirectory(dir=args.temp_parent) as temp:
                    root = Path(temp).resolve()
                    prompt, expected = sample(root, task, seed)
                    result = run_trial(args.codex, files, args.model, enabled, root, prompt, expected, args.timeout)
                results.append(dict(task=task, pair=pair + 1, seed=seed, mode=mode, **result))
                print(f"  {result['exit_s']}s {','.join(result['flags']) or 'ok'}", file=sys.stderr, flush=True)
    print(json.dumps({'model': args.model, 'versions': versions, 'results': results}, ensure_ascii=False, indent=2))


if __name__ == '__main__':
    main()

import ast
import contextlib
import io
import json
from pathlib import Path
import re
import subprocess
import tempfile
import unittest
from unittest.mock import Mock, patch

from agent import Events, file_identity, files_shape, main, merge_intervals, run_trial, sample, validate_files_pair, version


class EventTests(unittest.TestCase):
    def setUp(self):
        self.events = Events()
        self.events.accept({'type': 'turn.started'}, 10)

    def item(self, phase, typ, ident, at, **fields):
        self.events.accept({'type': 'item.' + phase,
                            'item': dict(type=typ, id=ident, **fields)}, at)

    def finish(self):
        self.events.accept({'type': 'turn.completed'}, 30)

    def test_overlap_and_gaps(self):
        self.item('started', 'tool_call', 'outer', 11)
        self.item('started', 'command_execution', 'a', 12)
        self.item('started', 'mcp_tool_call', 'b', 14, server='files')
        self.item('completed', 'command_execution', 'a', 17, exit_code=0, aggregated_output='secret')
        self.item('completed', 'mcp_tool_call', 'b', 19, server='files', result={'content': []})
        self.item('completed', 'tool_call', 'outer', 19)
        self.item('started', 'command_execution', 'c', 23)
        self.item('completed', 'command_execution', 'c', 25, exit_code=0, aggregated_output='')
        self.finish()
        timing = self.events.timing()
        self.assertEqual(timing['segments'], dict(before_first_s=2, tool_union_s=9,
                                                 between_tools_s=4, after_last_s=5))
        self.assertEqual([r['duration_s'] for r in timing['tools']], [5, 5, 2])
        self.assertEqual(len(timing['outer']), 2)
        self.assertNotIn('secret', json.dumps(timing))
        self.assertEqual(merge_intervals([(2, 7), (4, 9), (13, 15)]), [(2, 9), (13, 15)])

    def test_missing_receipt(self):
        self.item('started', 'command_execution', 'a', 12)
        self.finish()
        self.assertIsNone(self.events.timing()['segments'])
        self.assertIsNone(self.events.timing()['tools'][0]['duration_s'])
        self.assertIn('unpaired_inner_tool', self.events.timing()['segment_missing'])

    def test_outside_turn(self):
        self.item('started', 'command_execution', 'a', 9)
        self.item('completed', 'command_execution', 'a', 12, exit_code=0, aggregated_output='')
        self.finish()
        self.assertIsNone(self.events.timing()['segments'])
        self.assertIn('outside_turn', self.events.timing()['segment_missing'])

    def test_missing_start_and_result(self):
        self.item('completed', 'mcp_tool_call', 'a', 14, server='files')
        self.finish()
        self.assertIn('missing_tool_start', self.events.flags)
        self.assertIn('missing_tool_result', self.events.flags)
        self.assertIsNone(self.events.timing()['segments'])

    def test_no_tool_and_timeout(self):
        self.finish()
        self.assertIsNone(self.events.timing()['segments'])
        self.item('started', 'command_execution', 'a', 12)
        self.item('completed', 'command_execution', 'a', 13, exit_code=0, aggregated_output='')
        self.events.flags.add('timeout')
        self.assertIsNone(self.events.timing()['segments'])

    def test_denied(self):
        self.item('started', 'command_execution', 'a', 12)
        self.item('completed', 'command_execution', 'a', 14, status='denied')
        self.finish()
        self.assertIn('refusal', self.events.flags)
        self.assertIn('tool_failure', self.events.flags)
        self.assertEqual(self.events.timing()['tools'][0]['outcome'], 'failed')

    def test_trial_without_tool(self):
        lines = [
            {'type': 'turn.started'},
            {'type': 'item.completed', 'item': {
                'type': 'agent_message', 'phase': 'final_answer', 'text': 'answer'}},
            {'type': 'turn.completed'}]
        proc = Mock(stdout=io.StringIO(''.join(json.dumps(x) + '\n' for x in lines)), returncode=0)
        with patch('agent.subprocess.Popen', return_value=proc):
            result = run_trial('codex', 'files', 'model', False, '.', 'prompt', 'answer', 5)
        self.assertTrue(result['correct'])
        self.assertIn('no_tool', result['flags'])
        self.assertIsNone(result['tool_wait_s'])

    def test_trial_timeout(self):
        proc = Mock(stdout=io.StringIO('{"type":"turn.started"}\n'), returncode=None)
        proc.wait.side_effect = [subprocess.TimeoutExpired('codex', 1), 0]
        with patch('agent.subprocess.Popen', return_value=proc):
            result = run_trial('codex', 'files', 'model', False, '.', 'prompt', 'answer', 5)
        proc.kill.assert_called_once()
        self.assertIn('timeout', result['flags'])
        self.assertIn('incomplete_turn', result['flags'])
        self.assertIsNone(result['timing']['segments'])
        self.assertEqual(result['path'], 'unconfirmed')

    def test_required_server(self):
        proc = Mock(stdout=io.StringIO(''), returncode=1)
        with patch('agent.subprocess.Popen', return_value=proc) as launch:
            result = run_trial('codex', 'files', 'model', True, '.', 'prompt', 'answer', 5)
        self.assertTrue(any('required=true' in arg for arg in launch.call_args.args[0]))
        self.assertEqual(result['path'], 'unconfirmed')
        self.assertIn('process_failure', result['flags'])

    def test_diagnostic_receipt_and_answer(self):
        self.events = Events(['abcdef123456'])
        self.events.accept({'type': 'turn.started'}, 10)
        self.item('started', 'command_execution', 'a', 11)
        self.item('completed', 'command_execution', 'a', 13, exit_code=0,
                  aggregated_output='private abcdef123456')
        self.events.accept({'type': 'item.completed', 'item': {
            'type': 'agent_message', 'phase': 'final_answer', 'text': 'Value: abcdef123456'}}, 15)
        self.finish()
        diagnostic = self.events.diagnostic('abcdef123456')
        self.assertEqual(diagnostic['receipts'], [{'status': 'seen', 'call': 1, 'receipt_s': 3}])
        self.assertEqual(diagnostic['answer_status'], 'expected_with_extra')
        self.assertNotIn('abcdef123456', json.dumps(diagnostic))
        self.assertNotIn('private', json.dumps(diagnostic))

    def test_diagnostic_unknown_and_not_seen(self):
        self.events = Events(['abcdef123456'])
        self.events.accept({'type': 'turn.started'}, 10)
        self.item('started', 'mcp_tool_call', 'a', 11, server='files')
        self.item('completed', 'mcp_tool_call', 'a', 13, server='files',
                  result={'content': [{'type': 'text', 'text': 'other'}, {'type': 'image'}]})
        self.finish()
        self.assertEqual(self.events.diagnostic('abcdef123456')['receipts'][0]['status'], 'unknown')
        self.events.output_unknown = False
        self.assertEqual(self.events.diagnostic('abcdef123456')['receipts'][0]['status'], 'not_seen')
        self.events.answer = 'abcdef123456'
        self.assertEqual(self.events.diagnostic('abcdef123456')['answer_status'], 'exact')
        self.events.answer = 'different'
        self.assertEqual(self.events.diagnostic('abcdef123456')['answer_status'], 'different')
        self.events.answer = None
        self.assertEqual(self.events.diagnostic('abcdef123456')['answer_status'], 'no_answer')

    def test_diagnostic_incomplete_is_unknown(self):
        self.events = Events(['abcdef123456'])
        self.events.accept({'type': 'turn.started'}, 10)
        self.item('started', 'command_execution', 'a', 12)
        self.events.flags.add('timeout')
        self.assertEqual(self.events.diagnostic('abcdef123456')['receipts'][0]['status'], 'unknown')

    def test_files_shapes_are_bounded(self):
        shape = files_shape({'tool': 'grep', 'arguments': {
            'paths': ['private/path', 'private/other'], 'pattern': ['secret', 'other'],
            'context': [0, 3], 'definitions': True, 'then_read': 3}})
        self.assertEqual(shape, dict(operation='grep', multi_terms='yes', multi_paths='yes',
                                     definitions='yes', context='asymmetric', then_read='yes'))
        self.assertNotIn('secret', json.dumps(shape))
        self.assertNotIn('private', json.dumps(shape))
        self.assertEqual(files_shape({'tool': 'private', 'arguments': {}})['operation'], 'unknown')
        self.assertEqual(files_shape({'tool': 'read', 'arguments': 'invalid'})['array'], 'unknown')
        self.assertEqual(files_shape({'tool': 'find', 'arguments': '{"fuzzy":"partial","then_read":2}'}),
                         dict(operation='find', array='no', fuzzy='yes', then_read='yes'))
        self.assertEqual(files_shape({'tool': 'find', 'arguments': {'fuzzy': True}})['fuzzy'], 'unknown')
        self.assertEqual(files_shape({'tool': 'grep', 'arguments': {'pattern': 'one', 'context': 3}})['context'],
                         'symmetric')
        self.assertEqual(files_shape({'tool': 'grep', 'arguments': {'context': {'before': 2}}})['context'],
                         'unknown')
        self.assertEqual(files_shape({'tool': 'grep', 'arguments': {}})['definitions'], 'no')
        self.assertEqual(files_shape({'tool': 'grep'})['definitions'], 'unknown')

    def test_files_trace_does_not_keep_arguments(self):
        self.item('started', 'mcp_tool_call', 'a', 12, server='files', tool='read',
                  arguments={'files': ['secret/path']})
        self.item('completed', 'mcp_tool_call', 'a', 15, server='files', result={'content': []})
        self.finish()
        trace = self.events.timing()
        self.assertEqual(trace['tools'][0]['shape']['operation'], 'read')
        self.assertNotIn('secret', json.dumps(trace))


class SampleTests(unittest.TestCase):
    def test_search_samples(self):
        missing_positions = set()
        for seed in range(10):
            for task in ('search_calls', 'search_path', 'search_absent'):
                with self.subTest(seed=seed, task=task), tempfile.TemporaryDirectory() as temp:
                    root = Path(temp)
                    prompt, answer = sample(root, task, seed)
                    self.assertNotIn('tool', prompt)
                    if task == 'search_calls':
                        target = re.search(r'handle_[0-9a-f]{12}', prompt).group()
                        declarations = []
                        for path in root.rglob('*.py'):
                            tree = ast.parse(path.read_text(encoding='utf-8'))
                            declarations.extend(n for n in ast.walk(tree)
                                                if isinstance(n, ast.FunctionDef) and n.name == target)
                        self.assertEqual(len(declarations), 1)
                        self.assertEqual(ast.literal_eval(declarations[0].body[0].value), answer)
                    elif task == 'search_path':
                        found = [p.read_text(encoding='utf-8').splitlines()
                                 for p in root.rglob('*settlement_*.txt')
                                 if 'status=settled' in p.read_text(encoding='utf-8')]
                        self.assertEqual(found, [['status=settled', 'value=' + answer]])
                    else:
                        symbols = re.findall(r'handle_[0-9a-f]{12}', prompt)
                        tree = ast.parse((root / 'src/handlers.py').read_text(encoding='utf-8'))
                        declarations = {n.name: ast.literal_eval(n.body[0].value)
                                        for n in tree.body if isinstance(n, ast.FunctionDef)}
                        expected = [declarations.get(s, 'MISSING') for s in symbols]
                        self.assertEqual(expected.count('MISSING'), 1)
                        missing_positions.add(expected.index('MISSING'))
                        self.assertEqual(','.join(expected), answer)
                        self.assertEqual(expected.index('MISSING'), seed % 2)
        self.assertEqual(missing_positions, {0, 1})


class IdentityTests(unittest.TestCase):
    def test_suite_combinations(self):
        for extra, message in ((['--suite', 'search'], 'requires --baseline-files'),
                               (['--baseline-files', 'old'], 'only with --suite search')):
            with patch('sys.argv', ['agent', '--files', 'new', '--run', *extra]):
                with contextlib.redirect_stderr(io.StringIO()) as stderr, self.assertRaises(SystemExit):
                    main()
                self.assertIn(message, stderr.getvalue())

    def test_version_name(self):
        with patch('agent.subprocess.run', return_value=Mock(stdout='codex-files 1.2.3\n', returncode=0)):
            self.assertEqual(version('file', 'codex-files'), '1.2.3')
            self.assertIsNone(version('file', 'codex'))
        with patch('agent.subprocess.run', return_value=Mock(stdout='codex-files extra 1.2.3', returncode=0)):
            self.assertIsNone(version('file', 'codex-files'))

    def test_file_pair(self):
        with tempfile.TemporaryDirectory() as temp:
            a, b = Path(temp) / 'a', Path(temp) / 'b'
            a.write_bytes(b'first')
            b.write_bytes(b'second')
            with patch('agent.version', side_effect=['2.0.0', '1.0.0']):
                identities = validate_files_pair(a, b)
            self.assertEqual(identities['files']['version'], '2.0.0')
            self.assertEqual(len(identities['files']['sha256']), 64)
            with self.assertRaises(ValueError):
                validate_files_pair(a, a)
            with patch('agent.version', return_value='1.0.0'), self.assertRaises(ValueError):
                validate_files_pair(a, b)
            b.write_bytes(b'first')
            with patch('agent.version', side_effect=['2.0.0', '1.0.0']), self.assertRaises(ValueError):
                validate_files_pair(a, b)
            with patch('agent.version', return_value=None), self.assertRaises(ValueError):
                file_identity(a)


if __name__ == '__main__':
    unittest.main()

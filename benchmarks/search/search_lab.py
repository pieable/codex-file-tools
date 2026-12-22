"""Shared isolation and public benchmark loading for synthetic search experiments."""
from contextlib import contextmanager
import hashlib
import os
from pathlib import Path
import subprocess
import sys

sys.dont_write_bytecode = True


def binary_identity(path):
    path = Path(path).resolve(strict=True)
    digest = hashlib.sha256()
    with path.open('rb') as source:
        for chunk in iter(lambda: source.read(1024 * 1024), b''):
            digest.update(chunk)
    result = subprocess.run([str(path), '--version'], check=True, capture_output=True,
                            text=True, encoding='utf-8', errors='replace', timeout=20)
    lines = (result.stdout or result.stderr).splitlines()
    if not lines or not lines[0].strip():
        raise RuntimeError('Binary version unavailable')
    return {'version': lines[0].strip(), 'sha256': digest.hexdigest()}


def load_benchmark(directory):
    directory = str(Path(directory).resolve(strict=True))
    sys.path.insert(0, directory)
    import benchmark
    if Path(benchmark.__file__).resolve().parent != Path(directory):
        raise RuntimeError('Unexpected benchmark module')
    return benchmark


@contextmanager
def isolated_environment(base):
    original = dict(os.environ)
    keep = ('SYSTEMROOT', 'WINDIR', 'COMSPEC', 'PATH', 'PATHEXT',
            'NUMBER_OF_PROCESSORS', 'PROCESSOR_ARCHITECTURE')
    env = {k: v for k, v in original.items() if k.upper() in keep}
    for name in ('home', 'local', 'cache', 'state', 'config', 'logs', 'tmp'):
        (base / name).mkdir(parents=True, exist_ok=True)
    empty = base / 'empty.gitconfig'
    empty.write_text('', encoding='utf-8')
    env.update(HOME=str(base / 'home'), USERPROFILE=str(base / 'home'),
               LOCALAPPDATA=str(base / 'local'), APPDATA=str(base / 'config'),
               XDG_CACHE_HOME=str(base / 'cache'), XDG_STATE_HOME=str(base / 'state'),
               XDG_CONFIG_HOME=str(base / 'config'), TEMP=str(base / 'tmp'), TMP=str(base / 'tmp'),
               GIT_CONFIG_NOSYSTEM='1', GIT_CONFIG_GLOBAL=str(empty), GIT_CONFIG_SYSTEM=str(empty),
               GIT_TERMINAL_PROMPT='0')
    os.environ.clear()
    os.environ.update(env)
    try:
        yield env
    finally:
        os.environ.clear()
        os.environ.update(original)


def init_repo(root):
    # Only call for a directory created by this experiment.
    root.mkdir(exist_ok=True)
    subprocess.run(['git', 'init', '-q', str(root)], check=True)
    if not (root / '.git').is_dir():
        raise RuntimeError('Synthetic Git directory missing')
    top = subprocess.check_output(['git', 'rev-parse', '--show-toplevel'], cwd=root, text=True).strip()
    if Path(top).resolve() != root.resolve():
        raise RuntimeError('Git root differs from synthetic repository')


def close_checked(client):
    client.close()
    if client.proc.returncode != 0:
        raise RuntimeError(f'Server exit failed: {client.proc.returncode}')

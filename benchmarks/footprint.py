"""Measure one read-only Codex Files process at two points on Windows."""
import argparse
import ctypes
from ctypes import wintypes
import json
import os
from pathlib import Path
import platform
import subprocess
import sys
import tempfile
import time

from benchmark import Client, VERSION, fixtures, run_task


class MemoryCounters(ctypes.Structure):
    _fields_ = [("cb", wintypes.DWORD), ("PageFaultCount", wintypes.DWORD)] + [
        (name, ctypes.c_size_t) for name in (
            "PeakWorkingSetSize", "WorkingSetSize", "QuotaPeakPagedPoolUsage",
            "QuotaPagedPoolUsage", "QuotaPeakNonPagedPoolUsage", "QuotaNonPagedPoolUsage",
            "PagefileUsage", "PeakPagefileUsage", "PrivateUsage")]


def snapshot(process):
    """Read counters for the handle owned by this subprocess only."""
    psapi = ctypes.WinDLL("psapi", use_last_error=True)
    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    psapi.GetProcessMemoryInfo.argtypes = [wintypes.HANDLE, ctypes.POINTER(MemoryCounters), wintypes.DWORD]
    psapi.GetProcessMemoryInfo.restype = wintypes.BOOL
    kernel.GetProcessTimes.argtypes = [wintypes.HANDLE] + [ctypes.POINTER(wintypes.FILETIME)] * 4
    kernel.GetProcessTimes.restype = wintypes.BOOL
    handle = wintypes.HANDLE(int(process._handle))
    memory = MemoryCounters()
    memory.cb = ctypes.sizeof(memory)
    if not psapi.GetProcessMemoryInfo(handle, ctypes.byref(memory), memory.cb):
        raise ctypes.WinError(ctypes.get_last_error())
    times = [wintypes.FILETIME() for _ in range(4)]
    if not kernel.GetProcessTimes(handle, *(ctypes.byref(t) for t in times)):
        raise ctypes.WinError(ctypes.get_last_error())
    def seconds(t):
        return ((t.dwHighDateTime << 32) | t.dwLowDateTime) / 10_000_000
    return {"private_bytes": memory.PrivateUsage, "working_set_bytes": memory.WorkingSetSize,
            "cpu_user_seconds": seconds(times[3]), "cpu_kernel_seconds": seconds(times[2])}


def sample(exe, root, data):
    client = Client([str(exe), "--read-only"], 30, cwd=root)
    try:
        initialized = snapshot(client.proc)
        for task in ("documents", "ranges", "search", "projection", "follow_index"):
            run_task(client, "codex", task, *data)
        after_work = snapshot(client.proc)
        start = time.perf_counter()
        client.proc.stdin.close()
        try:
            code = client.proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            raise RuntimeError("Process did not exit after stdin closed") from None
        elapsed = time.perf_counter() - start
        if code != 0:
            raise RuntimeError("Process exited with a nonzero status")
        return {"initialized": initialized, "after_five_workflows": after_work,
                "stdin_close_to_exit_seconds": elapsed, "exit_code": code}
    finally:
        client.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path, help="Codex Files executable")
    parser.add_argument("--rounds", type=int, default=3)
    args = parser.parse_args()
    if os.name != "nt" or args.rounds < 1:
        parser.error("Windows and a positive round count are required")
    exe = args.exe.resolve(strict=True)
    version_output = subprocess.check_output([str(exe), "--version"], timeout=15, stderr=subprocess.DEVNULL).decode(errors="replace")
    match = VERSION.search(version_output)
    if not match:
        raise RuntimeError("Executable version could not be determined")
    with tempfile.TemporaryDirectory(prefix="files-footprint-") as directory:
        root = Path(directory).resolve()
        data = fixtures(root)
        samples = [sample(exe, root, data) for _ in range(args.rounds)]
    print(json.dumps({"schema": 1, "version": match.group(), "platform": platform.system(),
                      "executable_bytes": exe.stat().st_size, "rounds": args.rounds,
                      "samples": samples, "notes": {
                          "scope": "One fresh server process per round; no child processes or client included.",
                          "memory": "Windows PrivateUsage is private committed bytes; WorkingSetSize is resident working set, including shared pages.",
                          "cpu": "Cumulative process user and kernel CPU seconds since creation at each snapshot.",
                          "work": "Five validated synthetic workflows in one session; snapshots are point-in-time, not peaks.",
                          "exit": "Elapsed wall time from closing stdin to observed successful process exit; timeout fails the run."
                      }}, indent=2))


if __name__ == "__main__":
    try:
        main()
    except Exception as exc:
        print(f"Footprint failed ({type(exc).__name__}); no report produced.", file=sys.stderr)
        sys.exit(1)

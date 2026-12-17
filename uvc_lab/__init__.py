"""Launch the installed UVC Lab Windows application."""
from importlib.metadata import version
from pathlib import Path
import subprocess
import sys


def main() -> int:
    args = sys.argv[1:]
    if args == ["--version"]:
        print(f"UVC Lab {version('uvc-lab')}")
        return 0
    if args == ["--help"] or args == ["-h"]:
        print(f"UVC Lab {version('uvc-lab')} (Windows x64)")
        print("Usage: uvc-lab [--demo] [--preset PATH]")
        print("       uvc-lab --ui-snapshot NEW_FILE.png [--ui-narrow]")
        return 0

    binary = Path(__file__).with_name("uvc-lab.exe")
    if not binary.is_file():
        print("The UVC Lab executable is missing; reinstall the Windows wheel.", file=sys.stderr)
        return 1
    return subprocess.run([str(binary), *args], check=False).returncode

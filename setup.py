"""Build and install the native UVC Lab launcher on Windows x64."""
from __future__ import annotations

import os
import platform
from pathlib import Path
import shutil
import subprocess
import sys
import tomllib

from setuptools import Distribution, setup
from setuptools.command.build_py import build_py
from wheel.bdist_wheel import bdist_wheel

ROOT = Path(__file__).resolve().parent
MANIFEST = ROOT / "Cargo.toml"
CARGO = tomllib.loads(MANIFEST.read_text(encoding="utf-8"))
VERSION = CARGO["package"]["version"]
BIN = next(item["name"] for item in CARGO["bin"] if item["path"] == "src/main.rs")
TARGET = "x86_64-pc-windows-msvc"
PLATFORM = "win_amd64"


class NativeDistribution(Distribution):
    def has_ext_modules(self):
        # Mark platform-specific even though the binary is not a Python extension.
        return True


class NativeWheel(bdist_wheel):
    def get_tag(self):
        return "py3", "none", PLATFORM


class BuildNative(build_py):
    def run(self):
        if sys.platform != "win32" or sys.maxsize <= 2**32 or platform.machine().lower() not in {"amd64", "x86_64"}:
            raise RuntimeError("UVC Lab builds only on Windows x64.")
        cargo = shutil.which("cargo")
        if cargo is None:
            raise RuntimeError("Install Rust and the Microsoft C++ Build Tools before building UVC Lab.")

        env = os.environ.copy()
        target_dir = Path(env.get("CARGO_TARGET_DIR", str(ROOT / "target")))
        if not target_dir.is_absolute():
            target_dir = ROOT / target_dir
        # Static CRT keeps the installed application independent of a VC++ runtime installer.
        if "CARGO_ENCODED_RUSTFLAGS" in env:
            # Cargo uses ASCII unit separators for encoded arguments.
            flags = env["CARGO_ENCODED_RUSTFLAGS"]
            env["CARGO_ENCODED_RUSTFLAGS"] = "\x1f".join(
                filter(None, (flags, "-C", "target-feature=+crt-static"))
            )
        else:
            env["RUSTFLAGS"] = (env.get("RUSTFLAGS", "") + " -C target-feature=+crt-static").strip()
        command = [
            cargo, "build", "--release", "--locked", "--target", TARGET,
            "--target-dir", str(target_dir), "--bin", BIN,
        ]
        subprocess.run(command, cwd=ROOT, env=env, check=True)
        super().run()
        output = Path(self.build_lib) / "uvc_lab" / "uvc-lab.exe"
        output.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(target_dir / TARGET / "release" / (BIN + ".exe"), output)

    def get_outputs(self, include_bytecode=True):
        return [
            *super().get_outputs(include_bytecode),
            str(Path(self.build_lib) / "uvc_lab" / "uvc-lab.exe"),
        ]


setup(
    name="uvc-lab",
    version=VERSION,
    description="A Windows x64 camera workbench for UVC experiments",
    license=CARGO["package"].get("license", "AGPL-3.0-only"),
    python_requires=">=3.11",
    packages=["uvc_lab"],
    entry_points={"console_scripts": ["uvc-lab=uvc_lab:main"]},
    project_urls={"Source": "https://github.com/3mini3/uvc-lab"},
    classifiers=["Operating System :: Microsoft :: Windows"],
    license_files=["LICENSE", "LICENSE-*", "NOTICE", "THIRD_PARTY*"],
    distclass=NativeDistribution,
    cmdclass={"build_py": BuildNative, "bdist_wheel": NativeWheel},
    zip_safe=False,
)

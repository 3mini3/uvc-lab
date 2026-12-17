# Install UVC Lab with Python (Windows x64)

The normal Windows installation is the `UVC-Lab-setup.exe` attached to the
[GitHub Release](https://github.com/3mini3/uvc-lab/releases). It does not require Python or Rust.

For a Python-managed installation, install the Windows x64 wheel from the same release
with Python 3.11 or newer. You do not need Rust or Microsoft C++ Build Tools to install a wheel.

```powershell
python -m pip install .\uvc_lab-1.0.0-py3-none-win_amd64.whl
uvc-lab --version
uvc-lab --demo
```

To build and install from a source checkout, install 64-bit Python 3.11+, Rust
(with the `x86_64-pc-windows-msvc` target), and the Microsoft C++ Build Tools
(Desktop development with C++, including the Windows SDK). From the checkout:

```powershell
python -m pip install .
uvc-lab --demo
```

`setup.py` builds the locked Cargo workspace and packages the resulting native
executable. To build a wheel without installing:

```powershell
python -m pip wheel --no-deps -w dist .
```

The legacy command `python setup.py install` is not recommended; pip handles
build isolation and uninstallation. The wheel does not install a camera driver,
models, CUDA, or FFmpeg. Those are not needed for the basic capture interface or
the no-camera `--demo`; optional workflows have their own prerequisites.

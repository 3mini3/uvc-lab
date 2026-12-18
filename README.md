# UVC Lab

A Windows x64 camera workbench for image-processing experiments. Preview a UVC camera, adjust supported driver controls, and keep reusable presets as ordinary files in your workspace.

## Install

- **Windows installer:** download `UVC-Lab-setup.exe` from the [GitHub release](https://github.com/3mini3/uvc-lab/releases/latest). It installs for the current user without administrator access. The installer is unsigned; verify its supplied SHA-256 checksum before opening.
- **Python:** install the Windows x64 wheel from the same release with `python -m pip install <wheel-file>`, then run `uvc-lab`. For a source checkout with Rust and MSVC available, use `python -m pip install .`. See [Python installation](PYTHON_INSTALL.md).
- **Rust:** build on Windows x64 with `cargo build --release --locked`, then run `target\release\uvc-lab.exe`.

No camera is opened on a normal launch. To explore without hardware, choose **Try color bars**, or run `uvc-lab --demo`. The Windows installer does not install drivers, Python, FFmpeg, or models.

## Workflow

1. Choose a camera in the top bar. Click **Connect UVC controls** after the preview appears to edit controls the driver actually supports.
2. Use **+ Folder** to open a workspace. Tree and Files are two views of the same `.uvcpreset` files; presets can also be dragged in or opened directly. Only open trusted presets, since a preset can move a motorized camera.
3. Hold and drag the icon below the preview left for Photo or right for Video, then click to take a picture or start/stop recording. Photos are lossless PNG of the displayed RGB pixels, not sensor RAW.
4. Use the **Workflow** dock to see the negotiated format and transformations. **Stats** reports available USB signalling and processing timings. Application timings do not include sensor or display latency.

Fast preview prefers MJPEG, with driver-dependent fallback. Supported native video: MJPEG packets in Matroska, or NV12/YUY2 frames in raw YUV. The native archive is not re-encoded. The optional FFmpeg MP4 export writes a separate H.264 viewing copy and leaves native files unchanged.

## Capture routines

Manual recordings and routines use your Windows **Videos/uvc-lab** folder by default,
including when Windows has moved Videos elsewhere. A routine writes to its own unique
subfolder. Override it in **Preset camera bindings** if needed; a relative path is
relative to the saved preset (or to the active workspace when unsaved).

1. Click **Routine** next to the status. Use **Steps** to add, move or group actions,
   or edit the same sequence in **YAML**. Supported actions: wait, photo, camera,
   record, and bounded repeat.
2. Expand **Preset camera bindings**. Create a capture preset, bind **A**, **B**, etc. to
   actual devices and choose their native format, size, and frame rate. Use **Info**
   to check which modes the driver exposes. A v2 preset does not guess an alternate
   camera or format. Its optional TOML camera control values are applied and read back
   before a fresh sample is accepted. Original one-camera v1 presets still open.
3. Use **Run** to test a procedure. Save YAML first, then save the `.uvcpreset` beside it
   (or one folder above it). Enable **Run when preset is opened** only if opening the
   file should immediately start capture. Merely starting the app, scanning a folder,
   or reconnecting does not auto-run. Only open presets you trust.
4. **Stop routine** cancels remaining steps and lets outstanding file writes finish.
   Native video duration is measured from the first accepted media timestamp, not from
   device switch or UI click. Frames whose starts fall before the requested endpoint are
   retained; do not assume exact wall time. Format, timestamp, dropped-frame or stalled
   camera faults stop the sequence rather than advance on bad data. While timed capture
   runs, optional MP4 export is separate and is not triggered automatically.

See [example YAML](presets/Examples/two-cameras.example.yaml) and its [preset](presets/Examples/two-cameras.example.uvcpreset)
(be sure to replace the device IDs). Routine photos are PNG, not sensor RAW; NV12 and
YUY2 photo conversion uses the preview's matrix/range policy and nearest chroma sampling.
MJPEG native recordings still save Matroska; NV12/YUY2 still save raw video and metadata.

## Optional object focus

The core preview and recording do not require AI. See [Target focus](TARGET_FOCUS.md) for user-supplied ONNX/YOLOE models, Python setup, and optional NVIDIA CUDA execution. Models, checkpoints, experimental recordings, and local credentials are not part of this repository or installer. Physical lens focus is experimental and only runs on explicit request with compatible hardware.

## Verification and credits

Run `cargo test --release --locked`. To check the real GUI with synthetic color bars, run `uvc-lab --smoke "presets\Demo\Color bars.uvcpreset"`. For packaging, see [Windows build instructions](packaging/windows/README.md).

The DirectShow controls are an independent Rust implementation inspired by [duvc-ctl](https://github.com/allanhanan/duvc-ctl). See [third-party notices](THIRD_PARTY_NOTICES.txt) for the distributed components.

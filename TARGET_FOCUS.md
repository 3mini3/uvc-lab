# Target focus (experimental, offline)

Use the Controls sidebar → Target focus → YOLOE · Text → enter an English object name → Track. Stop before changing the prompt or model. Start video first; switching cameras and restarting video stop the worker. A first start can take several seconds. No server or network is needed. The preview shows only the highest-scoring matching detection (minimum probability 0.20); it may switch between similar objects. The inset magnifies the detected crop, not a digitally zoomed recording. Sharpness is variance of the grayscale Laplacian on the crop, not a calibrated optical focus distance. Display-only: the driver Focus slider, if available, affects the whole lens. No automatic motor commands, crop or overlay are written to the capture path.

A private subprocess runs from the local Sorting-System checkout (default %USERPROFILE%/research/Sorting-System, override UVC_SORTING_ROOT). It uses servers/text_encoder/.venv/Scripts/python.exe with numpy, OpenCV and ONNX Runtime CPU. Text mode also needs the local trusted mobileclip2_b.ts, yoloe-26s-seg.pt and Ultralytics/CLIP in that environment: MobileCLIP2 + RepRTA runs once per Track, not per frame. The app does not install or download weights. Only use trusted models. Frames are shared by Arc with a zero-backlog worker; if the worker is busy, the new frame is skipped without waiting. Inference uses two CPU threads; display boxes expire 850 ms after capture. Native YUV formats use OpenCV's standard 8-bit conversion for detection only.

All detector modes use letterboxed RGB 0–1 float32 [1,3,640,640], pixel coordinates. ONNX… selects the detector:
* YOLOE · Text: apps/annotator/assets/models/yoloe-26s-seg-text.onnx by default. Additional float32 prompt_embeddings [1,K,512], dynamic K or 1,3. Fixed K=3 repeats the same embedding; only slot 0 is read.
* YOLO · Class ID: nonnegative zero-based ID, no text input to the model. Raw [1,4+C,N] center xywh with class probabilities (no separate objectness). Optional 32 mask coefficients with second prototype output; masks are not used.
* XYXY · Class ID: [1,N,6] pixel left, top, right, bottom, probability, class ID. Not a generic classifier or arbitrary tensor decoder.

CPU fixture without camera: cargo test local_cpu_prompt -- --ignored --nocapture

## Optional physical lens focus

Connect controls with a live preview, track a steady, well-lit target, and click Focus lens on target. Not available during recording. This checks up to six driver positions with two fresh samples each, not a hardware ROI autofocus API. On a moved target, timeout, cancel or driver error it requests restoration; unplugging the camera can prevent restoration. On success the best position is held in manual mode. Tracking alone sends no lens commands. No hardware test was performed.

## CUDA detector (optional)

CPU remains the default. Under Target focus choose NVIDIA CUDA and point GPU Python… to a dedicated Windows Python environment. Do not install CPU and GPU ONNX Runtime wheels in the same environment. Keep the existing Sorting-System text encoder environment unchanged: it still runs on CPU once per prompt.

Example setup (run from PowerShell if you choose to install the GPU runtime):
    py -3.11 -m venv "$env:USERPROFILE\develop\uvc-lab-gpu-runtime"
    & "$env:USERPROFILE\develop\uvc-lab-gpu-runtime\Scripts\python.exe" -m pip install "onnxruntime-gpu[cuda,cudnn]" numpy opencv-python-headless

Check the official CUDA Execution Provider requirements for the selected wheel: https://onnxruntime.ai/docs/execution-providers/CUDA-ExecutionProvider.html . Install compatible CUDA/cuDNN DLLs if not bundled/available. `UVC_CUDA_DLL_DIR` can point at a directory of compatible DLLs, and `UVC_GPU_PYTHON` can override the default GPU interpreter. Missing binaries or exhausted VRAM cause an error instead of changing to CPU mode. The app verifies that detector operators actually execute on CUDA on the first frame; ORT may still place auxiliary (e.g. shape) operators on CPU. There is no CUDA run until you select NVIDIA CUDA and press Track. CUDA does not change preview rendering or recording.

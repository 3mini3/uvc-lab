"""Offline, private stdin/stdout transport. Never opens a camera."""
import os, sys, time, json, tempfile, subprocess
from pathlib import Path
os.environ.update(YOLO_OFFLINE="true", YOLO_AUTOINSTALL="false", OMP_NUM_THREADS="1")
wire = sys.stdout.buffer
sys.stdout = sys.stderr

def check(ok, message):
    if not ok:
        raise ValueError(message)

def embed(text):
    check(all(Path(f).is_file() for f in ("mobileclip2_b.ts","yoloe-26s-seg.pt")), "Missing local MobileCLIP2 or YOLOE checkpoint")
    import torch
    torch.set_num_threads(1)
    from ultralytics import YOLOE
    model = YOLOE("yoloe-26s-seg.pt").model.cpu().eval()
    check(model.text_model == "mobileclip2:b", "Incompatible text encoder")
    with torch.no_grad():
        vec = model.get_text_pe([text]).float().cpu().numpy()
    check(vec.shape == (1,1,512) and np.isfinite(vec).all(),"Invalid prompt embedding")
    return vec

def prompt_embedding(text, encoder, provider):
    if provider == "cpu":
        return embed(text)
    # Same local script, but run prompt encoding in the original CPU environment.
    argv = sys.orig_argv
    invocation = ["-c", argv[argv.index("-c") + 1]] if "-c" in argv else [__file__]
    env = dict(os.environ, CUDA_VISIBLE_DEVICES="-1")
    r = subprocess.run([encoder, "-I", *invocation, "--embed", text],
                       cwd=Path(encoder).parent.parent.parent, env=env,
                       stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=90)
    check(r.returncode==0 and len(r.stdout)==2048, "Local CPU text encoder failed")
    return np.frombuffer(r.stdout, dtype=np.float32).reshape(1,1,512)

def setup(path, text, mode, provider, encoder, temp):
    opt = ort.SessionOptions()
    opt.intra_op_num_threads = 2
    opt.inter_op_num_threads = 1
    opt.add_session_config_entry("session.intra_op.allow_spinning","0")
    ep = "CUDAExecutionProvider" if provider == "cuda" else "CPUExecutionProvider"
    check(ep in ort.get_available_providers(), f"{ep} unavailable; install a CUDA-enabled ONNX Runtime in the separate GPU environment")
    if provider == "cuda":
        dll = os.environ.get("UVC_CUDA_DLL_DIR")
        ort.preload_dlls(directory=dll or None)
        opt.enable_profiling = True
        opt.profile_file_prefix = str(Path(temp) / "provider")
    s = ort.InferenceSession(path, opt, providers=[ep])
    s.disable_fallback() # No whole-session fallback on execution errors.
    check(s.get_providers()[0] == ep, f"{ep} failed to start; check CUDA/cuDNN DLL versions and free VRAM")
    verified = provider == "cpu"
    inputs = s.get_inputs()
    img = next((v for v in inputs if len(v.shape)==4),None)
    check(img is not None and img.type=="tensor(float)" and all(not isinstance(a,int) or a==b for a,b in zip(img.shape,[1,3,640,640])), "Expected float32 NCHW 640x640 RGB")
    args = {}
    labels = None
    if mode=="yoloe":
        p = next((v for v in inputs if v.name=="prompt_embeddings"),None)
        check(len(inputs)==2 and p is not None and p.type=="tensor(float)" and len(p.shape)==3 and p.shape[0]==1 and p.shape[2]==512,"Expected YOLOE prompt_embeddings [1,K,512]")
        k = p.shape[1] if isinstance(p.shape[1],int) else 1
        check(k in (1,3),"Only dynamic K, K=1 or K=3 supported")
        args[p.name] = np.repeat(prompt_embedding(text,encoder,provider),k,axis=1)
        labels = k
        cls = 0
    else:
        check(len(inputs)==1,"Choose YOLOE for prompted models")
        cls=int(text)
        check(cls>=0,"Use a nonnegative class ID")
    outputs=s.get_outputs()
    masks=0
    if len(outputs)==2 and len(outputs[1].shape)==4 and outputs[1].shape[1]==32:
        masks=32
    check(len(outputs)==1 or masks,"Unsupported extra outputs")
    def infer(rgb):
        nonlocal verified
        h,w=rgb.shape[:2]
        ratio=640/max(h,w)
        rw,rh=max(1,round(w*ratio)),max(1,round(h*ratio))
        x,y=(640-rw)//2,(640-rh)//2
        padded=np.full((640,640,3),114,dtype=np.uint8)
        padded[y:y+rh,x:x+rw]=cv2.resize(rgb,(rw,rh))
        args[img.name]=np.ascontiguousarray(padded.transpose(2,0,1)[None],dtype=np.float32)/255
        out=s.run([outputs[0].name],args)[0]
        if not verified:
            with open(s.end_profiling(), encoding="utf-8") as f:
                events=json.load(f)
            check(any(e.get("cat")=="Node" and e.get("args",{}).get("provider")==ep for e in events), "CUDA selected but no detector operators ran on CUDA")
            verified=True
        check(out.ndim==3 and out.shape[0]==1, "Expected [1,C,N] or [1,N,6]")
        if mode=="xyxy":
            check(out.shape[2]==6 and not masks,"Expected [1,N,6] pixel xyxy, score, class")
            rows=out[0]
            rows=rows[rows[:,5]==cls,:5]
        else:
            nc=out.shape[1]-4-masks
            check(0<nc<=1024 and cls<nc and out.shape[2]>6 and (labels is None or labels==nc),"Invalid [1,4+classes(+32),N] layout or class ID")
            cx,cy,bw,bh=out[0,:4]
            rows=np.stack((cx-bw/2,cy-bh/2,cx+bw/2,cy+bh/2,out[0,4+cls]),axis=1)
        if not len(rows):return None
        check(np.isfinite(rows).all() and rows[:,4].min()>=0 and rows[:,4].max()<=1,"Expected finite boxes and probabilities")
        valid=rows[rows[:,4]>=0.2]
        if not len(valid):return None
        valid[:,[0,2]]=np.clip((valid[:,[0,2]]-x)/rw,0,1)
        valid[:,[1,3]]=np.clip((valid[:,[1,3]]-y)/rh,0,1)
        valid=valid[(valid[:,2]>valid[:,0])&(valid[:,3]>valid[:,1])]
        if not len(valid):return None
        return valid[valid[:,4].argmax()]
    return infer

def serve(temp):
    infer=setup(*sys.argv[1:6], temp)
    wire.write(b"READY\n"); wire.flush()
    r=sys.stdin.buffer
    while line:=r.readline():
        w,h,fmt=map(int,line.split())
        count=w*h*[3,4,1.5,2][fmt]
        a=np.frombuffer(r.read(int(count)),np.uint8)
        check(a.size==count,"Truncated frame")
        t=time.monotonic()
        if fmt==0: rgb=a.reshape(h,w,3)
        elif fmt==1: rgb=cv2.cvtColor(a.reshape(h,w,4),cv2.COLOR_BGRA2RGB)
        elif fmt==2: rgb=cv2.cvtColor(a.reshape(h*3//2,w),cv2.COLOR_YUV2RGB_NV12)
        else: rgb=cv2.cvtColor(a.reshape(h,w,2),cv2.COLOR_YUV2RGB_YUY2)
        rect=infer(rgb)
        ms=round((time.monotonic()-t)*1000)
        if rect is None:
            wire.write(f"NONE {ms}\n".encode())
        else:
            l,u,b,v=(rect[:4]*[w,h,w,h]).astype(int)
            crop=rgb[u:max(u+1,v),l:max(l+1,b)]
            sharp=cv2.Laplacian(cv2.cvtColor(crop,cv2.COLOR_RGB2GRAY),cv2.CV_32F).var()
            box=' '.join(map(str,rect))
            wire.write(f"BOX {ms} {box} {sharp:.2f}\n".encode())
            wire.write(cv2.resize(crop,(144,144)).tobytes())
        wire.flush()

if __name__=="__main__":
    try:
        import numpy as np
        if sys.argv[1:2] == ["--embed"]:
            wire.write(embed(sys.argv[2]).tobytes())
        else:
            import cv2, onnxruntime as ort
            cv2.setNumThreads(1)
            with tempfile.TemporaryDirectory(prefix="uvc-focus-") as temp:
                serve(temp)
    except Exception as e:
        wire.write(("ERROR "+" ".join(str(e).split())[:220]+"\n").encode())
        wire.flush()
        sys.exit(1)

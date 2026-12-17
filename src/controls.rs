//! DirectShow control plane. COM references never leave their worker apartment.
//! DevicePath (or moniker display name for virtual devices) is our exact key;
//! VID/PID and friendly names can match multiple identical cameras.
use std::sync::mpsc::{self, Receiver, Sender};
use windows::{
    Win32::{
        Media::{
            DirectShow::*,
            MediaFoundation::{CLSID_SystemDeviceEnum, CLSID_VideoInputDeviceCategory},
        },
        System::{
            Com::{StructuredStorage::IPropertyBag, *},
            Variant::VARIANT,
        },
    },
    core::{BSTR, Interface, PCWSTR, Result as WinResult, w},
};

#[derive(Clone, Debug)]
pub struct Device {
    pub id: String,
    pub name: String,
}
#[derive(Clone, Debug)]
pub struct Control {
    pub key: String,
    pub label: String,
    pub min: i32,
    pub max: i32,
    pub step: i32,
    pub default: i32,
    pub value: i32,
    pub auto: bool,
    pub can_auto: bool,
    pub can_manual: bool,
}
#[derive(Debug)]
pub enum Command {
    Scan,
    Open(String),
    Refresh,
    Set { key: String, value: i32, auto: bool },
    Close,
}
#[derive(Debug)]
pub enum Event {
    Devices(Vec<Device>),
    Opened(String, Vec<Control>),
    Updated(Control),
    Error(String),
    Closed,
}

struct Apartment;
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() }
    }
}

fn property(bag: &IPropertyBag, key: PCWSTR) -> Option<String> {
    let mut v = VARIANT::default();
    unsafe { bag.Read(key, &mut v, None).ok()? };
    let s = BSTR::try_from(&v).ok()?.to_string();
    (!s.trim().is_empty()).then_some(s)
}
fn moniker_id(m: &IMoniker) -> Option<String> {
    unsafe {
        let ctx = CreateBindCtx(0).ok()?;
        let p = m.GetDisplayName(&ctx, None).ok()?;
        if p.is_null() {
            return None;
        }
        let id = p.to_string().ok();
        CoTaskMemFree(Some(p.0.cast()));
        id.filter(|s| !s.is_empty())
    }
}
fn enumerate() -> WinResult<Vec<(Device, IMoniker)>> {
    let mut out = vec![];
    unsafe {
        let system: ICreateDevEnum =
            CoCreateInstance(&CLSID_SystemDeviceEnum, None, CLSCTX_INPROC_SERVER)?;
        let mut it = None;
        system.CreateClassEnumerator(&CLSID_VideoInputDeviceCategory, &mut it, 0)?;
        let Some(it) = it else { return Ok(out) };
        loop {
            let mut row = [None];
            it.Next(&mut row, None).ok()?;
            let [Some(m)] = row else { break };
            let bag: Option<IPropertyBag> = m.BindToStorage(None, None).ok();
            let read = |k| bag.as_ref().and_then(|bag| property(bag, k));
            let Some(id) = read(w!("DevicePath")).or_else(|| moniker_id(&m)) else {
                continue;
            };
            let name = read(w!("FriendlyName"))
                .or_else(|| read(w!("Description")))
                .unwrap_or_else(|| id.clone());
            out.push((Device { id, name }, m));
        }
    }
    Ok(out)
}

enum Property {
    Camera(CameraControlProperty),
    Video(VideoProcAmpProperty),
}
use Property::{Camera, Video};
const PROPERTIES: &[(&str, &str, Property)] = &[
    ("exposure", "Exposure", Camera(CameraControl_Exposure)),
    ("gain", "Gain", Video(VideoProcAmp_Gain)),
    (
        "white_balance",
        "White balance",
        Video(VideoProcAmp_WhiteBalance),
    ),
    ("focus", "Focus", Camera(CameraControl_Focus)),
    ("iris", "Iris", Camera(CameraControl_Iris)),
    ("zoom", "Zoom", Camera(CameraControl_Zoom)),
    ("pan", "Pan", Camera(CameraControl_Pan)),
    ("tilt", "Tilt", Camera(CameraControl_Tilt)),
    ("roll", "Roll", Camera(CameraControl_Roll)),
    ("brightness", "Brightness", Video(VideoProcAmp_Brightness)),
    ("contrast", "Contrast", Video(VideoProcAmp_Contrast)),
    ("saturation", "Saturation", Video(VideoProcAmp_Saturation)),
    ("hue", "Hue", Video(VideoProcAmp_Hue)),
    ("sharpness", "Sharpness", Video(VideoProcAmp_Sharpness)),
    ("gamma", "Gamma", Video(VideoProcAmp_Gamma)),
    (
        "backlight",
        "Backlight compensation",
        Video(VideoProcAmp_BacklightCompensation),
    ),
    (
        "color_enable",
        "Color enable",
        Video(VideoProcAmp_ColorEnable),
    ),
];

struct Session {
    id: String,
    camera: Option<IAMCameraControl>,
    video: Option<IAMVideoProcAmp>,
    controls: Vec<Control>,
}
// The two IAM interfaces have matching methods, but distinct COM vtables.
macro_rules! invoke {
    ($this:expr, $prop:expr, $method:ident, $($arg:expr),+) => {{
        // SAFETY: only called with local out-parameters or scalar inputs on
        // the COM worker. Never cast one interface's vtable to the other.
        unsafe {
            match $prop {
                Camera(n) => $this.camera.as_ref()
                    .ok_or("Camera controls unavailable")?.$method(n.0, $($arg),+),
                Video(n) => $this.video.as_ref()
                    .ok_or("Video controls unavailable")?.$method(n.0, $($arg),+),
            }
        }.map_err(|e| e.to_string())
    }};
}
const AUTO: i32 = CameraControl_Flags_Auto.0;
const MANUAL: i32 = CameraControl_Flags_Manual.0;
const _: () = assert!(AUTO == VideoProcAmp_Flags_Auto.0 && MANUAL == VideoProcAmp_Flags_Manual.0);

impl Control {
    fn request(&self, value: i32, auto: bool) -> Result<(i32, i32), String> {
        if auto && self.can_auto {
            return Ok((self.value.clamp(self.min, self.max), AUTO));
        }
        if !auto
            && self.can_manual
            && (self.min..=self.max).contains(&value)
            && (i64::from(value) - i64::from(self.min)) % i64::from(self.step) == 0
        {
            return Ok((value, MANUAL));
        }
        Err(format!("Invalid value or mode for {}", self.label))
    }
}
impl Session {
    fn open(id: String) -> Result<Self, String> {
        let (_, moniker) = enumerate()
            .map_err(|e| e.to_string())?
            .into_iter()
            .find(|(d, _)| d.id == id)
            .ok_or("Camera not found; rescan devices")?;
        let filter: IBaseFilter = unsafe { moniker.BindToObject(None, None) }
            .map_err(|e| format!("Cannot open camera: {e}"))?;
        let mut s = Self {
            id,
            camera: filter.cast().ok(),
            video: filter.cast().ok(),
            controls: vec![],
        };
        s.refresh();
        Ok(s)
    }
    fn read(&self, p: &Property) -> Result<(i32, bool), String> {
        let (mut value, mut flags) = (0, 0);
        invoke!(self, p, Get, &mut value, &mut flags)?;
        Ok((value, flags & AUTO != 0))
    }
    fn query(&self, key: &str, label: &str, p: &Property) -> Result<Control, String> {
        let (mut min, mut max, mut step, mut default, mut mask) = (0, 0, 0, 0, 0);
        invoke!(
            self,
            p,
            GetRange,
            &mut min,
            &mut max,
            &mut step,
            &mut default,
            &mut mask
        )?;
        if min > max || mask & (AUTO | MANUAL) == 0 {
            return Err("Invalid range or capabilities".into());
        }
        let (value, auto) = self.read(p)?;
        Ok(Control {
            key: key.into(),
            label: label.into(),
            min,
            max,
            step: step.max(1),
            default,
            value,
            auto,
            can_auto: mask & AUTO != 0,
            can_manual: mask & MANUAL != 0,
        })
    }
    fn refresh(&mut self) {
        self.controls = PROPERTIES
            .iter()
            .filter_map(|(k, l, p)| self.query(k, l, p).ok())
            .collect();
    }
    fn set(&mut self, key: &str, value: i32, auto: bool, tx: &Sender<Event>) -> Result<(), String> {
        let i = self
            .controls
            .iter()
            .position(|c| c.key == key)
            .ok_or_else(|| format!("Unsupported: {key}"))?;
        let (_, _, p) = PROPERTIES
            .iter()
            .find(|(k, _, _)| *k == key)
            .ok_or("Unknown property")?;
        let result = self.controls[i]
            .request(value, auto)
            .and_then(|(v, f)| invoke!(self, p, Set, v, f));
        // Always re-read, including on rejection: revert optimistic slider edits.
        let (actual, mode) = self
            .read(p)
            .map_err(|e| format!("{key} readback failed: {e}"))?;
        self.controls[i].value = actual;
        self.controls[i].auto = mode;
        let _ = tx.send(Event::Updated(self.controls[i].clone()));
        result.map_err(|e| format!("{key}: {e}"))?;
        if mode != auto || (!auto && value != actual) {
            return Err(format!("{key}: camera returned {actual} (auto={mode})"));
        }
        Ok(())
    }
}

fn handle(session: &mut Option<Session>, cmd: Command, tx: &Sender<Event>) -> Result<(), String> {
    let event = match cmd {
        Command::Scan => Event::Devices(
            enumerate()
                .map_err(|e| e.to_string())?
                .into_iter()
                .map(|(d, _)| d)
                .collect(),
        ),
        Command::Close => {
            *session = None;
            Event::Closed
        }
        Command::Open(id) => {
            *session = None;
            let camera = Session::open(id)?;
            let event = Event::Opened(camera.id.clone(), camera.controls.clone());
            *session = Some(camera);
            event
        }
        Command::Refresh => {
            let s = session.as_mut().ok_or("No camera open")?;
            s.refresh();
            Event::Opened(s.id.clone(), s.controls.clone())
        }
        Command::Set { key, value, auto } => {
            return session
                .as_mut()
                .ok_or("No camera open")?
                .set(&key, value, auto, tx);
        }
    };
    tx.send(event).map_err(|e| e.to_string())
}

// Collapse slider motion only. Never move a write across a device switch,
// mode toggle, refresh, or another control (e.g. exposure and gain).
fn coalesce(mut cmd: Command, rx: &Receiver<Command>, queued: &mut Option<Command>) -> Command {
    while let Command::Set { ref key, auto, .. } = cmd {
        let Ok(next) = rx.try_recv() else { break };
        if matches!(&next,Command::Set{key:k,auto:a,..} if k==key && *a==auto) {
            cmd = next
        } else {
            *queued = Some(next);
            break;
        }
    }
    cmd
}
pub fn spawn() -> (Sender<Command>, Receiver<Event>) {
    let (input, rx) = mpsc::channel();
    let (tx, output) = mpsc::channel();
    let err_tx = tx.clone();
    if let Err(e) = std::thread::Builder::new()
        .name("DirectShow controls".into())
        .spawn(move || {
            if let Err(e) = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok() {
                let _ = tx.send(Event::Error(format!("COM initialization failed: {e}")));
                return;
            }
            let _apartment = Apartment;
            let mut session = None;
            let mut queued = None;
            while let Some(cmd) = queued.take().or_else(|| rx.recv().ok()) {
                let cmd = coalesce(cmd, &rx, &mut queued);
                if let Err(e) = handle(&mut session, cmd, &tx)
                    && tx.send(Event::Error(e)).is_err()
                {
                    break;
                }
            }
        })
    {
        let _ = err_tx.send(Event::Error(format!("Cannot start controls worker: {e}")));
    }
    (input, output)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn slider_events_respect_barriers() {
        let (tx, rx) = mpsc::channel();
        let set = |value, auto| Command::Set {
            key: "focus".into(),
            value,
            auto,
        };
        for cmd in [
            set(2, false),
            set(3, false),
            set(4, true),
            Command::Close,
            set(5, true),
        ] {
            tx.send(cmd).unwrap()
        }
        let mut queued = None;
        assert!(matches!(
            coalesce(set(1, false), &rx, &mut queued),
            Command::Set { value: 3, .. }
        ));
        assert!(matches!(
            coalesce(queued.take().unwrap(), &rx, &mut queued),
            Command::Set { value: 4, .. }
        ));
        assert!(matches!(queued, Some(Command::Close)));
        assert!(matches!(rx.try_recv(), Ok(Command::Set { value: 5, .. })));
    }
    #[test]
    fn manual_step_and_mode_validation() {
        let c = Control {
            key: "focus".into(),
            label: "Focus".into(),
            min: -5,
            max: 7,
            step: 3,
            value: -2,
            default: 1,
            auto: false,
            can_manual: true,
            can_auto: false,
        };
        assert_eq!(c.request(7, false), Ok((7, MANUAL)));
        assert!(c.request(-4, false).is_err());
        assert!(c.request(10, false).is_err());
        assert!(c.request(1, true).is_err());
    }
}

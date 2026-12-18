//! Bounded declarative camera procedures. No executable commands or shell expansion.
use crate::{preset::Setting, preview::CaptureMode, record::Format};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::Read,
    path::{Component, Path, PathBuf},
    time::{Duration, Instant},
};

pub const SWITCH_LIMIT: Duration = Duration::from_secs(12);
pub const SAVE_LIMIT: Duration = Duration::from_secs(20);
pub const MAX_BYTES: u64 = 65_536;
const MAX_ACTIONS: usize = 1_000;
const MAX_RUN: Duration = Duration::from_secs(3_600);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PixelFormat {
    Mjpeg,
    Nv12,
    Yuy2,
}
impl PixelFormat {
    pub const ALL: [Self; 3] = [Self::Mjpeg, Self::Nv12, Self::Yuy2];
    pub fn capture(self) -> CaptureMode {
        match self {
            Self::Mjpeg => CaptureMode::NativeMjpg,
            Self::Nv12 => CaptureMode::NativeNv12,
            Self::Yuy2 => CaptureMode::NativeYuy2,
        }
    }
    pub fn native(self) -> Format {
        match self {
            Self::Mjpeg => Format::Mjpg,
            Self::Nv12 => Format::Nv12,
            Self::Yuy2 => Format::Yuy2,
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Mjpeg => "MJPEG",
            Self::Nv12 => "NV12",
            Self::Yuy2 => "YUY2",
        }
    }
}
const fn one() -> u32 {
    1
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Camera {
    pub device_id: String,
    pub format: PixelFormat,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    #[serde(default = "one")]
    pub fps_den: u32,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub controls: BTreeMap<String, Setting>,
}
impl Default for Camera {
    fn default() -> Self {
        Self {
            device_id: String::new(),
            format: PixelFormat::Mjpeg,
            width: 1280,
            height: 720,
            fps: 30,
            fps_den: 1,
            controls: BTreeMap::new(),
        }
    }
}
impl Camera {
    pub fn matches(&self, source: crate::preview::RecordingSource) -> bool {
        source.format == self.format.native()
            && source.width == self.width
            && source.height == self.height
            && equal_rate((source.fps_num, source.fps_den), (self.fps, self.fps_den))
    }
    pub fn summary(&self) -> String {
        format!(
            "{} {} x {} at {}/{} fps",
            self.format.label(),
            self.width,
            self.height,
            self.fps,
            self.fps_den
        )
    }
}
pub fn equal_rate(a: (u32, u32), b: (u32, u32)) -> bool {
    a.0 != 0
        && a.1 != 0
        && b.0 != 0
        && b.1 != 0
        && u64::from(a.0) * u64::from(b.1) == u64::from(b.0) * u64::from(a.1)
}
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RoutinePreset {
    pub version: u16,
    pub name: String,
    pub start_camera: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routine: Option<PathBuf>,
    #[serde(default)]
    pub auto_start: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_dir: Option<PathBuf>,
    pub cameras: BTreeMap<String, Camera>,
}
impl RoutinePreset {
    pub fn validate(&self) -> Result<(), String> {
        if self.version != 2
            || self.name.trim().is_empty()
            || self.cameras.len() > 16
            || !self.cameras.contains_key(&self.start_camera)
        {
            return Err("Preset v2 needs a name, 1–16 cameras and a bound start_camera.".into());
        }
        if self.auto_start && self.routine.is_none() {
            return Err("Auto-start requires a routine.".into());
        }
        if let Some(path) = &self.routine {
            if !is_yaml(path)
                || path.is_absolute()
                || !path
                    .components()
                    .all(|p| matches!(p, Component::Normal(_) | Component::CurDir))
            {
                return Err(
                    "Routine must be a relative .yaml/.yml path inside the preset folder.".into(),
                );
            }
        }
        for (alias, camera) in &self.cameras {
            if alias.is_empty()
                || alias.len() > 32
                || !alias
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
                || camera.device_id.trim().is_empty()
                || camera.device_id == crate::DEMO
                || !((2..=8192).contains(&camera.width) && (2..=8192).contains(&camera.height))
                || u64::from(camera.width) * u64::from(camera.height) > 40_000_000
                || (camera.format != PixelFormat::Mjpeg && camera.width % 2 != 0)
                || (camera.format == PixelFormat::Nv12 && camera.height % 2 != 0)
                || camera.fps == 0
                || camera.fps_den == 0
                || u64::from(camera.fps) > 1_000 * u64::from(camera.fps_den)
            {
                return Err(format!(
                    "Invalid camera alias, stable device ID, size, format or frame rate: {alias}"
                ));
            }
        }
        Ok(())
    }
    pub fn read_if_v2(path: &Path) -> Result<Option<Self>, String> {
        if !path
            .extension()
            .is_some_and(|s| s.eq_ignore_ascii_case("uvcpreset"))
        {
            return Err("Expected a .uvcpreset file.".into());
        }
        let text = read_bounded(path)?;
        #[derive(Deserialize)]
        struct Version {
            version: u16,
        }
        match toml::from_str::<Version>(&text)
            .map_err(|e| e.to_string())?
            .version
        {
            1 => Ok(None),
            2 => {
                let preset: Self = toml::from_str(&text).map_err(|e| e.to_string())?;
                preset.validate()?;
                Ok(Some(preset))
            }
            _ => Err("Unsupported preset version.".into()),
        }
    }
    pub fn routine_path(&self, preset_path: &Path) -> Result<Option<PathBuf>, String> {
        let Some(path) = &self.routine else {
            return Ok(None);
        };
        let base = preset_path
            .parent()
            .unwrap_or(Path::new("."))
            .canonicalize()
            .map_err(|e| e.to_string())?;
        let resolved = base
            .join(path)
            .canonicalize()
            .map_err(|e| format!("{}: {e}", path.display()))?;
        if !resolved.starts_with(&base) || !resolved.is_file() {
            return Err("Routine resolves outside the preset folder or is not a file.".into());
        }
        Ok(Some(resolved))
    }
}
fn is_yaml(path: &Path) -> bool {
    path.extension()
        .is_some_and(|s| s.eq_ignore_ascii_case("yaml") || s.eq_ignore_ascii_case("yml"))
}
pub fn read_bounded(path: &Path) -> Result<String, String> {
    let mut text = String::new();
    File::open(path)
        .and_then(|f| f.take(MAX_BYTES + 1).read_to_string(&mut text))
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if text.len() as u64 > MAX_BYTES {
        return Err("File is larger than 64 KiB.".into());
    }
    Ok(text)
}
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Script {
    pub version: u16,
    pub steps: Vec<Step>,
}
impl Default for Script {
    fn default() -> Self {
        Self {
            version: 1,
            steps: vec![Step::Wait { seconds: 5.0 }, Step::Photo {}],
        }
    }
}
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Step {
    Wait { seconds: f64 },
    Photo {},
    Camera { name: String },
    Record { seconds: f64 },
    Repeat { count: u16, steps: Vec<Step> },
}

#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    Wait(Duration),
    Photo,
    Camera(String),
    Record(Duration),
}
#[derive(Clone, Debug, PartialEq)]
pub struct Operation {
    pub action: Action,
    pub location: String,
}
impl Script {
    pub fn parse(text: &str) -> Result<Self, String> {
        if text.len() as u64 > MAX_BYTES {
            return Err("YAML exceeds 64 KiB.".into());
        }
        let parsed: Self = serde_yaml::from_str(text).map_err(|e| e.to_string())?;
        parsed.plan(None)?;
        Ok(parsed)
    }
    pub fn plan(&self, preset: Option<&RoutinePreset>) -> Result<Vec<Operation>, String> {
        if self.version != 1 || self.steps.is_empty() {
            return Err("Routine version must be 1 and steps cannot be empty.".into());
        }
        let mut plan = Vec::new();
        let mut total = Duration::ZERO;
        add(&self.steps, preset, "", &mut plan, &mut total, 0)?;
        Ok(plan)
    }
}
fn add(
    steps: &[Step],
    preset: Option<&RoutinePreset>,
    location: &str,
    plan: &mut Vec<Operation>,
    total: &mut Duration,
    depth: usize,
) -> Result<(), String> {
    if depth > 4 || steps.is_empty() {
        return Err("Repeat blocks must be non-empty, with at most four levels.".into());
    }
    for (idx, step) in steps.iter().enumerate() {
        if plan.len() >= MAX_ACTIONS {
            return Err("Routine exceeds 1,000 expanded steps.".into());
        }
        let at = format!("{location}{}", idx + 1);
        let action = match step {
            Step::Repeat { count, steps } => {
                if !(1..=100).contains(count) {
                    return Err(format!("Step {at}: repeat count must be 1–100."));
                }
                for loop_idx in 1..=*count {
                    add(
                        steps,
                        preset,
                        &format!("{at} ({loop_idx}/{count}) · "),
                        plan,
                        total,
                        depth + 1,
                    )?;
                }
                continue;
            }
            Step::Wait { seconds } | Step::Record { seconds } => {
                let recording = matches!(step, Step::Record { .. });
                let minimum = if recording { 0.10 } else { 0. };
                if !(minimum..=600.).contains(seconds) {
                    return Err(format!(
                        "Step {at}: duration must be {minimum}–600 seconds."
                    ));
                }
                let duration = Duration::from_secs_f64(*seconds);
                *total += duration;
                if *total > MAX_RUN {
                    return Err("Total timed steps exceed one hour.".into());
                }
                if recording {
                    Action::Record(duration)
                } else {
                    Action::Wait(duration)
                }
            }
            Step::Camera { name } => {
                if name.trim().is_empty() || preset.is_some_and(|p| !p.cameras.contains_key(name)) {
                    return Err(format!("Step {at}: unknown camera alias: {name}"));
                }
                Action::Camera(name.clone())
            }
            Step::Photo {} => Action::Photo,
        };
        plan.push(Operation {
            action,
            location: at,
        });
    }
    Ok(())
}

pub fn recording_folder() -> Result<PathBuf, String> {
    // SHGetKnownFolderPath follows user redirections (including a relocated Videos folder).
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::core::{GUID, PWSTR};
    #[link(name = "shell32")]
    unsafe extern "system" {
        fn SHGetKnownFolderPath(id: *const GUID, flags: u32, token: isize, out: *mut PWSTR) -> i32;
    }
    const VIDEOS: GUID = GUID::from_u128(0x18989b1d_99b5_455b_841c_ab7c74e4ddfc);
    let mut out = PWSTR::null();
    let hr = unsafe { SHGetKnownFolderPath(&VIDEOS, 0x4000, 0, &mut out) }; // KF_FLAG_DONT_VERIFY
    if hr < 0 || out.is_null() {
        return Err(format!(
            "Could not resolve your Windows Videos folder (0x{:08X}).",
            hr as u32
        ));
    }
    let path = unsafe {
        use std::os::windows::ffi::OsStringExt;
        let path = PathBuf::from(std::ffi::OsString::from_wide(out.as_wide()));
        CoTaskMemFree(Some(out.0.cast()));
        path
    };
    Ok(path.join("uvc-lab"))
}
pub fn reserve_run(root: &Path) -> Result<PathBuf, String> {
    fs::create_dir_all(root).map_err(|e| format!("{}: {e}", root.display()))?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    for index in 0..100 {
        let dir = root.join(format!("Routine-{stamp}-{index}"));
        match fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("{}: {e}", dir.display())),
        }
    }
    Err("Could not allocate a unique routine output folder.".into())
}

#[derive(Clone, Copy, Debug)]
pub struct Fresh {
    sequence: u64,
    not_before: Instant,
}
impl Fresh {
    pub fn new(sequence: u64, not_before: Instant) -> Self {
        Self {
            sequence,
            not_before,
        }
    }
    pub fn matches(self, seq: u64, at: Instant) -> bool {
        seq > self.sequence && at >= self.not_before
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const EXAMPLE: &str = include_str!("../presets/Examples/two-cameras.example.yaml");
    #[test]
    fn expands_exact_five_second_procedure_with_repeat_labels() {
        let script = Script::parse(EXAMPLE).unwrap();
        let plan = script.plan(None).unwrap();
        let five = Duration::from_secs(5);
        let expected = [
            Action::Wait(five),
            Action::Photo,
            Action::Camera("B".into()),
            Action::Record(five),
            Action::Camera("A".into()),
            Action::Photo,
        ];
        assert_eq!(plan.len(), expected.len() * 3);
        for (item, action) in plan.iter().zip(expected.iter().cycle()) {
            assert_eq!(&item.action, action);
        }
        assert_eq!(plan[6].location, "1 (2/3) · 1");
        assert_eq!(
            Script::parse(&serde_yaml::to_string(&script).unwrap()).unwrap(),
            script
        );
    }
    #[test]
    fn rejects_non_finite_extensions_and_expansion_bombs() {
        for yaml in [
            "version: 1\nsteps: [{ action: wait, seconds: .nan }]",
            "version: 1\nsteps: [{ action: record, seconds: 601 }]",
            "version: 1\nsteps: [{ action: photo, shell: no }]",
            "version: 1\nsteps: [{ action: repeat, count: 100, steps: [{action: repeat, count: 100, steps: [{action: photo}]}]}]",
            "version: 1\nsteps: []",
            "version: 9\nsteps: [{action: photo}]",
        ] {
            assert!(Script::parse(yaml).is_err(), "{yaml}");
        }
    }
    #[test]
    fn strict_rate_and_fresh_gate_reject_similar_and_old_frames() {
        assert!(equal_rate((30, 1), (60, 2)));
        assert!(!equal_rate((30000, 1001), (30, 1)));
        assert!(!equal_rate((0, 1), (0, 1)));
        let t = Instant::now();
        let f = Fresh::new(10, t);
        assert!(!f.matches(10, t));
        assert!(!f.matches(11, t - Duration::from_millis(1)));
        assert!(f.matches(11, t));
    }
}

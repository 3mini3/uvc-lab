use crate::controls::Control;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    io::Read,
    path::{Path, PathBuf},
};

#[derive(Serialize, Deserialize, Debug, PartialEq, Clone)]
#[serde(deny_unknown_fields)]
pub struct Setting {
    pub value: i32,
    pub auto: bool,
}
#[derive(Serialize, Deserialize, Debug, PartialEq, Clone)]
#[serde(deny_unknown_fields)]
pub struct Preset {
    pub version: u16,
    pub camera: String,
    pub name: String,
    pub controls: BTreeMap<String, Setting>,
}
impl Preset {
    pub fn from_controls(camera: &str, name: &str, controls: &[Control]) -> Self {
        Self {
            version: 1,
            camera: camera.into(),
            name: name.into(),
            controls: controls
                .iter()
                .map(|c| {
                    (
                        c.key.clone(),
                        Setting {
                            value: c.value,
                            auto: c.auto,
                        },
                    )
                })
                .collect(),
        }
    }
    pub fn load(path: &Path) -> Result<Self, String> {
        if !is_preset(path) {
            return Err("Expected a .uvcpreset file".into());
        }
        let mut s = String::new();
        fs::File::open(path)
            .and_then(|f| f.take(65537).read_to_string(&mut s))
            .map_err(|e| e.to_string())?;
        if s.len() > 65536 {
            return Err("Preset is larger than 64 KiB".into());
        }
        let p: Self = toml::from_str(&s).map_err(|e| e.to_string())?;
        if p.version != 1 || p.camera.is_empty() || p.controls.is_empty() {
            return Err("Invalid camera, controls or preset version".into());
        }
        Ok(p)
    }
    pub fn save(&self, path: &Path) -> Result<(), String> {
        if !is_preset(path) {
            return Err("Use the .uvcpreset extension".into());
        }
        let text = toml::to_string_pretty(self).map_err(|e| e.to_string())?;
        fs::write(path, text).map_err(|e| e.to_string())
    }
    pub fn validate(&self, camera: &str, controls: &[Control]) -> Result<(), String> {
        if self.camera != camera {
            return Err("Preset belongs to a different device".into());
        }
        for (key, v) in &self.controls {
            let c = controls
                .iter()
                .find(|c| &c.key == key)
                .ok_or_else(|| format!("Unsupported: {key}"))?;
            if (v.auto && !c.can_auto)
                || (!v.auto
                    && (!c.can_manual
                        || !(c.min..=c.max).contains(&v.value)
                        || (i64::from(v.value) - i64::from(c.min)) % i64::from(c.step.max(1)) != 0))
            {
                return Err(format!("Invalid value or mode for {key}"));
            }
        }
        Ok(())
    }
}
fn is_preset(path: &Path) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("uvcpreset"))
}
pub struct Node {
    pub path: PathBuf,
    pub children: Option<Vec<Node>>,
}
pub struct Workspace {
    pub root: PathBuf,
    pub tree: Vec<Node>,
    pub files: Vec<PathBuf>,
    pub skipped: usize,
}
impl Workspace {
    pub fn read(root: PathBuf) -> Self {
        let mut w = Self {
            root: root.clone(),
            tree: vec![],
            files: vec![],
            skipped: 0,
        };
        w.tree = w.walk(&root, 0);
        w.files
            .sort_by(|a, b| a.file_name().cmp(&b.file_name()).then(a.cmp(b)));
        w
    }
    fn walk(&mut self, dir: &Path, depth: usize) -> Vec<Node> {
        let mut nodes = vec![];
        if depth > 64 {
            self.skipped += 1;
            return nodes;
        }
        let Ok(entries) = fs::read_dir(dir) else {
            self.skipped += 1;
            return nodes;
        };
        for entry in entries {
            let Ok(e) = entry else {
                self.skipped += 1;
                continue;
            };
            let Ok(meta) = e.metadata() else {
                self.skipped += 1;
                continue;
            };
            use std::os::windows::fs::MetadataExt;
            if meta.file_attributes() & 0x400 != 0 {
                self.skipped += 1;
                continue;
            }
            let path = e.path();
            if meta.is_dir() {
                let children = self.walk(&path, depth + 1);
                if !children.is_empty() {
                    nodes.push(Node {
                        children: Some(children),
                        path,
                    });
                }
            } else if meta.is_file() && is_preset(&path) {
                self.files.push(path.clone());
                nodes.push(Node {
                    children: None,
                    path,
                })
            }
        }
        nodes.sort_by(|a, b| {
            a.children
                .is_none()
                .cmp(&b.children.is_none())
                .then(a.path.cmp(&b.path))
        });
        nodes
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preset_tree_roundtrip() {
        let root = std::env::temp_dir().join(format!(
            "uvc-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let sub = root.join("実験");
        fs::create_dir_all(&sub).unwrap();
        let p = Preset {
            version: 1,
            camera: "demo".into(),
            name: "Test".into(),
            controls: BTreeMap::from([(
                "exposure".into(),
                Setting {
                    value: -3,
                    auto: false,
                },
            )]),
        };
        let a = root.join("a.uvcpreset");
        let nested = sub.join("Nested");
        fs::create_dir(&nested).unwrap();
        let empty = root.join("Empty");
        fs::create_dir(&empty).unwrap();
        let recordings = root.join("recordings");
        fs::create_dir(&recordings).unwrap();
        let clip = recordings.join("clip.mkv");
        fs::write(&clip, "not a preset").unwrap();
        let b = nested.join("a.uvcpreset");
        let note = sub.join("ignore.txt");
        p.save(&a).unwrap();
        p.save(&b).unwrap();
        fs::write(&note, "x").unwrap();
        assert_eq!(p, Preset::load(&b).unwrap());
        let w = Workspace::read(root.clone());
        assert_eq!(w.files.len(), 2);
        assert_eq!(w.tree.len(), 2);
        let folders = w.tree[0].children.as_ref().unwrap();
        assert_eq!(folders.len(), 1);
        assert_eq!(folders[0].path, nested);
        assert_eq!(folders[0].children.as_ref().unwrap()[0].path, b);
        fs::write(&a, "version = 2").unwrap();
        assert!(Preset::load(&a).is_err());
        for f in [a, b, note, clip] {
            fs::remove_file(f).unwrap()
        }
        for dir in [nested, sub, empty, recordings] {
            fs::remove_dir(dir).unwrap();
        }
        fs::remove_dir(root).unwrap()
    }
}

//! Local user preferences persisted between sessions: per-model print settings,
//! previously connected printers, recent `.relabel` files, learned RFID roll
//! sizes, and manual protocol/head overrides.
//!
//! Pure `std` + `serde_json` with no platform crates: tests use an in-memory
//! store (`PrefsStore::in_memory`) so nothing ever touches the user's real
//! config directory during `cargo test`.

use relabel_proto::LabelType;
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_PREFS_BYTES: u64 = 1024 * 1024;
const MAX_SAVED_PRINTERS: usize = 16;
const MAX_RECENT_FILES: usize = 10;

/// Per-model print settings remembered across runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelPrefs {
    pub density: u8,
    pub label_type: u8,
}

/// A previously connected printer remembered for quick access.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedPrinter {
    pub name: String,
    /// `"ble"` or `"serial"`.
    pub transport: String,
    /// Advertised device name (BLE) or port path (Serial).
    pub address: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub last_seen_unix: u64,
}

/// Physical roll dimensions learned locally for an RFID tag barcode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LearnedRoll {
    pub feed_tenths_mm: i32,
    pub head_tenths_mm: i32,
    #[serde(default)]
    pub label_type: Option<u8>,
    #[serde(default)]
    pub note: String,
}

/// Advanced protocol/head/pacing overrides persisted across runs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverridePrefs {
    #[serde(default)]
    pub flow: Option<String>,
    #[serde(default)]
    pub printhead_px: Option<u16>,
    #[serde(default)]
    pub pace_ms: Option<u64>,
    #[serde(default)]
    pub zero_counters: bool,
    #[serde(default)]
    pub model_choice: Option<String>,
}

impl OverridePrefs {
    pub fn is_default(&self) -> bool {
        self.flow.is_none()
            && self.printhead_px.is_none()
            && self.pace_ms.is_none()
            && !self.zero_counters
            && self.model_choice.is_none()
    }
}

/// On-disk preferences document (`prefs.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Prefs {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub model_settings: BTreeMap<String, ModelPrefs>,
    #[serde(default)]
    pub saved_printers: Vec<SavedPrinter>,
    #[serde(default)]
    pub recent_files: Vec<String>,
    #[serde(default)]
    pub learned_rolls: BTreeMap<String, LearnedRoll>,
    #[serde(default)]
    pub overrides: OverridePrefs,
}

fn default_version() -> u32 {
    1
}

impl Default for Prefs {
    fn default() -> Prefs {
        Prefs {
            version: 1,
            model_settings: BTreeMap::new(),
            saved_printers: Vec::new(),
            recent_files: Vec::new(),
            learned_rolls: BTreeMap::new(),
            overrides: OverridePrefs::default(),
        }
    }
}

impl Prefs {
    pub fn remember_model_setting(&mut self, model: &str, density: u8, label_type: LabelType) {
        self.model_settings.insert(
            model.to_owned(),
            ModelPrefs {
                density,
                label_type: label_type.code(),
            },
        );
    }

    pub fn model_setting(&self, model: &str) -> Option<(u8, LabelType)> {
        self.model_settings
            .get(model)
            .map(|m| (m.density, LabelType::from_code(u64::from(m.label_type))))
    }

    pub fn remember_printer(
        &mut self,
        name: &str,
        transport: &str,
        address: &str,
        model: Option<&str>,
    ) {
        let trimmed_name = name.trim();
        let trimmed_addr = address.trim();
        if trimmed_name.is_empty() || trimmed_addr.is_empty() {
            return;
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        self.saved_printers
            .retain(|p| !(p.transport == transport && p.address == trimmed_addr));
        self.saved_printers.insert(
            0,
            SavedPrinter {
                name: trimmed_name.to_owned(),
                transport: transport.to_owned(),
                address: trimmed_addr.to_owned(),
                model: model.map(str::to_owned),
                last_seen_unix: now,
            },
        );
        self.saved_printers.truncate(MAX_SAVED_PRINTERS);
    }

    pub fn forget_printer(&mut self, index: usize) -> Option<SavedPrinter> {
        if index < self.saved_printers.len() {
            Some(self.saved_printers.remove(index))
        } else {
            None
        }
    }

    pub fn remember_recent_file(&mut self, path: &Path) {
        let s = path.to_string_lossy().into_owned();
        if s.is_empty() {
            return;
        }
        self.recent_files.retain(|p| p != &s);
        self.recent_files.insert(0, s);
        self.recent_files.truncate(MAX_RECENT_FILES);
    }

    pub fn remember_roll(&mut self, barcode: &str, roll: LearnedRoll) {
        let key = barcode.trim();
        if key.is_empty() {
            return;
        }
        self.learned_rolls.insert(key.to_owned(), roll);
    }

    pub fn roll_for(&self, barcode: &str) -> Option<&LearnedRoll> {
        let key = barcode.trim();
        if key.is_empty() {
            return None;
        }
        self.learned_rolls.get(key)
    }
}

/// Platform-native configuration directory for relabel, without external crates.
pub fn config_dir() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("APPDATA")
            .filter(|v| !v.is_empty())
            .map(|v| PathBuf::from(v).join("relabel"))
    }
    #[cfg(target_os = "macos")]
    {
        std::env::var_os("HOME").filter(|v| !v.is_empty()).map(|v| {
            PathBuf::from(v)
                .join("Library")
                .join("Application Support")
                .join("relabel")
        })
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
            return Some(PathBuf::from(xdg).join("relabel"));
        }
        std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(|v| PathBuf::from(v).join(".config").join("relabel"))
    }
}

pub fn prefs_path() -> Option<PathBuf> {
    config_dir().map(|d| d.join("prefs.json"))
}

/// Mutable preference store, optionally backed by an atomic JSON file on disk.
pub struct PrefsStore {
    path: Option<PathBuf>,
    prefs: RefCell<Prefs>,
}

impl PrefsStore {
    /// Hermetic in-memory store for tests. Never reads or writes disk.
    pub fn in_memory() -> PrefsStore {
        PrefsStore {
            path: None,
            prefs: RefCell::new(Prefs::default()),
        }
    }

    /// Disk-backed store at the platform config location; falls back to
    /// defaults if missing or unreadable.
    pub fn default_disk() -> PrefsStore {
        match prefs_path() {
            Some(path) => PrefsStore::at_path(path),
            None => PrefsStore::in_memory(),
        }
    }

    /// Disk-backed store at `path`, loading existing preferences if valid.
    pub fn at_path(path: PathBuf) -> PrefsStore {
        let prefs = load_from(&path).unwrap_or_default();
        PrefsStore {
            path: Some(path),
            prefs: RefCell::new(prefs),
        }
    }

    pub fn snapshot(&self) -> Prefs {
        self.prefs.borrow().clone()
    }

    /// Mutate preferences and atomically flush to disk when disk-backed.
    pub fn update(&self, f: impl FnOnce(&mut Prefs)) {
        let snapshot = {
            let mut prefs = self.prefs.borrow_mut();
            f(&mut prefs);
            prefs.clone()
        };
        if let Some(path) = &self.path {
            let _ = save_atomic(path, &snapshot);
        }
    }
}

fn load_from(path: &Path) -> Option<Prefs> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() || meta.len() > MAX_PREFS_BYTES {
        return None;
    }
    let file = fs::File::open(path).ok()?;
    let mut raw = String::new();
    file.take(MAX_PREFS_BYTES + 1)
        .read_to_string(&mut raw)
        .ok()?;
    if raw.len() as u64 > MAX_PREFS_BYTES {
        return None;
    }
    serde_json::from_str(&raw).ok()
}

fn save_atomic(path: &Path, prefs: &Prefs) -> std::io::Result<()> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    fs::create_dir_all(parent)?;
    if let Ok(meta) = fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        return Err(std::io::Error::other(
            "refusing to overwrite symlinked prefs",
        ));
    }
    let json = serde_json::to_string_pretty(prefs).map_err(std::io::Error::other)?;
    let pid = std::process::id();
    let mut attempt = 0u32;
    let (tmp_path, mut tmp) = loop {
        let candidate = parent.join(format!(".relabel-prefs-{pid}-{attempt}.tmp"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(f) => break (candidate, f),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && attempt < 64 => {
                attempt += 1;
            }
            Err(e) => return Err(e),
        }
    };
    let write_res = tmp.write_all(json.as_bytes()).and_then(|()| tmp.sync_all());
    drop(tmp);
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }
    #[cfg(windows)]
    if path.exists() {
        let _ = fs::remove_file(path);
    }
    if let Err(e) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_disk_round_trip_and_partial_json_tolerance() {
        let dir = std::env::temp_dir().join(format!("relabel-prefs-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("prefs.json");

        let store = PrefsStore::at_path(path.clone());
        store.update(|p| {
            p.remember_model_setting("D110_M", 4, LabelType::Transparent);
            p.remember_printer(
                "D110_M-GB28010920",
                "ble",
                "D110_M-GB28010920",
                Some("D110_M"),
            );
            p.remember_recent_file(Path::new("/tmp/a.relabel"));
            p.remember_roll(
                "T1240",
                LearnedRoll {
                    feed_tenths_mm: 400,
                    head_tenths_mm: 120,
                    label_type: Some(LabelType::Gap.code()),
                    note: "40 x 12 mm".into(),
                },
            );
        });

        let reloaded = PrefsStore::at_path(path.clone()).snapshot();
        assert_eq!(
            reloaded.model_setting("D110_M"),
            Some((4, LabelType::Transparent))
        );
        assert_eq!(reloaded.saved_printers.len(), 1);
        assert_eq!(reloaded.saved_printers[0].name, "D110_M-GB28010920");
        assert_eq!(reloaded.recent_files, vec!["/tmp/a.relabel"]);
        assert_eq!(reloaded.roll_for("T1240").unwrap().feed_tenths_mm, 400);

        // Partial JSON from an older version still loads cleanly.
        fs::write(
            &path,
            r#"{"version": 1, "recent_files": ["/tmp/x.relabel"]}"#,
        )
        .unwrap();
        let partial = PrefsStore::at_path(path).snapshot();
        assert_eq!(partial.recent_files, vec!["/tmp/x.relabel"]);
        assert!(partial.saved_printers.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn recent_files_and_saved_printers_deduplicate_and_cap() {
        let mut p = Prefs::default();
        for i in 0..15 {
            p.remember_recent_file(Path::new(&format!("label-{i}.relabel")));
        }
        assert_eq!(p.recent_files.len(), MAX_RECENT_FILES);
        assert_eq!(p.recent_files[0], "label-14.relabel");

        p.remember_recent_file(Path::new("label-10.relabel"));
        assert_eq!(p.recent_files[0], "label-10.relabel");
        assert_eq!(p.recent_files.len(), MAX_RECENT_FILES);

        p.remember_printer("D110_M-1", "ble", "D110_M-1", Some("D110_M"));
        p.remember_printer("B21-2", "ble", "B21-2", Some("B21"));
        p.remember_printer("D110_M-1", "ble", "D110_M-1", Some("D110_M"));
        assert_eq!(p.saved_printers.len(), 2);
        assert_eq!(p.saved_printers[0].name, "D110_M-1");
        assert!(p.forget_printer(0).is_some());
        assert_eq!(p.saved_printers.len(), 1);
    }
}

//! 設定の既定値・正規化・JSON永続化。UIの下書きと適用はViewerが管理する。
//! 不足フィールドは既定値で補い、保存は一時ファイルからのrenameで行う。

use crate::i18n::{self, tr};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BoundaryAction {
    #[default]
    Ask,
    Wrap,
    Folder,
    Stop,
}
impl BoundaryAction {
    pub fn label(self) -> String {
        match self {
            Self::Ask => tr!("boundary-ask"),
            Self::Wrap => tr!("boundary-wrap"),
            Self::Folder => tr!("boundary-folder"),
            Self::Stop => tr!("boundary-stop"),
        }
    }
    pub fn next(self) -> Self {
        match self {
            Self::Ask => Self::Wrap,
            Self::Wrap => Self::Folder,
            Self::Folder => Self::Stop,
            Self::Stop => Self::Ask,
        }
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SortOrder {
    #[default]
    Name,
    Modified,
    Size,
    Extension,
    Random,
}
impl SortOrder {
    pub const ALL: [Self; 5] = [
        Self::Name,
        Self::Modified,
        Self::Size,
        Self::Extension,
        Self::Random,
    ];
    pub fn label(self) -> String {
        match self {
            Self::Name => tr!("name"),
            Self::Modified => tr!("modified"),
            Self::Size => tr!("file-size"),
            Self::Extension => tr!("extension"),
            Self::Random => tr!("random"),
        }
    }
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub language: i18n::Language,
    pub shortcuts: std::collections::BTreeMap<String, crate::bindings::Shortcut>,
    pub boundary: BoundaryAction,
    pub sort: SortOrder,
    pub reverse: bool,
    pub natural_sort: bool,
    pub slideshow_seconds: u32,
    pub skip_count: u32,
    pub previous_folder_first: bool,
    pub parent_folder_first: bool,
    pub fit_on_open: bool,
    pub fit_upscale: bool,
    pub shrink_algorithm: crate::resample::Algorithm,
    pub enlarge_algorithm: crate::resample::Algorithm,
    pub lock_zoom: bool,
    pub prefetch: bool,
    pub background: u32,
    pub wheel_zoom: bool,
    pub manga: bool,
    pub right_to_left: bool,
    pub landscape_single: bool,
    pub manga_reverse_controls: bool,
    /// 画像データに使うメモリーの上限（MiB）。0は自動。
    pub memory_limit_mib: u32,
    /// 初期キーを補った版（`SHORTCUT_DEFAULTS`）。この項目が無い古いファイルは0として読み、
    /// その後に増えた操作の初期キーを一度だけ補う。
    #[serde(default)]
    pub shortcut_defaults: u32,
    /// 開く操作（ダイアログ・1件のドロップ・引数1個の起動）で、開いた画像と組になる画像が
    /// あれば比較に入る。前後移動・フォルダ移動・F5では入らない。無効なら組を探さない。
    #[serde(default)]
    pub compare_on_open: bool,
}

/// 初期キーの版。操作と初期キーを増やしたら上げ、`Settings::add_shortcut_defaults` で補う。
/// 1: 比較モード（`c`）。
const SHORTCUT_DEFAULTS: u32 = 1;

impl Default for Settings {
    fn default() -> Self {
        Self {
            language: i18n::Language::default(),
            shortcuts: crate::bindings::defaults(),
            boundary: BoundaryAction::Ask,
            sort: SortOrder::Name,
            reverse: false,
            natural_sort: true,
            slideshow_seconds: 3,
            skip_count: 10,
            previous_folder_first: false,
            parent_folder_first: false,
            fit_on_open: true,
            fit_upscale: false,
            shrink_algorithm: crate::resample::Algorithm::default(),
            enlarge_algorithm: crate::resample::Algorithm::default(),
            lock_zoom: false,
            prefetch: true,
            background: 0x181a1f,
            wheel_zoom: false,
            manga: false,
            right_to_left: true,
            landscape_single: true,
            manga_reverse_controls: true,
            memory_limit_mib: 0,
            shortcut_defaults: SHORTCUT_DEFAULTS,
            compare_on_open: false,
        }
    }
}
impl Settings {
    pub fn normalize(&mut self) {
        self.slideshow_seconds = self.slideshow_seconds.clamp(1, 3600);
        self.skip_count = self.skip_count.clamp(1, 10000);
        self.background &= 0xffffff;
        if self.memory_limit_mib != 0 {
            self.memory_limit_mib = self.memory_limit_mib.clamp(128, 1024 * 1024);
        }
    }
    /// 保存した後に増えた操作の初期キーを補う。利用者がその操作に別のキーを割り当てている
    /// 場合と、初期キーを別の操作に使っている場合は補わない。版を進めるので、利用者が
    /// 割り当てを外した後に補い直すことはない。
    fn add_shortcut_defaults(&mut self) {
        use crate::bindings::{DEFAULT_KEYS, Shortcut};
        if self.shortcut_defaults < 1 {
            let assigned = self.shortcuts.values().any(|a| *a == Shortcut::Compare);
            for (key, action) in DEFAULT_KEYS.iter() {
                if *action == Shortcut::Compare && !assigned && !self.shortcuts.contains_key(key) {
                    self.shortcuts.insert(key.clone(), *action);
                }
            }
        }
        self.shortcut_defaults = self.shortcut_defaults.max(SHORTCUT_DEFAULTS);
    }
    pub fn path() -> Result<PathBuf, String> {
        if let Some(path) = std::env::var_os("XDG_CONFIG_HOME").filter(|p| !p.is_empty()) {
            return Ok(PathBuf::from(path).join("nagame/settings.json"));
        }
        #[cfg(target_os = "windows")]
        if let Some(path) = std::env::var_os("APPDATA") {
            return Ok(PathBuf::from(path).join("nagame/settings.json"));
        }
        std::env::var_os("HOME")
            .filter(|p| !p.is_empty())
            .map(|p| PathBuf::from(p).join(".config/nagame/settings.json"))
            .ok_or(tr!("settings-path-missing"))
    }
    pub fn read(path: &Path) -> Result<Self, String> {
        match fs::read(path) {
            Ok(bytes) => {
                let mut settings: Self = serde_json::from_slice(&bytes)
                    .map_err(|e| i18n::settings_read_error(&e.to_string()))?;
                settings.normalize();
                settings.add_shortcut_defaults();
                Ok(settings)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.to_string()),
        }
    }
    pub fn save(&self, path: &Path) -> Result<(), String> {
        let parent = path.parent().ok_or(tr!("settings-path-invalid"))?;
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|e| e.to_string())?
            .as_nanos();
        let temporary = parent.join(format!(".settings-{}-{stamp}.tmp", std::process::id()));
        let result = (|| {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temporary)?;
            let mut normalized = self.clone();
            normalized.normalize();
            file.write_all(&serde_json::to_vec_pretty(&normalized)?)?;
            file.write_all(b"\n")?;
            file.sync_all()?;
            fs::rename(&temporary, path)?;
            Ok::<_, std::io::Error>(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        result.map_err(|e| i18n::settings_save_error(&e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn settings_survive_restart_and_old_files_get_defaults() {
        let directory =
            std::env::temp_dir().join(format!("nagame-settings-{}", std::process::id()));
        let path = directory.join("nested/settings.json");
        assert_eq!(Settings::read(&path).unwrap(), Settings::default());
        let saved = Settings {
            language: i18n::Language::English,
            slideshow_seconds: 17,
            shrink_algorithm: crate::resample::Algorithm::Lanczos3,
            enlarge_algorithm: crate::resample::Algorithm::Nearest,
            boundary: BoundaryAction::Folder,
            reverse: true,
            memory_limit_mib: 2048,
            compare_on_open: true,
            ..Settings::default()
        };
        saved.save(&path).unwrap();
        assert_eq!(Settings::read(&path).unwrap(), saved);
        fs::write(&path, br#"{"slideshow_seconds":0,"sort":"size"}"#).unwrap();
        let old = Settings::read(&path).unwrap();
        assert_eq!(old.language, i18n::Language::System);
        assert_eq!(old.slideshow_seconds, 1);
        assert_eq!(old.sort, SortOrder::Size);
        assert!(old.prefetch);
        assert_eq!(old.memory_limit_mib, 0);
        assert!(!old.compare_on_open);
        fs::write(&path, br#"{"memory_limit_mib":1}"#).unwrap();
        assert_eq!(Settings::read(&path).unwrap().memory_limit_mib, 128);
        fs::write(&path, b"broken JSON").unwrap();
        assert!(Settings::read(&path).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"broken JSON");
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn old_files_gain_new_default_keys_once() {
        use crate::bindings::Shortcut;
        let directory =
            std::env::temp_dir().join(format!("nagame-settings-keys-{}", std::process::id()));
        fs::create_dir_all(&directory).unwrap();
        let path = directory.join("settings.json");
        let read = |json: &str| {
            fs::write(&path, json).unwrap();
            let settings = Settings::read(&path).unwrap();
            // 読み込みだけではファイルを書き換えない。
            assert_eq!(fs::read_to_string(&path).unwrap(), json);
            settings
        };
        // 版の項目が無い古いファイルには、増えた操作の初期キーを補う。
        let old = read(r#"{"shortcuts":{"q":"rotate","left":"previous"}}"#);
        assert_eq!(old.shortcuts.get("c"), Some(&Shortcut::Compare));
        assert_eq!(old.shortcuts.get("q"), Some(&Shortcut::Rotate));
        assert_eq!(old.shortcuts.len(), 3);
        assert_eq!(old.shortcut_defaults, SHORTCUT_DEFAULTS);
        // 初期キーを別の操作に使っていれば、そのままにする。
        let taken = read(r#"{"shortcuts":{"c":"copy_image"}}"#);
        assert_eq!(taken.shortcuts.get("c"), Some(&Shortcut::CopyImage));
        assert!(!taken.shortcuts.values().any(|a| *a == Shortcut::Compare));
        assert_eq!(taken.shortcut_defaults, SHORTCUT_DEFAULTS);
        // 別のキーへ割り当て済みなら、初期キーを足さない。
        let moved = read(r#"{"shortcuts":{"x":"compare"}}"#);
        assert_eq!(moved.shortcuts.len(), 1);
        // 補った後に利用者が割り当てを外したファイルには、補い直さない。
        let removed = read(r#"{"shortcuts":{"q":"rotate"},"shortcut_defaults":1}"#);
        assert!(!removed.shortcuts.contains_key("c"));
        // 割り当ての項目が無いファイルは、初期の割り当て全体になる。
        let empty = read("{}");
        assert_eq!(empty, Settings::default());
        // 保存すると版が残り、次の読み込みでも同じ割り当てになる。
        old.save(&path).unwrap();
        assert_eq!(Settings::read(&path).unwrap(), old);
        fs::remove_dir_all(directory).unwrap();
    }
}

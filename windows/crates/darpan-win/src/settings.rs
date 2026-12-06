//! Persistent local settings, per-computer viewer preferences, and Windows theme/OS queries.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use darpan_core::display::ViewerPrefs;
use darpan_core::protocol::ComputerLabel;
use darpan_core::update::WindowsVersion;
use serde::{Deserialize, Serialize};
use windows::core::PCWSTR;
use windows::Win32::System::Registry::{
    RegGetValueW, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_RT_REG_SZ,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NetworkMode {
    Tailnet,
    System,
}

impl Default for NetworkMode {
    fn default() -> Self {
        Self::Tailnet
    }
}

impl NetworkMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tailnet => "tailnet",
            Self::System => "system",
        }
    }

    pub fn from_str_name(s: &str) -> Option<Self> {
        match s {
            "tailnet" => Some(Self::Tailnet),
            "system" => Some(Self::System),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ComputerPrefs {
    pub name: Option<String>,
    pub emoji: Option<String>,
    pub last_connected_ms: u64,
    pub viewer: ViewerPrefs,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub network: NetworkMode,
    pub computers: BTreeMap<String, ComputerPrefs>,
    pub last_update_check_secs: f64,
    pub last_update_failed: bool,
}

pub fn app_data_dir() -> PathBuf {
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        if !local.is_empty() {
            return PathBuf::from(local).join("Darpan");
        }
    }
    std::env::temp_dir().join("Darpan")
}

pub fn settings_path() -> PathBuf {
    app_data_dir().join("settings.json")
}

impl Settings {
    pub fn load() -> Self {
        let path = settings_path();
        let Ok(bytes) = fs::read(&path) else {
            return Self::default();
        };
        let mut s: Self = serde_json::from_slice(&bytes).unwrap_or_default();
        for prefs in s.computers.values_mut() {
            prefs.viewer = prefs.viewer.clone().sanitized();
        }
        s
    }

    pub fn save(&self) {
        let dir = app_data_dir();
        if fs::create_dir_all(&dir).is_err() {
            return;
        }
        let Ok(json) = serde_json::to_vec_pretty(self) else {
            return;
        };
        let path = settings_path();
        let tmp = path.with_extension("json.tmp");
        if fs::write(&tmp, &json).is_ok() {
            let _ = fs::remove_file(&path);
            let _ = fs::rename(&tmp, &path);
        }
    }

    pub fn viewer_prefs(&self, origin: &str) -> ViewerPrefs {
        self.computers
            .get(origin)
            .map(|c| c.viewer.clone().sanitized())
            .unwrap_or_default()
    }

    pub fn set_viewer_prefs(&mut self, origin: &str, prefs: ViewerPrefs) {
        let entry = self.computers.entry(origin.to_string()).or_default();
        entry.viewer = prefs.sanitized();
        self.save();
    }

    pub fn touch_connected(&mut self, origin: &str, now_ms: u64) {
        let entry = self.computers.entry(origin.to_string()).or_default();
        entry.last_connected_ms = now_ms;
        self.save();
    }

    pub fn rename_computer(&mut self, origin: &str, name: &str, emoji: &str) {
        let entry = self.computers.entry(origin.to_string()).or_default();
        entry.name = ComputerLabel::name(name);
        entry.emoji = ComputerLabel::emoji(emoji);
        self.save();
    }

    pub fn computer_title(&self, origin: &str, fallback: &str) -> String {
        if let Some(c) = self.computers.get(origin) {
            ComputerLabel::title(c.name.as_deref(), c.emoji.as_deref(), fallback)
        } else {
            fallback.to_string()
        }
    }
}

fn wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn read_reg_dword(root: windows::Win32::System::Registry::HKEY, subkey: &str, value: &str) -> Option<u32> {
    let sub = wide_null(subkey);
    let val = wide_null(value);
    let mut data: u32 = 0;
    let mut size = std::mem::size_of::<u32>() as u32;
    let status = unsafe {
        RegGetValueW(
            root,
            PCWSTR(sub.as_ptr()),
            PCWSTR(val.as_ptr()),
            RRF_RT_REG_DWORD,
            None,
            Some((&mut data as *mut u32).cast()),
            Some(&mut size),
        )
    };
    if status.is_ok() {
        Some(data)
    } else {
        None
    }
}

fn read_reg_string(root: windows::Win32::System::Registry::HKEY, subkey: &str, value: &str) -> Option<String> {
    let sub = wide_null(subkey);
    let val = wide_null(value);
    let mut size: u32 = 0;
    let status = unsafe {
        RegGetValueW(
            root,
            PCWSTR(sub.as_ptr()),
            PCWSTR(val.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut size),
        )
    };
    if status.is_err() || size < 2 {
        return None;
    }
    let mut buf = vec![0u16; (size as usize).div_ceil(2)];
    let status = unsafe {
        RegGetValueW(
            root,
            PCWSTR(sub.as_ptr()),
            PCWSTR(val.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    if status.is_err() {
        return None;
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..len]))
}

/// Detects the user's Windows app theme (`"light"` or `"dark"`).
pub fn detect_windows_theme() -> &'static str {
    let light = read_reg_dword(
        HKEY_CURRENT_USER,
        r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize",
        "AppsUseLightTheme",
    );
    if light == Some(1) {
        "light"
    } else {
        "dark"
    }
}

/// Returns the true Windows OS version `(major, minor, build)` from the registry.
pub fn windows_os_version() -> WindowsVersion {
    let key = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";
    let major = read_reg_dword(HKEY_LOCAL_MACHINE, key, "CurrentMajorVersionNumber").unwrap_or(10);
    let minor = read_reg_dword(HKEY_LOCAL_MACHINE, key, "CurrentMinorVersionNumber").unwrap_or(0);
    let build = read_reg_string(HKEY_LOCAL_MACHINE, key, "CurrentBuildNumber")
        .and_then(|s| s.trim().parse::<u32>().ok())
        .unwrap_or(19041);
    WindowsVersion::new(major, minor, build)
}

pub fn local_computer_name() -> String {
    std::env::var("COMPUTERNAME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "darpan-windows".to_string())
}

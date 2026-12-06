//! Multi-monitor & discrete display mode enumeration (`EnumDisplayDevicesW` /
//! `EnumDisplaySettingsExW`), temporary resolution switches (`ChangeDisplaySettingsExW` with
//! `CDS_FULLSCREEN`), and crash-safe `%LOCALAPPDATA%\Darpan\screen.json` restore (`#87 §4.5`).

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::input::Rect;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonitorDesc {
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    pub primary: bool,
    pub refresh_hz: u32,
    pub bpp: u32,
}

impl MonitorDesc {
    pub fn rect(&self) -> Rect {
        Rect {
            x: self.x,
            y: self.y,
            w: self.w as i32,
            h: self.h as i32,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SavedOriginalMode {
    device: String,
    w: u32,
    h: u32,
    refresh_hz: u32,
    bpp: u32,
}

/// Manages active Windows displays, discrete mode switches, and crash-safe restore.
#[derive(Debug)]
pub struct DisplayManager {
    synthetic: bool,
    synthetic_size: (u32, u32),
    state_path: PathBuf,
    monitors: Vec<MonitorDesc>,
    native_modes: std::collections::HashMap<String, (u32, u32, u32, u32)>,
    /// Tracks original modes for every modified monitor so multi-monitor switches never leak.
    changed_devices: std::collections::HashMap<String, SavedOriginalMode>,
}

impl DisplayManager {
    pub fn new(synthetic: bool, synthetic_size: (u32, u32), state_path: PathBuf) -> Self {
        let mut mgr = Self {
            synthetic,
            synthetic_size,
            state_path,
            monitors: Vec::new(),
            native_modes: std::collections::HashMap::new(),
            changed_devices: std::collections::HashMap::new(),
        };
        mgr.recover_crashed_mode();
        mgr.refresh();
        mgr
    }

    /// Restores any mode(s) left behind by an abrupt crash on a previous run.
    fn recover_crashed_mode(&mut self) {
        if self.synthetic {
            return;
        }
        let Ok(bytes) = fs::read(&self.state_path) else {
            return;
        };
        if let Ok(list) = serde_json::from_slice::<Vec<SavedOriginalMode>>(&bytes) {
            for saved in list {
                let _ = apply_windows_mode(
                    &saved.device,
                    saved.w,
                    saved.h,
                    saved.refresh_hz,
                    saved.bpp,
                );
            }
        } else if let Ok(saved) = serde_json::from_slice::<SavedOriginalMode>(&bytes) {
            let _ = apply_windows_mode(
                &saved.device,
                saved.w,
                saved.h,
                saved.refresh_hz,
                saved.bpp,
            );
        }
        let _ = fs::remove_file(&self.state_path);
    }

    pub fn refresh(&mut self) {
        self.monitors = if self.synthetic {
            vec![MonitorDesc {
                name: r"\\.\DISPLAY1".to_string(),
                x: 0,
                y: 0,
                w: self.synthetic_size.0,
                h: self.synthetic_size.1,
                primary: true,
                refresh_hz: 60,
                bpp: 32,
            }]
        } else {
            let list = enumerate_os_monitors();
            if list.is_empty() {
                vec![MonitorDesc {
                    name: r"\\.\DISPLAY1".to_string(),
                    x: 0,
                    y: 0,
                    w: self.synthetic_size.0,
                    h: self.synthetic_size.1,
                    primary: true,
                    refresh_hz: 60,
                    bpp: 32,
                }]
            } else {
                list
            }
        };
        for m in &self.monitors {
            self.native_modes
                .entry(m.name.clone())
                .or_insert((m.w, m.h, m.refresh_hz, m.bpp));
        }
    }

    pub fn monitors(&self) -> &[MonitorDesc] {
        &self.monitors
    }

    pub fn primary_name(&self) -> String {
        self.monitors
            .iter()
            .find(|m| m.primary)
            .or_else(|| self.monitors.first())
            .map(|m| m.name.clone())
            .unwrap_or_else(|| r"\\.\DISPLAY1".to_string())
    }

    /// Resolves a monitor selection (`"all"` or a `DeviceName`) into `(canonical_name, Rect)`.
    pub fn resolve_selection(&self, requested: &str) -> (String, Rect) {
        if requested == "all" {
            let mut min_x = i32::MAX;
            let mut min_y = i32::MAX;
            let mut max_x = i32::MIN;
            let mut max_y = i32::MIN;
            for m in &self.monitors {
                min_x = min_x.min(m.x);
                min_y = min_y.min(m.y);
                max_x = max_x.max(m.x + m.w as i32);
                max_y = max_y.max(m.y + m.h as i32);
            }
            if min_x < max_x && min_y < max_y {
                return (
                    "all".to_string(),
                    Rect {
                        x: min_x,
                        y: min_y,
                        w: max_x - min_x,
                        h: max_y - min_y,
                    },
                );
            }
        }
        if let Some(m) = self.monitors.iter().find(|m| m.name == requested) {
            return (m.name.clone(), m.rect());
        }
        let m = self
            .monitors
            .iter()
            .find(|m| m.primary)
            .or_else(|| self.monitors.first());
        match m {
            Some(mon) => (mon.name.clone(), mon.rect()),
            None => (
                r"\\.\DISPLAY1".to_string(),
                Rect {
                    x: 0,
                    y: 0,
                    w: self.synthetic_size.0 as i32,
                    h: self.synthetic_size.1 as i32,
                },
            ),
        }
    }

    /// Returns discrete `[w, h]` modes available for `device_name`, highest first.
    pub fn modes_for(&self, device_name: &str) -> Vec<[u32; 2]> {
        let target = self
            .monitors
            .iter()
            .find(|m| m.name == device_name)
            .or_else(|| self.monitors.iter().find(|m| m.primary))
            .or_else(|| self.monitors.first());
        let Some(mon) = target else {
            return vec![[self.synthetic_size.0, self.synthetic_size.1]];
        };
        if self.synthetic {
            let mut set = BTreeSet::new();
            set.insert((mon.w, mon.h));
            if mon.w >= 1920 && mon.h >= 1080 {
                set.insert((1920, 1080));
            }
            set.insert((1280, 720));
            let mut list: Vec<[u32; 2]> = set.into_iter().map(|(w, h)| [w, h]).collect();
            list.sort_by(|a, b| (b[0] * b[1]).cmp(&(a[0] * a[1])).then(b[0].cmp(&a[0])));
            return list;
        }
        let mut list = enumerate_os_modes(&mon.name, mon.bpp);
        if list.is_empty() {
            list.push([mon.w, mon.h]);
        }
        list
    }

    /// Builds a `PROTOCOL.md` §8 `modes` message for a session currently viewing `selected_monitor`.
    /// Omits `fit_scales` per `#81 §2` (no arbitrary VDD custom scaling in v1).
    pub fn modes_message(&self, selected_monitor: &str) -> Value {
        let target = if selected_monitor == "all" {
            self.monitors
                .iter()
                .find(|m| m.primary)
                .or_else(|| self.monitors.first())
        } else {
            self.monitors
                .iter()
                .find(|m| m.name == selected_monitor)
                .or_else(|| self.monitors.iter().find(|m| m.primary))
        };
        let output = target
            .map(|m| m.name.clone())
            .unwrap_or_else(|| r"\\.\DISPLAY1".to_string());
        let (_, view_rect) = self.resolve_selection(selected_monitor);
        let current = [view_rect.w.max(1) as u32, view_rect.h.max(1) as u32];
        let native = self
            .native_modes
            .get(&output)
            .map(|&(w, h, _, _)| [w, h])
            .unwrap_or(current);
        let modes = self.modes_for(&output);
        let monitors_json: Vec<Value> = self
            .monitors
            .iter()
            .map(|m| {
                json!({
                    "name": m.name,
                    "x": m.x,
                    "y": m.y,
                    "w": m.w,
                    "h": m.h,
                    "primary": m.primary,
                })
            })
            .collect();
        json!({
            "t": "modes",
            "output": output,
            "current": current,
            "native": native,
            "modes": modes,
            "changed": !self.changed_devices.is_empty(),
            "monitors": monitors_json,
            "monitor": selected_monitor,
        })
    }

    /// Switches `selected_monitor` to a discrete `[w, h]` mode (temporary `CDS_FULLSCREEN`).
    pub fn set_mode(&mut self, selected_monitor: &str, w: u32, h: u32) -> Result<bool, String> {
        let dev = if selected_monitor == "all" {
            self.primary_name()
        } else {
            selected_monitor.to_string()
        };
        let avail = self.modes_for(&dev);
        if !avail.contains(&[w, h]) {
            return Err(format!("mode {w}x{h} not supported on {dev}"));
        }
        let Some(&(nw, nh, nhz, nbpp)) = self.native_modes.get(&dev) else {
            return Err("unknown display device".into());
        };
        let orig = SavedOriginalMode {
            device: dev.clone(),
            w: nw,
            h: nh,
            refresh_hz: nhz,
            bpp: nbpp,
        };
        if self.synthetic {
            if let Some(m) = self.monitors.iter_mut().find(|m| m.name == dev) {
                m.w = w;
                m.h = h;
            }
            self.changed_devices.entry(dev).or_insert(orig);
            return Ok(true);
        }
        // Apply BEFORE persisting screen.json so a rejected/failed switch leaves no stale file.
        apply_windows_mode(&dev, w, h, nhz, nbpp)?;
        self.changed_devices.entry(dev).or_insert(orig);
        let list: Vec<&SavedOriginalMode> = self.changed_devices.values().collect();
        if let Ok(bytes) = serde_json::to_vec(&list) {
            let _ = crate::auth::write_private_file(&self.state_path, &bytes);
        }
        self.refresh();
        Ok(true)
    }

    /// Restores the original display mode for every modified monitor (called on
    /// `{"t":"res","native":true}`, 10 s after last watcher leaves, or 5 min after `stop`).
    pub fn restore_native(&mut self) -> bool {
        if self.changed_devices.is_empty() {
            return false;
        }
        let changed: Vec<SavedOriginalMode> = self.changed_devices.drain().map(|(_, v)| v).collect();
        for saved in changed {
            if self.synthetic {
                if let Some(m) = self.monitors.iter_mut().find(|m| m.name == saved.device) {
                    m.w = saved.w;
                    m.h = saved.h;
                }
            } else {
                let _ = apply_windows_mode(
                    &saved.device,
                    saved.w,
                    saved.h,
                    saved.refresh_hz,
                    saved.bpp,
                );
            }
        }
        if !self.synthetic {
            self.refresh();
        }
        let _ = fs::remove_file(&self.state_path);
        true
    }
}

#[cfg(windows)]
fn enumerate_os_monitors() -> Vec<MonitorDesc> {
    use windows::Win32::Graphics::Gdi::{
        EnumDisplayDevicesW, EnumDisplaySettingsExW, DEVMODEW, DISPLAY_DEVICEW,
        DISPLAY_DEVICE_ATTACHED_TO_DESKTOP, DISPLAY_DEVICE_PRIMARY_DEVICE,
        ENUM_CURRENT_SETTINGS, ENUM_DISPLAY_SETTINGS_FLAGS,
    };
    use windows_core::PCWSTR;

    let mut out = Vec::new();
    let mut idx = 0u32;
    loop {
        let mut dd = DISPLAY_DEVICEW {
            cb: core::mem::size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        if !unsafe { EnumDisplayDevicesW(PCWSTR::null(), idx, &mut dd, 0) }.as_bool() {
            break;
        }
        idx += 1;
        if (dd.StateFlags & DISPLAY_DEVICE_ATTACHED_TO_DESKTOP).0 == 0 {
            continue;
        }
        let len = dd
            .DeviceName
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(dd.DeviceName.len());
        let name = String::from_utf16_lossy(&dd.DeviceName[..len]);
        let mut dm = DEVMODEW {
            dmSize: core::mem::size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        if !unsafe {
            EnumDisplaySettingsExW(
                PCWSTR(dd.DeviceName.as_ptr()),
                ENUM_CURRENT_SETTINGS,
                &mut dm,
                ENUM_DISPLAY_SETTINGS_FLAGS(0),
            )
        }
        .as_bool()
        {
            continue;
        }
        let pos = unsafe { dm.Anonymous1.Anonymous2.dmPosition };
        let primary = (dd.StateFlags & DISPLAY_DEVICE_PRIMARY_DEVICE).0 != 0;
        out.push(MonitorDesc {
            name,
            x: pos.x,
            y: pos.y,
            w: dm.dmPelsWidth.max(1),
            h: dm.dmPelsHeight.max(1),
            primary,
            refresh_hz: dm.dmDisplayFrequency.max(30),
            bpp: dm.dmBitsPerPel.max(32),
        });
    }
    out
}

#[cfg(not(windows))]
fn enumerate_os_monitors() -> Vec<MonitorDesc> {
    Vec::new()
}

#[cfg(windows)]
fn enumerate_os_modes(device: &str, target_bpp: u32) -> Vec<[u32; 2]> {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Graphics::Gdi::{
        EnumDisplaySettingsExW, DEVMODEW, ENUM_DISPLAY_SETTINGS_FLAGS, ENUM_DISPLAY_SETTINGS_MODE,
    };
    use windows_core::PCWSTR;

    let mut wide: Vec<u16> = std::ffi::OsStr::new(device).encode_wide().collect();
    wide.push(0);
    let mut set = BTreeSet::new();
    let mut idx = 0u32;
    loop {
        let mut dm = DEVMODEW {
            dmSize: core::mem::size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        if !unsafe {
            EnumDisplaySettingsExW(
                PCWSTR(wide.as_ptr()),
                ENUM_DISPLAY_SETTINGS_MODE(idx),
                &mut dm,
                ENUM_DISPLAY_SETTINGS_FLAGS(0),
            )
        }
        .as_bool()
        {
            break;
        }
        idx += 1;
        if dm.dmBitsPerPel >= target_bpp.min(32) && dm.dmPelsWidth >= 640 && dm.dmPelsHeight >= 480 {
            set.insert((dm.dmPelsWidth, dm.dmPelsHeight));
        }
    }
    let mut list: Vec<[u32; 2]> = set.into_iter().map(|(w, h)| [w, h]).collect();
    list.sort_by(|a, b| (b[0] * b[1]).cmp(&(a[0] * a[1])).then(b[0].cmp(&a[0])));
    list
}

#[cfg(not(windows))]
fn enumerate_os_modes(_device: &str, _target_bpp: u32) -> Vec<[u32; 2]> {
    Vec::new()
}

#[cfg(windows)]
fn apply_windows_mode(
    device: &str,
    w: u32,
    h: u32,
    refresh_hz: u32,
    bpp: u32,
) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Graphics::Gdi::{
        ChangeDisplaySettingsExW, CDS_FULLSCREEN, CDS_TEST, DEVMODEW, DISP_CHANGE_SUCCESSFUL,
        DM_BITSPERPEL, DM_DISPLAYFREQUENCY, DM_PELSWIDTH, DM_PELSHEIGHT,
    };
    use windows_core::PCWSTR;

    let mut wide: Vec<u16> = std::ffi::OsStr::new(device).encode_wide().collect();
    wide.push(0);
    let mut dm = DEVMODEW {
        dmSize: core::mem::size_of::<DEVMODEW>() as u16,
        dmPelsWidth: w,
        dmPelsHeight: h,
        dmBitsPerPel: bpp,
        dmDisplayFrequency: refresh_hz,
        dmFields: DM_PELSWIDTH | DM_PELSHEIGHT | DM_BITSPERPEL | DM_DISPLAYFREQUENCY,
        ..Default::default()
    };
    let test = unsafe {
        ChangeDisplaySettingsExW(PCWSTR(wide.as_ptr()), Some(&dm), None, CDS_TEST, None)
    };
    if test != DISP_CHANGE_SUCCESSFUL {
        // Retry without pinning frequency in case target resolution uses a different refresh rate.
        dm.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_BITSPERPEL;
        let test2 = unsafe {
            ChangeDisplaySettingsExW(PCWSTR(wide.as_ptr()), Some(&dm), None, CDS_TEST, None)
        };
        if test2 != DISP_CHANGE_SUCCESSFUL {
            return Err(format!("CDS_TEST rejected {w}x{h} ({test2:?})"));
        }
    }
    let res = unsafe {
        ChangeDisplaySettingsExW(PCWSTR(wide.as_ptr()), Some(&dm), None, CDS_FULLSCREEN, None)
    };
    if res != DISP_CHANGE_SUCCESSFUL {
        return Err(format!("ChangeDisplaySettingsExW failed ({res:?})"));
    }
    Ok(())
}

#[cfg(not(windows))]
fn apply_windows_mode(
    _device: &str,
    _w: u32,
    _h: u32,
    _refresh_hz: u32,
    _bpp: u32,
) -> Result<(), String> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synthetic_modes_message_omits_fit_scales_and_switches_modes() {
        let state = std::env::temp_dir().join("darpan-host-test-screen.json");
        let mut mgr = DisplayManager::new(true, (1920, 1080), state);
        let msg = mgr.modes_message(r"\\.\DISPLAY1");
        assert_eq!(msg["t"], "modes");
        assert_eq!(msg["current"], json!([1920, 1080]));
        assert!(msg.get("fit_scales").is_none());
        assert_eq!(msg["changed"], false);

        assert!(mgr.set_mode(r"\\.\DISPLAY1", 1280, 720).unwrap());
        let msg2 = mgr.modes_message(r"\\.\DISPLAY1");
        assert_eq!(msg2["current"], json!([1280, 720]));
        assert_eq!(msg2["changed"], true);

        assert!(mgr.restore_native());
        let msg3 = mgr.modes_message(r"\\.\DISPLAY1");
        assert_eq!(msg3["current"], json!([1920, 1080]));
        assert_eq!(msg3["changed"], false);
    }
}

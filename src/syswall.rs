//! Sets the map as the primary monitor's static Windows wallpaper, so startup shows the same picture.
//! The user's own wallpaper is remembered in `original_wallpaper.txt` and put back by `restore`.
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use std::sync::Mutex;

use windows::core::{HSTRING, PCWSTR, PWSTR};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL, COINIT_APARTMENTTHREADED};
use windows::Win32::UI::Shell::{DesktopWallpaper, IDesktopWallpaper};

use crate::settings::data_dir;

/// Serialises syncs and restores; holds the hash of the last picture set.
static LOCK: Mutex<u64> = Mutex::new(0);
/// Cleared on exit or opt-out, so a queued sync cannot undo a restore.
static ENABLED: AtomicBool = AtomicBool::new(false);
/// Syncs started and not yet finished.
static PENDING: AtomicUsize = AtomicUsize::new(0);

const ORIGINAL: &str = "original_wallpaper.txt";
/// Alternated: Windows may ignore setting the path it already shows.
const NAMES: [&str; 2] = ["wallpaper-a.png", "wallpaper-b.png"];

pub fn set_enabled(on: bool) {
    ENABLED.store(on, Ordering::SeqCst);
}

/// Make `img` (primary monitor size) the Windows wallpaper there, on a background thread.
pub fn sync(img: image::RgbaImage) {
    PENDING.fetch_add(1, Ordering::SeqCst);
    std::thread::spawn(move || {
        crate::desktop::background_thread();
        let mut last = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let hash = fnv(img.as_raw()) ^ (img.width() as u64) << 32 ^ img.height() as u64;
        if ENABLED.load(Ordering::SeqCst) && *last != hash {
            match with_wallpaper(|dw, mon| set_image(dw, mon, &img)) {
                Some(Ok(path)) => {
                    *last = hash;
                    crate::log(&format!("windows wallpaper set to {}", path.display()));
                }
                Some(Err(e)) => crate::log(&format!("could not set the windows wallpaper: {e:#}")),
                None => crate::log("could not reach the windows wallpaper settings"),
            }
        }
        PENDING.fetch_sub(1, Ordering::SeqCst);
    });
}

/// Wait (blocking, up to `timeout`) for syncs already started, so the latest map is the one kept.
pub fn wait_idle(timeout: Duration) {
    let t0 = Instant::now();
    while PENDING.load(Ordering::SeqCst) > 0 && t0.elapsed() < timeout {
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Put the user's own wallpaper back (blocking). True when the wallpaper changed.
pub fn restore() -> bool {
    let mut last = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let saved = data_dir().join(ORIGINAL);
    let Ok(original) = std::fs::read_to_string(&saved) else { return false };
    let original = original.trim().to_string();
    let done = with_wallpaper(|dw, mon| unsafe {
        let ours = is_ours(&get(dw, mon).unwrap_or_default());
        if ours {
            dw.SetWallpaper(mon, &HSTRING::from(original.as_str()))?;
        }
        Ok::<_, windows::core::Error>(ours)
    });
    match done {
        Some(Ok(changed)) => {
            let _ = std::fs::remove_file(&saved);
            *last = 0;
            crate::log(&format!("windows wallpaper restored to {original:?}"));
            changed
        }
        Some(Err(e)) => {
            crate::log(&format!("could not restore the windows wallpaper: {e}"));
            false
        }
        None => {
            crate::log("could not reach the windows wallpaper settings");
            false
        }
    }
}

fn set_image(dw: &IDesktopWallpaper, mon: PCWSTR, img: &image::RgbaImage) -> anyhow::Result<PathBuf> {
    let dir = data_dir();
    std::fs::create_dir_all(&dir)?;
    let current = unsafe { get(dw, mon) }.unwrap_or_default();
    if !is_ours(&current) {
        // the user's own wallpaper; an empty path is a solid colour
        std::fs::write(dir.join(ORIGINAL), &current)?;
    }
    let name = if current.to_lowercase().ends_with(NAMES[0]) { NAMES[1] } else { NAMES[0] };
    let path = dir.join(name);
    img.save(&path)?;
    unsafe { dw.SetWallpaper(mon, &HSTRING::from(path.as_os_str()))? };
    Ok(path)
}

fn is_ours(path: &str) -> bool {
    let low = |p: &Path| p.to_string_lossy().to_lowercase();
    NAMES.iter().any(|n| path.to_lowercase() == low(&data_dir().join(n)))
}

unsafe fn get(dw: &IDesktopWallpaper, mon: PCWSTR) -> Option<String> {
    unsafe {
        let p = dw.GetWallpaper(mon).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const _));
        s
    }
}

/// Run `f` with the wallpaper interface and the primary monitor's id; `None` if either is unavailable.
fn with_wallpaper<R>(f: impl FnOnce(&IDesktopWallpaper, PCWSTR) -> R) -> Option<R> {
    unsafe {
        let inited = CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok();
        let out = (|| {
            let dw: IDesktopWallpaper = CoCreateInstance(&DesktopWallpaper, None, CLSCTX_ALL).ok()?;
            let primary = crate::desktop::primary_rect();
            let mut found: Option<PWSTR> = None;
            for i in 0..dw.GetMonitorDevicePathCount().ok()? {
                let Ok(id) = dw.GetMonitorDevicePathAt(i) else { continue };
                if found.is_none() && dw.GetMonitorRECT(PCWSTR(id.0)).is_ok_and(|r| r == primary) {
                    found = Some(id);
                } else {
                    CoTaskMemFree(Some(id.0 as *const _));
                }
            }
            let id = found?;
            let r = f(&dw, PCWSTR(id.0));
            CoTaskMemFree(Some(id.0 as *const _));
            Some(r)
        })();
        if inited {
            CoUninitialize();
        }
        out
    }
}

/// FNV-1a over every 61st byte: enough to tell two maps apart, cheap on 4K.
fn fnv(b: &[u8]) -> u64 {
    b.iter().step_by(61).fold(0xcbf29ce484222325u64, |h, &x| (h ^ x as u64).wrapping_mul(0x100000001b3))
}

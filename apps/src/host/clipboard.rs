//! Clipboard shared between Windows and Android (text): copy on one side, paste on the other.
//!
//! Each side's text is remembered when it is carried across, so the change notification that
//! the copy itself causes on the other side is recognised as an echo and not sent back.

use std::sync::Mutex;

use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND};
use windows::Win32::System::DataExchange::{
    AddClipboardFormatListener, CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable,
    OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock};
use windows::Win32::System::Ole::CF_UNICODETEXT;

/// Larger copies (whole documents) stay on their side.
const MAX_CHARS: usize = 1 << 20;

#[derive(Default)]
struct Sync {
    /// Text known to be on Windows' clipboard.
    windows: Option<String>,
    /// Text known to be on Android's clipboard.
    android: Option<String>,
}

static STATE: Mutex<Sync> = Mutex::new(Sync { windows: None, android: None });
static ENABLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Sharing on or off (off: nothing crosses, and nothing is remembered).
pub fn set_enabled(on: bool) {
    ENABLED.store(on, std::sync::atomic::Ordering::SeqCst);
}

fn enabled() -> bool {
    ENABLED.load(std::sync::atomic::Ordering::SeqCst)
}

impl Sync {
    /// Windows' clipboard now holds `text`: returns it if Android should get it.
    fn windows_changed(&mut self, text: String) -> Option<String> {
        if self.windows.as_deref() == Some(text.as_str()) {
            return None; // our own copy from Android
        }
        self.windows = Some(text.clone());
        if self.android.as_deref() == Some(text.as_str()) {
            return None;
        }
        self.android = Some(text.clone());
        Some(text)
    }

    /// Android's clipboard now holds `text`: returns it if Windows should get it.
    fn android_changed(&mut self, text: String) -> Option<String> {
        if self.android.as_deref() == Some(text.as_str()) {
            return None; // our own copy from Windows
        }
        self.android = Some(text.clone());
        if self.windows.as_deref() == Some(text.as_str()) {
            return None;
        }
        self.windows = Some(text.clone());
        Some(text)
    }
}

/// Asks Windows to tell `hwnd` (`WM_CLIPBOARDUPDATE`) whenever the clipboard changes.
pub fn listen(hwnd: HWND) {
    unsafe {
        if let Err(e) = AddClipboardFormatListener(hwnd) {
            crate::warn!("clipboard listener: {e}");
        }
    }
}

/// Windows' clipboard changed (UI thread): the text Android should get, if any.
pub fn on_windows_change() -> Option<String> {
    if !enabled() {
        return None;
    }
    let text = read_windows()?;
    STATE.lock().unwrap().windows_changed(text)
}

/// A phone that just started may hold anything (a full boot starts empty): forget what Android
/// was known to have, so Windows' current text is offered again.
pub fn forget_android() {
    STATE.lock().unwrap().android = None;
}

/// Android's clipboard changed: puts the text on Windows' clipboard (UI thread).
pub fn on_android_change(text: String) {
    if !enabled() || text.is_empty() || text.chars().count() > MAX_CHARS {
        return;
    }
    let Some(owner) = super::ui::controller() else { return };
    if let Some(text) = STATE.lock().unwrap().android_changed(text) {
        write_windows(&text, owner);
    }
}

/// Windows' current text, if Android doesn't have it (when the phone starts, or sharing is
/// turned on): Windows' newest copy wins.
pub fn windows_text_for_android() -> Option<String> {
    if !enabled() {
        return None;
    }
    let text = read_windows()?;
    let mut s = STATE.lock().unwrap();
    s.windows = Some(text.clone());
    if s.android.as_deref() == Some(text.as_str()) {
        return None;
    }
    s.android = Some(text.clone());
    Some(text)
}

/// Opens the clipboard, retrying briefly while another program has it open.
fn open(owner: Option<HWND>) -> bool {
    for _ in 0..10 {
        if unsafe { OpenClipboard(owner) }.is_ok() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    false
}

fn read_windows() -> Option<String> {
    unsafe {
        IsClipboardFormatAvailable(CF_UNICODETEXT.0 as u32).ok()?;
        if !open(None) {
            return None;
        }
        let text = (|| {
            let h = HGLOBAL(GetClipboardData(CF_UNICODETEXT.0 as u32).ok()?.0);
            let p = GlobalLock(h) as *const u16;
            if p.is_null() {
                return None;
            }
            let units = std::slice::from_raw_parts(p, GlobalSize(h) / 2);
            let len = units.iter().position(|&c| c == 0).unwrap_or(units.len());
            let text = (len <= MAX_CHARS).then(|| String::from_utf16_lossy(&units[..len]));
            let _ = GlobalUnlock(h);
            text
        })();
        let _ = CloseClipboard();
        text.filter(|t| !t.is_empty())
    }
}

fn write_windows(text: &str, owner: HWND) {
    let wide: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
    unsafe {
        let Ok(h) = GlobalAlloc(GMEM_MOVEABLE, wide.len() * 2) else { return };
        let p = GlobalLock(h) as *mut u16;
        if p.is_null() {
            let _ = GlobalFree(Some(h));
            return;
        }
        std::ptr::copy_nonoverlapping(wide.as_ptr(), p, wide.len());
        let _ = GlobalUnlock(h);
        if !open(Some(owner)) {
            let _ = GlobalFree(Some(h));
            return;
        }
        let _ = EmptyClipboard();
        // On success the clipboard owns the memory.
        if SetClipboardData(CF_UNICODETEXT.0 as u32, Some(HANDLE(h.0))).is_err() {
            let _ = GlobalFree(Some(h));
        }
        let _ = CloseClipboard();
    }
}

#[cfg(test)]
mod tests {
    use super::Sync;

    #[test]
    fn copies_cross_once_and_echoes_stop() {
        let mut s = Sync::default();
        s.android = Some("old phone text".into());
        // Copied on Windows: goes to Android once; Android's echo of it goes nowhere.
        assert_eq!(s.windows_changed("pc".into()).as_deref(), Some("pc"));
        assert_eq!(s.android_changed("pc".into()), None);
        // Copied on Android: goes to Windows once; Windows' notification for it goes nowhere.
        assert_eq!(s.android_changed("phone".into()).as_deref(), Some("phone"));
        assert_eq!(s.windows_changed("phone".into()), None);
        // The same text copied again on Windows after the phone changed it is new again.
        assert_eq!(s.android_changed("other".into()).as_deref(), Some("other"));
        assert_eq!(s.windows_changed("pc".into()).as_deref(), Some("pc"));
    }
}

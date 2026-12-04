//! Clear a copied key only while the clipboard still holds that exact key.

#[cfg(windows)]
pub(crate) fn clear_if_matches(secret: &str) {
    use std::ptr::null_mut;
    use windows_sys::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard};
    use windows_sys::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};

    const UNICODE_TEXT: u32 = 13;
    // SAFETY: one clipboard transaction holds ownership across the comparison and clear.
    // The global memory is locked for the comparison and released before EmptyClipboard.
    unsafe {
        if OpenClipboard(null_mut()) == 0 {
            return;
        }
        let handle = GetClipboardData(UNICODE_TEXT);
        if !handle.is_null() {
            let expected: Vec<_> = secret.encode_utf16().chain([0]).collect();
            if GlobalSize(handle) / 2 >= expected.len() {
                let data = GlobalLock(handle).cast::<u16>();
                if !data.is_null() {
                    let matches = std::slice::from_raw_parts(data, expected.len()) == expected;
                    GlobalUnlock(handle);
                    if matches {
                        EmptyClipboard();
                    }
                }
            }
        }
        CloseClipboard();
    }
}

#[cfg(not(windows))]
pub(crate) fn clear_if_matches(secret: &str) {
    use mdshared_ui::platform;
    if platform::clipboard_text().as_deref() == Some(secret) {
        platform::set_clipboard_text("");
    }
}

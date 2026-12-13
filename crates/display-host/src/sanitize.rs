// SPDX-License-Identifier: MIT

//! Sanitization helpers for untrusted guest Wayland text metadata.

/// Returns `true` if `ch` is a control character or Unicode bidirectional control codepoint
/// that could spoof window titles or corrupt host UI text.
#[must_use]
const fn is_disallowed_display_char(ch: char) -> bool {
    ch.is_control()
        || matches!(
            ch,
            '\u{061C}'
                | '\u{200E}'
                | '\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2066}'..='\u{2069}'
        )
}

/// Strips control characters and Unicode `BiDi` override/isolate/mark codepoints from `input`.
#[must_use]
pub fn sanitize_wayland_text(input: &str) -> String {
    input
        .chars()
        .filter(|&ch| !is_disallowed_display_char(ch))
        .collect()
}

/// Formats the default prefixed window title when a guest client has not set one.
#[must_use]
pub fn format_default_title(vm_label: &str) -> String {
    let clean_label = sanitize_wayland_text(vm_label);
    format!("[vm:{clean_label}]")
}

/// Sanitizes `raw_title` and prepends `[vm:<vm_label>]` so guest windows are visibly attributed.
#[must_use]
pub fn format_window_title(vm_label: &str, raw_title: &str) -> String {
    let clean_label = sanitize_wayland_text(vm_label);
    let clean_title = sanitize_wayland_text(raw_title);
    let trimmed = clean_title.trim();
    if trimmed.is_empty() {
        format!("[vm:{clean_label}]")
    } else {
        format!("[vm:{clean_label}] {trimmed}")
    }
}

#[cfg(test)]
mod tests {
    use super::{format_default_title, format_window_title, sanitize_wayland_text};

    #[test]
    fn strips_control_and_bidi_override_characters() {
        let dirty = "hello\x1b[31m\u{202E}spoof\u{202C}\u{2066}iso\u{2069}\u{200E}\u{200F}\u{061C}\n\r\t\0world";
        assert_eq!(sanitize_wayland_text(dirty), "hello[31mspoofisoworld");
    }

    #[test]
    fn formats_prefixed_and_default_titles() {
        assert_eq!(
            format_window_title("dev-vm", "Editor \u{202E}txt.exe"),
            "[vm:dev-vm] Editor txt.exe"
        );
        assert_eq!(format_window_title("dev-vm", "   \n\t "), "[vm:dev-vm]");
        assert_eq!(format_default_title("dev-vm"), "[vm:dev-vm]");
    }
}

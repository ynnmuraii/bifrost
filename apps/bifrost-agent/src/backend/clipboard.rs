//! The clipboard vocabulary the agent shares with the session loop and the platform
//! backends: what a local change is, and the receipt an apply produces.
//!
//! Nothing here opens a clipboard, reads a selection or logs a payload: this module is
//! the types only, and the adapters own the platform work.

use std::future::Future;

/// Text-only adapters reject images rather than reinterpreting their bytes as text.
///
/// The refusal text is the one `platform_wayland::selection::TEXT_ONLY_IMAGE_REFUSAL` uses for
/// the portal route, so a refusal reads identically whichever layer produced it.
pub(super) fn text_clipboard_content(
    content: Option<clipboard::ClipboardContent>,
) -> Result<Option<String>, String> {
    match content {
        None => Ok(None),
        Some(clipboard::ClipboardContent::Text(text)) => Ok(Some(text)),
        Some(clipboard::ClipboardContent::Image { .. }) => Err(
            "CLIPBOARD_UNSUPPORTED: this clipboard route carries text only; PNG images are \
             Windows/X11/KDE data-control only"
                .to_owned(),
        ),
    }
}

/// A local clipboard change the user made (KVM-041/043, ADR-008).
///
/// Nothing here is logged: sizes and marker names only, never the text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardChange {
    /// The content now on the local CLIPBOARD selection.
    pub content: clipboard::ClipboardContent,
    /// The secret markers the platform reported for it. The decision whether it may leave
    /// the machine belongs to `clipboard::policy` on core's side of the link; the agent only
    /// reports what it saw.
    pub markers: Vec<clipboard::Marker>,
}

/// A clipboard-only operation: never borrows the input backend or the IPC link.
pub type ClipboardApplyJob =
    std::pin::Pin<Box<dyn Future<Output = Result<ClipboardApplyReceipt, String>> + Send>>;

pub enum ClipboardApplyReceipt {
    Dry(Option<String>, String),
    #[cfg(windows)]
    Win(u32),
    #[cfg(target_os = "linux")]
    X11(Option<u64>),
    #[cfg(target_os = "linux")]
    Wayland,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_only_adapter_rejects_images_and_change_debug_is_payload_free() {
        let content = clipboard::ClipboardContent::Image {
            png: b"\x89PNG\r\n\x1a\nprivate image".to_vec(),
        };
        let change = ClipboardChange {
            content,
            markers: Vec::new(),
        };
        assert!(!format!("{change:?}").contains("private"));
        // A real PNG is refused outright: the bytes are never reinterpreted as text, and the
        // refusal names the routes that may carry an image.
        let refusal = text_clipboard_content(Some(change.content)).unwrap_err();
        assert!(refusal.starts_with("CLIPBOARD_UNSUPPORTED"), "{refusal}");
        assert!(refusal.contains("text only"), "{refusal}");
        assert!(refusal.contains("data-control"), "{refusal}");
        assert!(!refusal.contains("private"), "{refusal}");
        // Text still passes, and `None` still releases the selection.
        assert_eq!(
            text_clipboard_content(Some(clipboard::ClipboardContent::Text("x".to_owned()))),
            Ok(Some("x".to_owned()))
        );
        assert_eq!(text_clipboard_content(None), Ok(None));
    }
}

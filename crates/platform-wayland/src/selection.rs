//! The selection vocabulary every Wayland clipboard route shares.
//!
//! Two routes can carry the local CLIPBOARD selection on Wayland (ADR-008):
//! `ext-data-control-v1` ([`crate::data_control`]) and `org.freedesktop.portal.Clipboard`
//! ([`crate::portal_clipboard`]). They speak different transports — a compositor protocol
//! with offers and pipes, versus D-Bus methods returning file descriptors — but they agree on
//! everything a reviewer has to trust: which MIME type is asked for, how a password
//! manager's hint is classified, and when a reading is the echo of what this node itself
//! applied.
//!
//! Those decisions live here, once, and both adapters call them. Nothing in this module
//! touches Wayland, D-Bus or a file descriptor, so it builds and tests on any host.
//!
//! # The two routes are **not** interchangeable
//!
//! The product invariant (`AGENTS.md`, «Product invariants») allows PNG carriage on
//! Windows/X11/KDE data-control only. So the vocabulary is deliberately split:
//!
//! * [`content_mime_of`] may answer an image MIME — the data-control route is allowed to
//!   carry PNG and uses it;
//! * [`text_only_payload`] and [`text_only_mime_of`] are what the portal route uses: an image
//!   payload is refused before anything is offered, and an announced image MIME is never read.
//!   Neither helper ever reinterprets image bytes as text.

use std::sync::Arc;

use clipboard::{ClipboardContent, ContentKind, Marker};

/// Preferred text MIME type.
pub const TEXT_MIME: &str = clipboard::MIME;
/// Native PNG bytes are carried unchanged.
pub const IMAGE_MIME: &str = clipboard::IMAGE_MIME;

/// The other text MIME types a selection may offer, in the order they are preferred after
/// [`TEXT_MIME`].
///
/// `UTF8_STRING` is the X11-flavoured spelling a bridged application offers; `text/plain` is
/// the polymorphic fallback, used only when nothing better is offered. Decoding still
/// requires valid UTF-8, so a Latin-1 `text/plain` payload is refused rather than mangled.
pub const TEXT_FALLBACK_MIMES: [&str; 2] = ["UTF8_STRING", "text/plain"];

/// `x-kde-passwordManagerHint`: the MIME type KDE's password managers add to a copy they made.
pub const KDE_PASSWORD_HINT: &str = "x-kde-passwordManagerHint";
/// The hint value that means "this is a secret".
pub const KDE_SECRET: &str = "secret";

/// The refusal `detail` a text-only clipboard route reports for an image payload.
///
/// The same words the agent's own text-only adapters use
/// (`apps/bifrost-agent/src/backend/clipboard.rs`), so a refusal reads identically whichever
/// layer produced it. Payload-free: a kind, never the bytes.
pub const TEXT_ONLY_IMAGE_REFUSAL: &str =
    "CLIPBOARD_UNSUPPORTED: this clipboard route carries text only; PNG images are \
     Windows/X11/KDE data-control only";

/// A file manager may also offer the path as plain text. The text route
/// must not export it when only clipboard sharing is enabled.
pub fn has_file_list(mimes: &[String]) -> bool {
    mimes.iter().any(|m| {
        clipboard::files::FILE_TYPES
            .iter()
            .any(|f| m.eq_ignore_ascii_case(f))
    })
}

/// The MIME type to ask a selection for: [`TEXT_MIME`], else the best fallback.
///
/// `None`: this selection offers no supported text MIME; PNG is chosen separately.
pub fn text_mime_of(mimes: &[String]) -> Option<&str> {
    let exact = |mime: &str| mimes.iter().find(|offered| offered.as_str() == mime);
    let ci = |mime: &str| {
        mimes
            .iter()
            .find(|offered| offered.eq_ignore_ascii_case(mime))
    };
    exact(TEXT_MIME)
        .or_else(|| ci(TEXT_MIME))
        .or_else(|| {
            TEXT_FALLBACK_MIMES
                .iter()
                .find_map(|mime| exact(mime).or_else(|| ci(mime)))
        })
        .map(String::as_str)
}

/// Text wins over PNG; unsupported selections are ignored.
pub fn content_mime_of(mimes: &[String]) -> Option<(&str, ContentKind)> {
    text_mime_of(mimes)
        .map(|mime| (mime, ContentKind::Text))
        .or_else(|| {
            mimes
                .iter()
                .find(|mime| mime.eq_ignore_ascii_case(IMAGE_MIME))
                .map(|mime| (mime.as_str(), ContentKind::Png))
        })
}

/// Whether a selection offers the KDE secret hint at all.
pub fn offers_kde_hint(mimes: &[String]) -> bool {
    mimes
        .iter()
        .any(|mime| mime.eq_ignore_ascii_case(KDE_PASSWORD_HINT))
}

/// Classifies the KDE hint's *value*, as read from the selection.
///
/// Pure: the adapter reads the value, this decides. The rule is the one
/// `platform_x11::clipboard::kde_hint_is_secret` applies to the same hint over X11, so a copy
/// is classified the same way whichever Linux backend this node runs.
pub fn kde_hint_is_secret(value: &[u8]) -> bool {
    std::str::from_utf8(value)
        .map(|text| text.trim_matches('\0').eq_ignore_ascii_case(KDE_SECRET))
        .unwrap_or(false)
}

/// The secret marker a KDE hint yields.
///
/// `value` is `None` when the hint was offered but its value could not be read (the source
/// never answered the transfer). That case is still marked: an unreadable hint is the one
/// place where precision and safety disagree, and a password leaving the machine is the worse
/// outcome (`ADR-008`: «Контент, помеченный менеджером паролей, по умолчанию не передаётся»).
pub fn kde_hint_marker(offered: bool, value: Option<&[u8]>) -> Option<Marker> {
    if !offered {
        return None;
    }
    match value {
        Some(bytes) => kde_hint_is_secret(bytes).then_some(Marker::KdeSecret),
        None => Some(Marker::KdeSecret),
    }
}

/// Why a **text-only** clipboard route refused a payload.
///
/// `org.freedesktop.portal.Clipboard` is one such route: the product invariant in `AGENTS.md`
/// allows PNG carriage on Windows/X11/KDE data-control only, so the portal route never offers
/// an image and never reinterprets image bytes as text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextOnlyRefusal {
    /// The payload is an image; this route carries text only.
    Image,
    /// The payload is over the hard limit for its kind.
    TooLarge,
}

impl TextOnlyRefusal {
    /// The refusal `detail` a text-only route reports.
    ///
    /// Payload-free, like every clipboard detail: a size or a kind, never the bytes.
    #[must_use]
    pub const fn detail(self) -> &'static str {
        match self {
            Self::Image => TEXT_ONLY_IMAGE_REFUSAL,
            Self::TooLarge => "invalid clipboard payload",
        }
    }
}

/// Whether a text-only route may offer `content`.
///
/// `Err` is a refusal the route must report **before** it advertises anything: an image
/// payload is never offered, never served and never reinterpreted as text.
pub fn text_only_payload(content: &ClipboardContent) -> Result<(), TextOnlyRefusal> {
    if content.kind() != ContentKind::Text {
        return Err(TextOnlyRefusal::Image);
    }
    if content.len() as u64 > content.kind().hard_max_bytes() {
        return Err(TextOnlyRefusal::TooLarge);
    }
    Ok(())
}

/// The MIME type a text-only route asks an announced selection for.
///
/// Text only: an announced image MIME is **not** read by such a route, so a selection that
/// offers nothing but an image yields `None` and no transfer is started at all.
#[must_use]
pub fn text_only_mime_of(mimes: &[String]) -> Option<&str> {
    text_mime_of(mimes)
}

/// The single MIME type a text-only route offers when it takes the selection.
///
/// `Err` for anything but text, so the offered list can never name an image type: the route
/// advertises exactly [`TEXT_MIME`] and refuses the payload instead.
pub fn text_only_offer_mime(content: &ClipboardContent) -> Result<&'static str, TextOnlyRefusal> {
    text_only_payload(content)?;
    Ok(TEXT_MIME)
}

/// Why a payload was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PayloadError {
    /// The source sent more than the limit: the payload is abandoned unread.
    TooLarge,
    /// The source did not answer within the transfer budget.
    Timeout,
    /// The pipe could not be read.
    Io,
}

/// Whether one reading is the echo of `applied`, and whether that echo was the last one.
///
/// Cleared after one sighting, like the X11 adapter: a *later* copy of the same content by the
/// user is then reported, which is the safe direction (a stale echo would instead swallow a
/// real copy).
pub fn swallow_echo(
    applied: &mut Option<Arc<ClipboardContent>>,
    content: &ClipboardContent,
) -> bool {
    if applied.as_deref() != Some(content) {
        return false;
    }
    *applied = None;
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mimes(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    #[test]
    fn file_list_formats_have_priority_over_implicit_text_or_png_fallbacks() {
        for format in clipboard::files::FILE_TYPES {
            assert!(has_file_list(&mimes(&[IMAGE_MIME, TEXT_MIME, format])));
        }
        assert!(has_file_list(&mimes(&["TEXT/URI-LIST", TEXT_MIME])));
        assert!(!has_file_list(&mimes(&[TEXT_MIME, "text/html"])));
    }

    #[test]
    fn the_payload_mime_is_the_wire_mime() {
        // A test, not a re-export: the wire carries exactly one text type (`ADR-008`), and a
        // Wayland offer has to be asked for that same type.
        assert_eq!(TEXT_MIME, "text/plain;charset=utf-8");
        assert_eq!(TEXT_MIME, clipboard::MIME);
    }

    #[test]
    fn the_exact_mime_wins_over_every_fallback() {
        assert_eq!(
            text_mime_of(&mimes(&["text/plain", "UTF8_STRING", TEXT_MIME])),
            Some(TEXT_MIME)
        );
        assert_eq!(
            text_mime_of(&mimes(&["text/plain;charset=UTF-8"])),
            Some("text/plain;charset=UTF-8")
        );
        assert_eq!(
            text_mime_of(&mimes(&["text/html", "UTF8_STRING", "text/plain"])),
            Some("UTF8_STRING")
        );
        assert_eq!(text_mime_of(&mimes(&["TEXT"])), None);
        assert_eq!(text_mime_of(&mimes(&["text/html", "image/png"])), None);
        assert_eq!(text_mime_of(&[]), None);
    }

    #[test]
    fn text_wins_over_png() {
        assert_eq!(
            content_mime_of(&mimes(&[IMAGE_MIME, "text/plain"])),
            Some(("text/plain", ContentKind::Text))
        );
        assert_eq!(
            content_mime_of(&mimes(&["text/html", IMAGE_MIME])),
            Some((IMAGE_MIME, ContentKind::Png))
        );
        assert_eq!(
            content_mime_of(&mimes(&["image/jpeg", "text/uri-list"])),
            None
        );
        assert_eq!(content_mime_of(&[]), None);
    }

    #[test]
    fn the_kde_hint_is_offered_and_classified_the_same_everywhere() {
        assert!(!offers_kde_hint(&mimes(&[TEXT_MIME])));
        assert!(offers_kde_hint(&mimes(&[TEXT_MIME, KDE_PASSWORD_HINT])));
        assert!(offers_kde_hint(&mimes(&["X-KDE-PASSWORDMANAGERHINT"])));
        assert!(kde_hint_is_secret(b"secret"));
        assert!(kde_hint_is_secret(b"SECRET\0"));
        assert!(!kde_hint_is_secret(b"notsecret"));
        assert!(!kde_hint_is_secret(&[0xff]));
        // An unreadable hint is still a secret: precision and safety disagree here, and the
        // password leaving the machine is the worse outcome.
        assert_eq!(kde_hint_marker(true, None), Some(Marker::KdeSecret));
        assert_eq!(
            kde_hint_marker(true, Some(b"secret")),
            Some(Marker::KdeSecret)
        );
        assert_eq!(kde_hint_marker(true, Some(b"other")), None);
        assert_eq!(kde_hint_marker(false, Some(b"secret")), None);
        assert_eq!(kde_hint_marker(false, None), None);
    }

    /// The portal route is text only: an image payload is refused outright, never offered and
    /// never reinterpreted as text. A valid PNG is used on purpose — a refusal that only
    /// rejected a malformed image would still let a real PNG through.
    #[test]
    fn a_text_only_route_refuses_every_image_payload() {
        let png = ClipboardContent::Image {
            png: b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR".to_vec(),
        };
        assert_eq!(text_only_payload(&png), Err(TextOnlyRefusal::Image));
        // The refusal says so, and names the routes that may carry PNG.
        let detail = TextOnlyRefusal::Image.detail();
        assert!(detail.starts_with("CLIPBOARD_UNSUPPORTED"), "{detail}");
        assert!(detail.contains("text only"), "{detail}");
        assert!(detail.contains("data-control"), "{detail}");
        // An empty image is refused exactly like a full one: the kind decides, not the size.
        let empty_png = ClipboardContent::Image { png: Vec::new() };
        assert_eq!(text_only_payload(&empty_png), Err(TextOnlyRefusal::Image));
        // Text is what the route does carry.
        let text = ClipboardContent::Text("copied".to_owned());
        assert_eq!(text_only_payload(&text), Ok(()));
        let empty_text = ClipboardContent::Text(String::new());
        assert_eq!(text_only_payload(&empty_text), Ok(()));
    }

    /// Over-limit text is refused by the route itself, not advertised and then truncated.
    #[test]
    fn a_text_only_route_refuses_an_oversized_text_payload() {
        let oversized = ClipboardContent::Text("x".repeat(clipboard::MAX_BYTES as usize + 1));
        assert_eq!(
            text_only_payload(&oversized),
            Err(TextOnlyRefusal::TooLarge)
        );
        assert_eq!(
            TextOnlyRefusal::TooLarge.detail(),
            "invalid clipboard payload"
        );
        let at_limit = ClipboardContent::Text("x".repeat(clipboard::MAX_BYTES as usize));
        assert_eq!(text_only_payload(&at_limit), Ok(()));
    }

    /// A text-only route never reads an announced image MIME: a selection offering nothing but
    /// an image starts no transfer at all, while the data-control route keeps its PNG answer.
    #[test]
    fn a_text_only_route_never_reads_an_announced_image_mime() {
        for offered in [
            mimes(&[IMAGE_MIME]),
            mimes(&["IMAGE/PNG"]),
            mimes(&["image/png", "text/html"]),
            mimes(&["text/uri-list", IMAGE_MIME]),
            mimes(&["image/jpeg"]),
            mimes(&[]),
        ] {
            assert_eq!(
                text_only_mime_of(&offered),
                None,
                "no image transfer may start for {offered:?}"
            );
        }
        // Text is still read, and the preference order is unchanged.
        assert_eq!(
            text_only_mime_of(&mimes(&[IMAGE_MIME, "text/plain"])),
            Some("text/plain")
        );
        assert_eq!(
            text_only_mime_of(&mimes(&["text/html", "UTF8_STRING", TEXT_MIME])),
            Some(TEXT_MIME)
        );
        // The data-control route is not downgraded by this: it still answers PNG.
        assert_eq!(
            content_mime_of(&mimes(&["text/html", IMAGE_MIME])),
            Some((IMAGE_MIME, ContentKind::Png))
        );
    }

    /// The MIME list a text-only route offers can never name an image type: an image payload
    /// yields no offered MIME at all, only a refusal. This is what `SetSelection` is given, so
    /// a portal selection can never be advertised as carrying an image.
    #[test]
    fn a_text_only_route_never_offers_an_image_mime() {
        let png = ClipboardContent::Image {
            png: b"\x89PNG\r\n\x1a\npayload".to_vec(),
        };
        assert_eq!(
            text_only_offer_mime(&png),
            Err(TextOnlyRefusal::Image),
            "an image payload yields no offered MIME, only a refusal"
        );
        // The offered type for text is the wire text type and nothing else.
        let text = ClipboardContent::Text("copied".to_owned());
        assert_eq!(text_only_offer_mime(&text), Ok(TEXT_MIME));
        assert_ne!(TEXT_MIME, IMAGE_MIME);
        // An oversized text payload is refused too, so nothing is offered for it either.
        let oversized = ClipboardContent::Text("x".repeat(clipboard::MAX_BYTES as usize + 1));
        assert_eq!(
            text_only_offer_mime(&oversized),
            Err(TextOnlyRefusal::TooLarge)
        );
    }

    #[test]
    fn an_echo_is_swallowed_exactly_once() {
        let content = ClipboardContent::Text("same".to_owned());
        let mut applied = Some(Arc::new(content.clone()));
        assert!(swallow_echo(&mut applied, &content));
        // The second sighting of the same bytes is a *new* copy by the user, not the echo.
        assert!(!swallow_echo(&mut applied, &content));
        assert_eq!(applied, None);
        let other = ClipboardContent::Text("other".to_owned());
        let mut applied = Some(Arc::new(other.clone()));
        assert!(!swallow_echo(&mut applied, &content));
        assert!(applied.is_some());
    }
}

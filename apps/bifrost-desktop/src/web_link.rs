//! The sender, receiving core and confirmation UI accept the same bounded
//! web address. No file names, commands, implicit schemes or credentials.
use url::Url;

#[derive(Clone, PartialEq, Eq)]
pub struct WebLink(Url);

impl std::fmt::Debug for WebLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("WebLink([REDACTED])")
    }
}

impl WebLink {
    pub fn parse(raw: &str) -> Option<Self> {
        if raw.len() > protocol::MAX_WEB_LINK_BYTES || raw.chars().any(unsafe_for_preview) {
            return None;
        }
        let (scheme, rest) = raw.split_once("://")?;
        if !scheme.eq_ignore_ascii_case("https") && !scheme.eq_ignore_ascii_case("http") {
            return None;
        }
        let authority = rest.split(['/', '?', '#']).next()?;
        if authority.is_empty() || authority.contains(['@', '%']) {
            return None;
        }
        let parsed = Url::parse(raw).ok()?;
        if !parsed.has_host()
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.as_str().len() > protocol::MAX_WEB_LINK_BYTES
        {
            return None;
        }
        Some(Self(parsed))
    }
    /// Display the exact ASCII/IDNA serialization that will go to the OS.
    pub fn address(&self) -> &str {
        self.0.as_str()
    }
    pub fn origin(&self) -> &str {
        &self.0[..url::Position::BeforePath]
    }

    #[cfg(windows)]
    pub fn open(&self) -> bool {
        use windows_sys::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};
        let address: Vec<_> = self.address().encode_utf16().chain(Some(0)).collect();
        // SAFETY: both UTF-16 strings are NUL-terminated for the duration of
        // the call. A parsed web URL is the document, never a command line.
        unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                windows_sys::w!("open"),
                address.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            ) as isize
                > 32
        }
    }
}

// Reject invisible direction changes as well as quoting and separator
// characters before URL normalization can silently discard or rewrite them.
fn unsafe_for_preview(c: char) -> bool {
    c.is_whitespace()
        || c.is_control()
        || matches!(
            c,
            '\\' | '"' | '<' | '>' | '\u{200b}'..='\u{200f}'
                | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}'
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn web_link_requires_one_explicit_web_address_without_hidden_authority_or_commands() {
        for raw in [
            "https:example.org",
            "https:////example.org",
            "file:///tmp/demo",
            "C:\\file.txt",
            "\\\\server\\file",
            "mailto:test@example.org",
            "javascript:alert(1)",
            "https://name:password@example.org",
            "http://@example.org",
            "https://good.example@other.example",
            "https://example.org\\@other.example",
            "https://example.org/\nhttps://second.example",
            "https://example.org/\u{202e}test",
            "https://example.org/\0a",
            "https://%61.example",
            "https://example.org/a b",
            "https://example.org/\" --arg",
        ] {
            assert!(WebLink::parse(raw).is_none());
        }
        let max = format!(
            "https://example.org/{}",
            "v".repeat(protocol::MAX_WEB_LINK_BYTES - 20)
        );
        assert_eq!(max.len(), protocol::MAX_WEB_LINK_BYTES);
        assert!(WebLink::parse(&max).is_some());
        assert!(WebLink::parse(&(max + "x")).is_none());
        assert!(WebLink::parse(&format!("https://example.org/{}", "я".repeat(410))).is_none());
    }
    #[test]
    fn web_link_shows_exact_normalized_browser_input_and_redacts_every_debug_view() {
        let link = WebLink::parse("HTTPS://пример.рф:443/путь?private=1#detail").unwrap();
        assert_eq!(link.origin(), "https://xn--e1afmkfd.xn--p1ai");
        assert_eq!(
            link.address(),
            "https://xn--e1afmkfd.xn--p1ai/%D0%BF%D1%83%D1%82%D1%8C?private=1#detail"
        );
        assert_eq!(format!("{link:?}"), "WebLink([REDACTED])");
        assert_eq!(
            WebLink::parse("http://[::1]:8080/a").unwrap().origin(),
            "http://[::1]:8080"
        );
    }
}

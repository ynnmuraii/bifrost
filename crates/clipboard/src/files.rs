//! Local desktop file-list formats. Not ClipboardContent: a native path must
//! never become a text history entry, an image, or a mesh clipboard payload.
use crate::ClipboardError::{self, Invalid};
use std::sync::Arc;

pub const URI: &str = "text/uri-list";
pub const GNOME: &str = "x-special/gnome-copied-files";
pub const CUT: &str = "application/x-kde-cutselection";
pub const PORTAL: &str = "application/vnd.portal.filetransfer";
pub const FILE_TYPES: [&str; 4] = [URI, GNOME, CUT, PORTAL];
pub const MAX_NATIVE: usize = 16 * 1024;

/// Don't turn a cut into a remote move. Prefer the representation with
/// explicit copy/cut semantics, never fall back after it refused conversion.
pub fn read_unix(
    offered: impl Fn(&str) -> bool,
    mut read: impl FnMut(&str) -> Option<Vec<u8>>,
) -> Option<String> {
    if offered(PORTAL) || (offered(CUT) && read(CUT)?.as_slice() != b"0") {
        return None;
    }
    let gnome = offered(GNOME);
    let raw = if gnome {
        read(GNOME)?
    } else if offered(URI) {
        read(URI)?
    } else {
        return None;
    };
    if raw.len() > MAX_NATIVE {
        return None;
    }
    let mut lines = std::str::from_utf8(&raw).ok()?.lines();
    if gnome && lines.next()? != "copy" {
        return None;
    }
    let mut paths = lines.filter(|s| !s.is_empty() && !s.starts_with('#'));
    let uri = paths.next()?.strip_prefix("file://")?;
    if paths.next().is_some()
        || !uri.starts_with('/')
        || uri.starts_with("//")
        || uri.contains(['?', '#'])
    {
        return None;
    }
    let mut out = Vec::with_capacity(uri.len());
    let mut chars = uri.bytes();
    while let Some(c) = chars.next() {
        let c = if c == b'%' {
            let a = (chars.next()? as char).to_digit(16)?;
            let b = (chars.next()? as char).to_digit(16)?;
            let byte = ((a << 4) | b) as u8;
            if byte == b'/' {
                return None;
            }
            byte
        } else {
            c
        };
        if c.is_ascii_control() {
            return None;
        }
        out.push(c);
    }
    let path = String::from_utf8(out).ok()?;
    (path.len() <= 4096
        && !path.ends_with('/')
        && !path.split('/').any(|p| matches!(p, ".." | ".")))
    .then_some(path)
}

/// Advertise copy, never move. GNOME and freedesktop file managers request
/// different representations of the very same local file.
pub struct Selection {
    uri: Arc<[u8]>,
    gnome: Arc<[u8]>,
}
impl Selection {
    pub fn new(path: &str) -> Option<Self> {
        if !path.starts_with('/')
            || path.starts_with("//")
            || path.len() > 4096
            || path.chars().any(char::is_control)
        {
            return None;
        }
        let mut uri = String::from("file://");
        for c in path.bytes() {
            if c.is_ascii_alphanumeric() || b"/-._~".contains(&c) {
                uri.push(c as char);
            } else {
                use std::fmt::Write;
                write!(uri, "%{c:02X}").ok()?;
            }
        }
        let gnome = format!("copy\n{uri}");
        uri.push_str("\r\n");
        Some(Self {
            uri: Arc::from(uri.into_bytes()),
            gnome: Arc::from(gnome.into_bytes()),
        })
    }
    pub fn payload(&self, mime: &str) -> Option<&Arc<[u8]>> {
        match mime {
            URI => Some(&self.uri),
            GNOME => Some(&self.gnome),
            _ => None,
        }
    }
}

/// DROPFILES, then a single wide filename and the double NUL list terminator.
pub fn hdrop(path: &str) -> Result<Vec<u8>, ClipboardError> {
    if path.is_empty() || path.len() > 4096 || path.contains('\0') {
        return Err(Invalid);
    }
    let mut out = vec![0; 20];
    out[0] = 20;
    out[16] = 1;
    out.extend(path.encode_utf16().chain([0, 0]).flat_map(u16::to_le_bytes));
    Ok(out)
}

pub fn read_hdrop(bytes: &[u8]) -> Result<String, ClipboardError> {
    if !(24..=MAX_NATIVE).contains(&bytes.len()) || bytes[16..20] != 1u32.to_le_bytes() {
        return Err(Invalid);
    }
    let start = u32::from_le_bytes(bytes[..4].try_into().unwrap()) as usize;
    if start < 20 || !start.is_multiple_of(2) {
        return Err(Invalid);
    }
    let mut units = bytes
        .get(start..)
        .ok_or(Invalid)?
        .as_chunks::<2>()
        .0
        .iter()
        .copied()
        .map(u16::from_le_bytes);
    let mut path = Vec::new();
    loop {
        let c = units.next().ok_or(Invalid)?;
        if c == 0 {
            break;
        }
        path.push(c);
    }
    if path.is_empty() || units.next() != Some(0) {
        return Err(Invalid);
    }
    let path = String::from_utf16(&path).map_err(|_| Invalid)?;
    if path.len() > 4096 {
        return Err(Invalid);
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_uri_and_gnome_copy_round_trip_reserved_characters_and_non_ascii_names() {
        let file = "/tmp/Май #1 + 100%.txt";
        let selection = Selection::new(file).unwrap();
        for mime in [URI, GNOME] {
            let body = selection.payload(mime).unwrap();
            assert!(body.is_ascii());
            assert_eq!(
                read_unix(|m| m == mime, |m| selection.payload(m).map(|p| p.to_vec())).as_deref(),
                Some(file)
            );
        }
        assert!(selection.payload("text/plain").is_none());
    }

    #[test]
    fn files_reject_cut_opaque_portal_remote_lists_and_non_utf8_paths() {
        for value in [
            "file://example/x",
            "file:////server/file",
            "http://example.test/",
            "file:///x\nfile:///y",
            "file:///a%0Ab",
            "file:///%FF",
            "file:///a%2fb",
            "file:///path/%2e%2e/key",
            "file:///tmp/%",
            "file:///tmp/one#two",
        ] {
            assert!(read_unix(|m| m == URI, |_| Some(value.as_bytes().to_vec())).is_none());
        }
        for marker in [CUT, PORTAL, GNOME] {
            let read = |m: &str| match m {
                CUT => Some(b"1".to_vec()),
                GNOME => Some(b"cut\nfile:///test".to_vec()),
                _ => panic!("unsafe fallback"),
            };
            assert!(read_unix(|m| m == URI || m == marker, read).is_none());
        }
    }

    #[test]
    fn files_hdrop_needs_wide_aligned_single_and_bounded_terminated_path() {
        let file = r"C:\Documents\Май 1.txt";
        let bytes = hdrop(file).unwrap();
        assert_eq!(read_hdrop(&bytes).unwrap(), file);
        for n in 0..bytes.len() {
            assert_eq!(read_hdrop(&bytes[..n]), Err(Invalid));
        }
        let mut multi = bytes.clone();
        multi.truncate(multi.len() - 2);
        multi.extend_from_slice(&bytes[20..]);
        assert_eq!(read_hdrop(&multi), Err(Invalid));
        for at in [0, 16, 20] {
            let mut malformed = bytes.clone();
            malformed[at..at + 2].copy_from_slice(&0xd801u16.to_le_bytes());
            assert_eq!(read_hdrop(&malformed), Err(Invalid));
        }
        assert!(read_hdrop(&vec![0; MAX_NATIVE + 1]).is_err());
    }
}

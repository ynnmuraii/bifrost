//! The sender chooses a displayable leaf name, never a path. Apply the same
//! rules on both systems: a valid offer stays unambiguous in either direction.
use crate::{wire, MAX_FILE_BYTES};

pub fn valid_control(c: &wire::FileControl) -> bool {
    use wire::file_control::Body;
    c.offer_id.len() == 16
        && c.offer_id.iter().any(|b| *b != 0)
        && match c.body.as_ref() {
            Some(Body::Offer(offer)) => valid_offer(offer),
            Some(Body::Grant(grant)) => valid_grant(grant),
            Some(Body::Stop(status)) => {
                wire::FileStop::try_from(*status).is_ok_and(|s| s != wire::FileStop::Unspecified)
            }
            None => false,
        }
}

pub fn valid_name(name: &str) -> bool {
    if !(1..=180).contains(&name.len())
        || name.starts_with(['.', ' '])
        || name.ends_with(['.', ' '])
        || name.chars().any(|c| {
            super::hidden(c)
                || (c != ' ' && c.is_whitespace())
                || "<>:\"/\\|?*".contains(c)
                || matches!(c, '\u{00ad}' | '\u{061c}' | '\u{034f}' | '\u{180e}')
        })
    {
        return false;
    }
    let (base, _) = name.split_once('.').unwrap_or((name, ""));
    let base = base.trim_end_matches(' ');
    if ["nul", "con", "aux", "prn", "clock$", "conin$", "conout$"]
        .iter()
        .any(|n| base.eq_ignore_ascii_case(n))
        || base
            .get(..3)
            .is_some_and(|p| p.eq_ignore_ascii_case("com") || p.eq_ignore_ascii_case("lpt"))
            && matches!(
                &base[3..],
                "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
    {
        return false;
    }
    // Shell metadata and shortcuts can cause side effects just by displaying a folder.
    if name.eq_ignore_ascii_case("desktop.ini") || name.eq_ignore_ascii_case("autorun.inf") {
        return false;
    }
    !name.rsplit_once('.').is_some_and(|(_, ext)| {
        [
            "lnk",
            "url",
            "scf",
            "desktop",
            "library-ms",
            "search-ms",
            "searchconnector-ms",
            "webloc",
            "local",
        ]
        .iter()
        .any(|v| ext.eq_ignore_ascii_case(v))
    })
}

pub fn valid_offer(offer: &wire::FileOffer) -> bool {
    valid_name(&offer.name) && offer.size <= MAX_FILE_BYTES && offer.sha256.len() == 32
}

pub fn valid_grant(grant: &wire::FileGrant) -> bool {
    (1024..=65535).contains(&grant.port)
        && grant.nonce.len() == 16
        && grant.nonce.iter().any(|v| *v != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_require_a_single_visible_portable_name() {
        for name in [
            "",
            ".",
            "..",
            "../a",
            "C:abc",
            "a/b",
            "a\\b",
            "pic.png:payload",
            "a\u{202e}gpj",
            "a\u{200b}",
            "a\t",
            "a\0",
            "test.",
            " x",
            "x ",
            ".profile",
            "AUX",
            "NuL.txt",
            "LPT3 .txt",
            "COM¹.bin",
            "x.y.LNK",
            "desktop.INI",
            "autorun.inf",
            "x.desktop",
            "icon.url",
            "abc.library-ms",
            "a\u{2029}b",
        ] {
            assert!(!valid_name(name), "{name:?}");
        }
        for name in [
            "demo",
            "Проект 4 (май).png",
            "example.tar.gz",
            "company.txt",
            "стол.txt",
            "ひとつ",
        ] {
            assert!(valid_name(name), "{name}");
        }
        assert!(valid_name(&"д".repeat(90)));
        assert!(!valid_name(&"д".repeat(91)));
    }

    #[test]
    fn files_include_empty_files_but_not_oversized_or_unverifiable_payloads() {
        let mut offer = wire::FileOffer {
            name: "notes.txt".into(),
            size: 0,
            sha256: vec![0; 32],
        };
        assert!(valid_offer(&offer));
        offer.size = MAX_FILE_BYTES;
        assert!(valid_offer(&offer));
        offer.size += 1;
        assert!(!valid_offer(&offer));
        offer.size = 1;
        offer.sha256.pop();
        assert!(!valid_offer(&offer));
        for port in [0, 80, 1023, 65536] {
            assert!(!valid_grant(&wire::FileGrant {
                port,
                nonce: vec![1; 16]
            }));
        }
        assert!(!valid_grant(&wire::FileGrant {
            port: 50000,
            nonce: vec![0; 16]
        }));
    }
}

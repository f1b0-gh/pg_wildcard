// SPDX-License-Identifier: Apache-2.0
//! Views: deterministic transformations of a raw value.
//!
//! Security data is adversarial and unpredictable, so the stored value is never
//! normalised. Instead each index can add grams for derived views, and a query
//! chooses which view it searches. Verification applies the same transform to
//! the raw value, so results are always defined against the evidence.

use std::borrow::Cow;
use std::fmt;
use std::str::FromStr;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u8)]
pub enum View {
    /// Bytes exactly as stored.
    Raw = 0,
    /// ASCII lower-case (byte-for-byte; non-ASCII bytes unchanged).
    Lower = 1,
    /// Percent-decoded, then ASCII lower-case. Catches `%2e%2e%2f`-style evasion.
    Decoded = 2,
    /// Old indexes used the first :// anywhere, even in a query parameter.
    #[doc(hidden)]
    LegacyRevDomain = 3,
    /// Windows search representation: ASCII lower-case and backslashes to slashes.
    WinPath = 4,
    /// Host from a URL or bare domain, lower-cased with labels reversed.
    /// A distinct gram namespace prevents pruning from the old host transform.
    RevDomain = 5,
}

impl View {
    pub const ALL: [View; 5] = [
        View::Raw,
        View::Lower,
        View::Decoded,
        View::WinPath,
        View::RevDomain,
    ];

    /// Persisted discriminants, including views retired from new indexes.
    pub const STORED: [View; 6] = [
        View::Raw,
        View::Lower,
        View::Decoded,
        View::LegacyRevDomain,
        View::WinPath,
        View::RevDomain,
    ];

    pub fn apply(self, v: &[u8]) -> Cow<'_, [u8]> {
        match self {
            View::Raw => Cow::Borrowed(v),
            View::Lower => Cow::Owned(v.to_ascii_lowercase()),
            View::Decoded => {
                let mut decoded = percent_decode(v);
                decoded.make_ascii_lowercase();
                Cow::Owned(decoded)
            }
            View::RevDomain => Cow::Owned(reverse_domain(v)),
            View::LegacyRevDomain => Cow::Owned(reverse_host(authority_host(skip_scheme(v, true)))),
            View::WinPath => Cow::Owned(
                v.iter()
                    .map(|b| {
                        if *b == b'\\' {
                            b'/'
                        } else {
                            b.to_ascii_lowercase()
                        }
                    })
                    .collect(),
            ),
        }
    }

    /// Transform wildcard/LIKE literal pieces after parsing their escapes.
    /// Decoded/domain patterns are already written in their derived form.
    pub fn pattern_literal(self, value: &[u8]) -> Vec<u8> {
        if self == View::WinPath {
            self.apply(value).into_owned()
        } else if self.folds_case() {
            value.to_ascii_lowercase()
        } else {
            value.to_vec()
        }
    }

    /// Whether pattern literals must be ASCII lower-cased for this view.
    pub fn folds_case(self) -> bool {
        !matches!(self, View::Raw)
    }

    pub fn name(self) -> &'static str {
        match self {
            View::Raw => "raw",
            View::Lower => "lower",
            View::Decoded => "decoded",
            View::RevDomain => "revdomain",
            View::LegacyRevDomain => "revdomain_v1",
            View::WinPath => "winpath",
        }
    }

    /// Name used for persisted columns and exported coverage metadata.
    pub fn storage_name(self) -> &'static str {
        match self {
            Self::RevDomain => "revdomain_v2",
            _ => self.name(),
        }
    }

    pub fn from_u8(b: u8) -> Option<View> {
        View::STORED.get(b as usize).copied()
    }
}

impl fmt::Display for View {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl FromStr for View {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        View::ALL
            .into_iter()
            .find(|v| v.name().eq_ignore_ascii_case(s))
            .ok_or_else(|| {
                format!("unknown view '{s}' (expected raw, lower, decoded, revdomain or winpath)")
            })
    }
}

/// Decode `%XX` sequences exactly like ClickHouse `decodeURLComponent`:
/// a `%` followed by two hex digits is decoded; a `%` followed by two other
/// characters is copied together with them (so `%4%41` stays `%4%41`); a `%`
/// with fewer than two characters after it is copied. `+` is kept.
pub fn percent_decode(v: &[u8]) -> Vec<u8> {
    fn hex(b: u8) -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    }
    let mut out = Vec::with_capacity(v.len());
    let mut i = 0;
    while i < v.len() {
        if v[i] == b'%' && i + 2 < v.len() {
            match (hex(v[i + 1]), hex(v[i + 2])) {
                (Some(h), Some(l)) => out.push(h << 4 | l),
                _ => out.extend_from_slice(&v[i..i + 3]),
            }
            i += 3;
            continue;
        }
        out.push(v[i]);
        i += 1;
    }
    out
}

fn skip_scheme(v: &[u8], legacy: bool) -> &[u8] {
    let Some(i) = v.windows(3).position(|w| w == b"://") else {
        return v;
    };
    if legacy
        || (i > 0
            && v[0].is_ascii_alphabetic()
            && v[..i]
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.')))
    {
        &v[i + 3..]
    } else {
        v
    }
}

/// Extract the outer host from a URL or bare authority. IPv6 keeps brackets.
pub fn extract_host(v: &[u8]) -> &[u8] {
    authority_host(skip_scheme(v, false))
}

fn authority_host(rest: &[u8]) -> &[u8] {
    let end = rest
        .iter()
        .position(|&b| matches!(b, b'/' | b'?' | b'#'))
        .unwrap_or(rest.len());
    let authority = &rest[..end];
    let host = match authority.iter().rposition(|&b| b == b'@') {
        Some(i) => &authority[i + 1..],
        None => authority,
    };
    if host.first() == Some(&b'[') {
        return match host.iter().position(|&b| b == b']') {
            Some(i) => &host[..=i],
            None => host,
        };
    }
    match host.iter().rposition(|&b| b == b':') {
        Some(i) if host[i + 1..].iter().all(u8::is_ascii_digit) => &host[..i],
        _ => host,
    }
}

/// `https://User@WWW.Evil.com.:8080/x` -> `com.evil.www`.
pub fn reverse_domain(v: &[u8]) -> Vec<u8> {
    reverse_host(extract_host(v))
}

fn reverse_host(host: &[u8]) -> Vec<u8> {
    let host = host.to_ascii_lowercase();
    let host = host.strip_suffix(b".").unwrap_or(&host);
    if host.first() == Some(&b'[') {
        return host.to_vec(); // IPv6 literal: not a domain
    }
    let mut out = Vec::with_capacity(host.len());
    for (i, label) in host.rsplit(|&b| b == b'.').enumerate() {
        if i > 0 {
            out.push(b'.');
        }
        out.extend_from_slice(label);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode() {
        assert_eq!(percent_decode(b"%2e%2E%2fetc"), b"../etc");
        assert_eq!(percent_decode(b"100%"), b"100%");
        assert_eq!(percent_decode(b"%zz%4"), b"%zz%4");
        assert_eq!(percent_decode(b"%4%41"), b"%4%41");
        assert_eq!(percent_decode(b"%%41"), b"%%41");
        assert_eq!(percent_decode(b"%4G%41"), b"%4GA");
        assert_eq!(percent_decode(b"%25%41"), b"%A");
        assert_eq!(percent_decode(b"a+b"), b"a+b");
        assert_eq!(
            View::Decoded.apply(b"%2E%2E/WP-ADMIN").as_ref(),
            b"../wp-admin"
        );
    }

    #[test]
    fn hosts() {
        assert_eq!(
            extract_host(b"https://u:p@Host.example.com:8443/a?b#c"),
            b"Host.example.com"
        );
        assert_eq!(extract_host(b"evil.com"), b"evil.com");
        assert_eq!(extract_host(b"http://[::1]:80/"), b"[::1]");
        assert_eq!(extract_host(b"evil.com/path"), b"evil.com");
        assert_eq!(
            extract_host(b"evil.com/r?u=https://google.com"),
            b"evil.com"
        );
        assert_eq!(extract_host(b"evil.com:80#https://google.com"), b"evil.com");
        assert_eq!(extract_host(b"git+ssh://me@evil.com:22/x"), b"evil.com");
        assert_eq!(extract_host(b"host:notaport"), b"host:notaport");
    }

    #[test]
    fn reversed() {
        assert_eq!(
            reverse_domain(b"https://WWW.Evil.com.:8080/x"),
            b"com.evil.www"
        );
        assert_eq!(reverse_domain(b"localhost"), b"localhost");
        assert_eq!(reverse_domain(b"http://[::1]/"), b"[::1]");
        assert_eq!(reverse_domain(b""), b"");
    }

    #[test]
    fn parse_views() {
        assert_eq!("Decoded".parse::<View>(), Ok(View::Decoded));
        assert!("nope".parse::<View>().is_err());
    }
}

#[cfg(test)]
mod winpath_tests {
    use super::*;
    #[test]
    fn winpath_preserves_evidence_and_unc_structure() {
        let view: View = "winpath".parse().expect("Windows search view");
        let raw = br"C:\Windows\System32\CMD.EXE";
        assert_eq!(view.apply(raw).as_ref(), b"c:/windows/system32/cmd.exe");
        assert_eq!(raw, br"C:\Windows\System32\CMD.EXE");
        assert_eq!(
            view.apply(br"\\Server\Share\..\A").as_ref(),
            b"//server/share/../a"
        );
        assert_eq!(view.apply(b"C:\\A\0\xff").as_ref(), b"c:/a\0\xff");
    }
}

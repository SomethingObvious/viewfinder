//! A network camera's address, with the login kept out of logs and encrypted on disk.

use std::fmt;

use windows::Win32::Foundation::{HLOCAL, LocalFree};
use windows::Win32::Security::Cryptography::{
    CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
};
use windows_core::PCWSTR;

/// Where a network camera is and how to sign in to it.
#[derive(Clone, PartialEq, Eq)]
pub struct Address {
    pub(super) scheme: Scheme,
    pub(super) user: String,
    pub(super) password: String,
    /// A name or number, with no brackets around IPv6.
    pub(super) host: String,
    pub(super) port: u16,
    /// Everything from the first slash on.
    pub(super) path: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Scheme {
    Http,
    Https,
    Rtsp,
}

impl Scheme {
    const fn parts(self) -> (&'static str, u16) {
        match self {
            Self::Http => ("http", 80),
            Self::Https => ("https", 443),
            Self::Rtsp => ("rtsp", 554),
        }
    }
}

impl fmt::Debug for Address {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Address({}:{})", self.host, self.port)
    }
}

fn hex(b: u8) -> Option<u8> {
    char::from(b)
        .to_digit(16)
        .and_then(|d| u8::try_from(d).ok())
}

pub(super) fn to_hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .flat_map(|b| [b >> 4, b & 0xF])
        .filter_map(|d| char::from_digit(d.into(), 16))
        .collect()
}

/// Undoes `%40` and the like, leaving a stray percent sign alone.
fn decoded(s: &str) -> String {
    let mut out = Vec::new();
    let mut rest = s.as_bytes();
    while let [first, tail @ ..] = rest {
        if let (b'%', [a, b, after @ ..]) = (first, tail)
            && let (Some(a), Some(b)) = (hex(*a), hex(*b))
        {
            out.push(a * 16 + b);
            rest = after;
        } else {
            out.push(*first);
            rest = tail;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn encoded(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                char::from(b).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

impl Address {
    /// Reads an address as someone would type it. One with no scheme is taken as HTTP, or as
    /// RTSP on port 554 or 8554. A login can hold an `@`, since only the last one ends it. A `/` or `?` in
    /// a login would make part of it the host, so an `@` after the host is refused.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        if text.chars().any(|c| c.is_control() || c == ' ') {
            return None;
        }
        // A query can hold an address of its own.
        let own = |(s, _): &(&str, &str)| !s.contains(['/', '?']);
        let (scheme, rest) = match text.split_once("://").filter(own) {
            Some((s, rest)) => {
                let all = [Scheme::Http, Scheme::Https, Scheme::Rtsp];
                let known = all
                    .into_iter()
                    .find(|k| k.parts().0.eq_ignore_ascii_case(s))?;
                (Some(known), rest)
            }
            None => (None, text),
        };
        let cut = rest.find(['/', '?']).unwrap_or(rest.len());
        let (server, path) = rest.split_at_checked(cut)?;
        if path.contains('@') {
            return None;
        }
        let (login, server) = server
            .rsplit_once('@')
            .map_or((None, server), |(l, s)| (Some(l), s));
        let (user, password) = login
            .map(|l| l.split_once(':').unwrap_or((l, "")))
            .map(|(user, password)| (decoded(user), decoded(password)))
            .unwrap_or_default();
        // An encoded line break would add lines to what the camera gets sent.
        if user.chars().chain(password.chars()).any(char::is_control) {
            return None;
        }
        let (host, port) = if let Some(v6) = server.strip_prefix('[') {
            let (host, after) = v6.split_once(']')?;
            (host, after.strip_prefix(':'))
        } else {
            server
                .split_once(':')
                .map_or((server, None), |(h, p)| (h, Some(p)))
        };
        let port: Option<u16> = match port {
            Some(p) => Some(p.parse().ok().filter(|&p| p > 0)?),
            None => None,
        };
        let scheme = scheme.unwrap_or(match port {
            Some(554 | 8554) => Scheme::Rtsp,
            _ => Scheme::Http,
        });
        if host.is_empty() || host.contains(['[', ']', '@', ',']) {
            return None;
        }
        Some(Self {
            scheme,
            user,
            password,
            host: host.to_owned(),
            port: port.unwrap_or_else(|| scheme.parts().1),
            path: if path.starts_with('/') {
                path.to_owned()
            } else {
                format!("/{path}")
            },
        })
    }

    /// The name to show, which never holds the login.
    #[must_use]
    pub fn host(&self) -> &str {
        &self.host
    }

    pub(super) const fn is_rtsp(&self) -> bool {
        matches!(self.scheme, Scheme::Rtsp)
    }

    pub(super) const fn has_login(&self) -> bool {
        !self.user.is_empty() || !self.password.is_empty()
    }

    /// Whether `to` is the same service, and so may get the login. A camera can also move plain
    /// HTTP on to HTTPS, which is safer still.
    pub(super) fn trusts(&self, to: &Self) -> bool {
        let safer = (self.scheme, self.port) == (Scheme::Http, 80)
            && (to.scheme, to.port) == (Scheme::Https, 443);
        self.host.eq_ignore_ascii_case(&to.host)
            && ((self.scheme, self.port) == (to.scheme, to.port) || safer)
    }

    /// Where a redirect from here points.
    pub(super) fn follow(&self, location: &str) -> Option<Self> {
        let location = location.split('#').next()?.trim();
        let absolute = location.split(['/', '?']).next()?.ends_with(':');
        let folder = self.path.split('?').next()?.rsplit_once('/')?.0;
        let to = match location.strip_prefix("//") {
            _ if absolute => location.to_owned(),
            Some(rest) => format!("{}://{rest}", self.scheme.parts().0),
            None if location.starts_with('/') => self.server() + location,
            None if location.starts_with('?') => {
                format!(
                    "{}{}{location}",
                    self.server(),
                    self.path.split('?').next()?
                )
            }
            None => format!("{}{folder}/{location}", self.server()),
        };
        let to = Self::parse(&to)?;
        let path = tidy(&to.path);
        Some(Self { path, ..to })
    }

    /// The host as an address holds it, with brackets around IPv6.
    pub(super) fn bracketed(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        }
    }

    fn server(&self) -> String {
        let scheme = self.scheme.parts().0;
        format!("{scheme}://{}:{}", self.bracketed(), self.port)
    }

    /// The address with no login in it.
    pub(super) fn bare(&self) -> String {
        self.server() + &self.path
    }

    fn whole(&self) -> String {
        if !self.has_login() {
            return self.bare();
        }
        let login = format!("://{}:{}@", encoded(&self.user), encoded(&self.password));
        self.bare().replacen("://", &login, 1)
    }

    /// The address encrypted for this Windows account, in hex.
    pub(crate) fn sealed(&self) -> Option<String> {
        secret(self.whole().as_bytes(), true).map(|b| to_hex(&b))
    }

    /// Stands in for one that can't be decrypted.
    pub(crate) const fn lost() -> Self {
        Self {
            scheme: Scheme::Http,
            user: String::new(),
            password: String::new(),
            host: String::new(),
            port: 0,
            path: String::new(),
        }
    }

    pub(crate) fn unsealed(text: &str) -> Option<Self> {
        let (pairs, rest) = text.as_bytes().as_chunks::<2>();
        let bytes: Option<Vec<u8>> = pairs
            .iter()
            .map(|&[a, b]| Some(hex(a)? * 16 + hex(b)?))
            .collect();
        let plain = secret(&bytes.filter(|b| rest.is_empty() && !b.is_empty())?, false)?;
        Self::parse(std::str::from_utf8(&plain).ok()?)
    }
}

/// Encrypts or decrypts with the key Windows keeps for this account.
#[expect(unsafe_code, reason = "Windows' data protection is a Win32 call")]
fn secret(data: &[u8], seal: bool) -> Option<Vec<u8>> {
    let input = CRYPT_INTEGER_BLOB {
        cbData: data.len() as u32,
        pbData: data.as_ptr().cast_mut(),
    };
    let mut out = CRYPT_INTEGER_BLOB::default();
    let quiet = CRYPTPROTECT_UI_FORBIDDEN;
    // SAFETY: `input` describes `data`, which is only read, and `out` is a live local.
    let done = unsafe {
        if seal {
            let name = PCWSTR::null();
            CryptProtectData(
                &raw const input,
                name,
                None,
                None,
                None,
                quiet,
                &raw mut out,
            )
        } else {
            CryptUnprotectData(
                &raw const input,
                None,
                None,
                None,
                None,
                quiet,
                &raw mut out,
            )
        }
    };
    if done.is_err() || out.pbData.is_null() {
        return None;
    }
    // SAFETY: Windows filled `out` with a block of this length.
    let bytes = unsafe { std::slice::from_raw_parts(out.pbData, out.cbData as usize) }.to_vec();
    // SAFETY: the block is from LocalAlloc, and nothing uses it after this.
    unsafe { LocalFree(Some(HLOCAL(out.pbData.cast()))) };
    Some(bytes)
}

/// `path` without its `.` and `..` steps. Windows takes them out too, and a login is signed for
/// the path the camera sees.
fn tidy(path: &str) -> String {
    let (path, query) = path.split_at(path.find('?').unwrap_or(path.len()));
    let mut kept = Vec::new();
    for step in path.split('/').skip(1) {
        match step {
            "." => {}
            ".." => drop(kept.pop()),
            step => kept.push(step),
        }
    }
    if path.ends_with("/.") || path.ends_with("/..") {
        kept.push("");
    }
    format!("/{}{query}", kept.join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_what_people_type() {
        let a = Address::parse(" 192.168.1.20:8080/video ").unwrap();
        assert_eq!(a.bare(), "http://192.168.1.20:8080/video");
        assert!(!a.has_login());
        let a = Address::parse("RTSP://admin:p%40ss:w@rd@10.0.0.9/live?ch=1").unwrap();
        assert_eq!(
            (a.user.as_str(), a.password.as_str()),
            ("admin", "p@ss:w@rd")
        );
        assert_eq!(a.bare(), "rtsp://10.0.0.9:554/live?ch=1");
        assert!(Address::parse("cam.local:554/live").unwrap().is_rtsp());
        assert!(Address::parse("cam.local:8554/live").unwrap().is_rtsp());
        let a = Address::parse("http://[fe80::1]:81").unwrap();
        assert_eq!(
            (a.host.as_str(), a.port, a.path.as_str()),
            ("fe80::1", 81, "/")
        );
        for bad in [
            "",
            "   ",
            "ftp://cam/",
            "http://",
            "cam:99999/",
            "cam:0/",
            "http://a b/",
            "http://cam/\r\nHost: x",
            "rtsp://admin:2024/cam@cam/live",
            "rtsp://admin:p@ss?word@cam/live",
            "rtsp://a%0D%0AX-Extra%3A%20b:pw@cam/live",
            "rtsp://a:pw%0a@cam/live",
        ] {
            assert_eq!(Address::parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn a_query_can_hold_another_address() {
        let a = Address::parse("nas:8080/proxy?url=http://192.168.1.20/snap.jpg").unwrap();
        assert_eq!((a.host.as_str(), a.port), ("nas", 8080));
        assert_eq!(a.path, "/proxy?url=http://192.168.1.20/snap.jpg");
    }

    #[test]
    fn redirects_lead_where_they_say() {
        let a = Address::parse("http://bob:pw@pi:81/cam/latest.php?x=/y").unwrap();
        let to = |l: &str| a.follow(l).map(|a| a.bare());
        for (location, at) in [
            ("7.jpg", "http://pi:81/cam/7.jpg"),
            ("/7.jpg?u=http://x/", "http://pi:81/7.jpg?u=http://x/"),
            ("//other/7.jpg", "http://other:80/7.jpg"),
            ("?s=../1", "http://pi:81/cam/latest.php?s=../1"),
            ("../a/./b//c", "http://pi:81/a/b//c"),
            ("..", "http://pi:81/"),
            ("http://pi:81/a/../b", "http://pi:81/b"),
            ("https://pi/7.jpg", "https://pi:443/7.jpg"),
        ] {
            assert_eq!(to(location).as_deref(), Some(at));
        }
    }

    #[test]
    fn a_login_is_for_one_service() {
        let trusts = |from: &str, to: &str| {
            Address::parse(from)
                .unwrap()
                .trusts(&Address::parse(to).unwrap())
        };
        assert!(trusts("http://cam/a", "http://CAM/b"));
        assert!(trusts("http://cam/a", "https://cam/a"));
        assert!(!trusts("http://home:8080/a", "http://home/a"));
        assert!(!trusts("http://home:8080/a", "https://home/a"));
        assert!(!trusts("https://cam/a", "http://cam/a"));
        assert!(!trusts("http://cam/a", "http://other/a"));
    }

    #[test]
    fn a_login_survives_saving_but_never_shows() {
        let a = Address::parse("rtsp://:s3cret@cam/live").unwrap();
        assert!(a.has_login());
        assert_eq!(Address::unsealed(&a.sealed().unwrap()), Some(a));
        let a = Address::parse("rtsp://admin:s3cr%3At@cam/live").unwrap();
        let sealed = a.sealed().unwrap();
        assert_eq!(Address::unsealed(&sealed), Some(a.clone()));
        assert!(!format!("{a:?} {sealed}").contains("s3cr"));
        assert_eq!(Address::unsealed(""), None);
        assert_eq!(Address::unsealed("00ff"), None);
        assert_eq!(Address::unsealed(sealed.get(1..).unwrap()), None);
    }
}

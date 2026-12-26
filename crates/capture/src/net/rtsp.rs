//! RTSP over one TCP connection, following RFC 2326, with H.264 (RFC 6184) and H.265 (RFC 7798).

use std::fmt::Write as _;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Instant;

use windows::Win32::Security::Cryptography::{
    BCRYPT_MD5_ALG_HANDLE, BCRYPT_SHA256_ALG_HANDLE, BCryptHash, CRYPT_STRING_BASE64,
    CryptStringToBinaryA,
};

use super::address::to_hex;
use super::decoder::Decoder;
use super::{
    Address, Feed, MAX_FRAME, PATIENCE, forbidden, nothing_there, unreachable, wants_login,
};
use crate::{Error, Result};

/// Longer than any real header line or session description.
const MAX_TEXT: u64 = 64 << 10;
const START: [u8; 4] = [0, 0, 0, 1];

/// SHA-256 or MD5, in hex.
#[expect(unsafe_code, reason = "Windows' hashes are a Win32 call")]
fn hashed(sha: bool, text: &str) -> String {
    let (kind, mut hash) = if sha {
        (BCRYPT_SHA256_ALG_HANDLE, vec![0; 32])
    } else {
        (BCRYPT_MD5_ALG_HANDLE, vec![0; 16])
    };
    // SAFETY: the handle is Windows' own constant, and `hash` is as long as that hash.
    let done = unsafe { BCryptHash(kind, None, text.as_bytes(), &mut hash) };
    if done.is_err() {
        return String::new();
    }
    to_hex(&hash)
}

#[expect(unsafe_code, reason = "Windows' base64 is a Win32 call")]
fn from_base64(text: &str) -> Option<Vec<u8>> {
    // Windows takes a length of 0 as text that ends at a NUL, and a Rust string has none.
    if text.is_empty() {
        return None;
    }
    let mut out = vec![0; text.len()];
    let mut n = out.len() as u32;
    // SAFETY: `n` says how many bytes `out` holds, and base64 is always longer than its data.
    unsafe {
        CryptStringToBinaryA(
            text.as_bytes(),
            CRYPT_STRING_BASE64,
            Some(out.as_mut_ptr()),
            &raw mut n,
            None,
            None,
        )
    }
    .ok()?;
    out.truncate(n as usize);
    Some(out)
}

fn to_base64(data: &[u8]) -> String {
    const LETTERS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    data.chunks(3)
        .flat_map(|c| {
            let bits = c.iter().fold(0, |v, &b| (v << 8) | usize::from(b)) << (8 * (3 - c.len()));
            [18, 12, 6, 0].into_iter().enumerate().map(move |(i, by)| {
                let letter = LETTERS.get((bits >> by) & 63).copied();
                letter.filter(|_| i <= c.len()).map_or('=', char::from)
            })
        })
        .collect()
}

/// How the camera wants its login, from the strongest `WWW-Authenticate` it sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Login {
    Basic,
    Digest {
        realm: String,
        nonce: String,
        opaque: Option<String>,
        qop: bool,
        sha: bool,
    },
}

/// Counts the logins sent for one nonce. A camera can refuse a count it has seen, or one far
/// from where it left off.
#[derive(Debug, Default)]
pub(super) struct Count {
    nonce: String,
    sent: u32,
}

impl Count {
    fn next(&mut self, nonce: &str) -> u32 {
        if self.nonce != nonce {
            nonce.clone_into(&mut self.nonce);
            self.sent = 0;
        }
        self.sent += 1;
        self.sent
    }
}

/// The login was right but the challenge it answered has expired.
pub(super) fn is_stale(headers: &[(String, String)]) -> bool {
    headers
        .iter()
        .filter(|h| h.0 == "www-authenticate")
        .any(|h| field(&h.1, "stale").is_some_and(|s| s.eq_ignore_ascii_case("true")))
}

/// Why none of the logins a camera asked for can be answered.
pub(super) fn unknown_login(address: &Address, headers: &[(String, String)]) -> Error {
    let asked = headers.iter().find(|h| h.0 == "www-authenticate");
    if !address.has_login() {
        return wants_login(address);
    }
    let Some((_, asked)) = asked else {
        return Error::Unsupported(format!(
            "{} wants a login but doesn't say which kind. Set it to digest or basic in the camera's own settings.",
            address.host
        ));
    };
    let kind = field(asked, "algorithm")
        .or_else(|| asked.split(' ').next().map(str::to_owned))
        .unwrap_or_default();
    let kind: String = kind
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .take(20)
        .collect();
    Error::Unsupported(format!(
        "{} wants a kind of login Viewfinder doesn't have ({kind}). Set it to digest or basic in the camera's own settings.",
        address.host
    ))
}

/// The challenges in one `WWW-Authenticate` value, which can list several.
fn challenges(value: &str) -> Vec<&str> {
    // A new one opens with its kind, such as Digest, and then a space.
    let opens = |rest: &str| {
        let rest = rest.trim_start();
        let word = rest.split([' ', ',']).next().unwrap_or_default();
        let after = rest.get(word.len()..).unwrap_or_default();
        !word.is_empty()
            && !word.contains('=')
            && after.starts_with(' ')
            && !after.trim_start().starts_with('=')
    };
    let (mut quoted, mut escaped, mut from) = (false, false, 0);
    let mut all = Vec::new();
    for (i, c) in value.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            ',' if !quoted && opens(value.get(i + 1..).unwrap_or_default()) => {
                all.extend(value.get(from..i));
                from = i + 1;
            }
            _ => {}
        }
    }
    all.extend(value.get(from..));
    all.into_iter().map(str::trim).collect()
}

/// The value called `name` in a header, without its quotes.
fn field(header: &str, name: &str) -> Option<String> {
    let lower = header.to_ascii_lowercase();
    let at = lower
        .match_indices(&format!("{name}="))
        .map(|m| m.0)
        .find(|&i| {
            lower
                .get(..i)
                .is_some_and(|before| before.ends_with([' ', ',', '\t', ';']))
        })?;
    let value = header.get(at + name.len() + 1..)?;
    Some(
        value
            .strip_prefix('"')
            .map_or_else(
                || value.split([',', ';', ' ']).next(),
                |q| q.split('"').next(),
            )?
            .to_owned(),
    )
}

impl Login {
    pub(super) fn read(headers: &[(String, String)]) -> Option<Self> {
        let asks = || {
            headers
                .iter()
                .filter(|h| h.0 == "www-authenticate")
                .flat_map(|h| challenges(&h.1))
        };
        asks()
            .filter(|a| a.to_ascii_lowercase().starts_with("digest"))
            .find_map(|a| {
                let sha = match field(a, "algorithm") {
                    Some(x) if x.eq_ignore_ascii_case("sha-256") => true,
                    Some(x) if !x.eq_ignore_ascii_case("md5") => return None,
                    _ => false,
                };
                Some(Self::Digest {
                    realm: field(a, "realm")?,
                    nonce: field(a, "nonce")?,
                    opaque: field(a, "opaque"),
                    qop: field(a, "qop").is_some_and(|q| q.split(',').any(|q| q.trim() == "auth")),
                    sha,
                })
            })
            .or_else(|| {
                asks()
                    .any(|a| a.to_ascii_lowercase().starts_with("basic"))
                    .then_some(Self::Basic)
            })
    }

    pub(super) fn header(&self, a: &Address, method: &str, uri: &str, count: &mut Count) -> String {
        let (user, password) = (&a.user, &a.password);
        let Self::Digest {
            realm,
            nonce,
            opaque,
            qop,
            sha,
        } = self
        else {
            return format!(
                "Basic {}",
                to_base64(format!("{user}:{password}").as_bytes())
            );
        };
        let hash = |text: &str| hashed(*sha, text);
        let who = hash(&format!("{user}:{realm}:{password}"));
        let what = hash(&format!("{method}:{uri}"));
        let (answer, more) = if *qop {
            let count = count.next(nonce);
            let mine = hash(&format!("{nonce}{count}{:?}", Instant::now()));
            let answer = hash(&format!("{who}:{nonce}:{count:08x}:{mine}:auth:{what}"));
            (
                answer,
                format!(", qop=auth, nc={count:08x}, cnonce=\"{mine}\""),
            )
        } else {
            (hash(&format!("{who}:{nonce}:{what}")), String::new())
        };
        let opaque = opaque
            .as_ref()
            .map(|o| format!(", opaque=\"{o}\""))
            .unwrap_or_default();
        let kind = if *sha { ", algorithm=SHA-256" } else { "" };
        let user = user.replace('\\', "\\\\").replace('"', "\\\"");
        format!(
            "Digest username=\"{user}\", realm=\"{realm}\", nonce=\"{nonce}\", uri=\"{uri}\", response=\"{answer}\"{kind}{more}{opaque}"
        )
    }
}

struct Answer {
    code: u32,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Answer {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|h| h.0 == name)
            .map(|h| h.1.as_str())
    }

    fn stale(&self) -> bool {
        self.code == 401 && is_stale(&self.headers)
    }
}

/// What an answer or a camera's own request starts with.
const WORDS: [&str; 7] = [
    "RTSP",
    "OPTIONS",
    "GET_PARAMETER",
    "SET_PARAMETER",
    "ANNOUNCE",
    "REDIRECT",
    "TEARDOWN",
];

struct Client<'a> {
    address: &'a Address,
    feed: &'a Feed,
    link: BufReader<TcpStream>,
    login: Option<Login>,
    session: Option<String>,
    sent: u32,
    signed: Count,
    /// The login was signed again since the last keep-alive.
    renewed: bool,
    /// The channel the picture comes on, once it's on its way.
    channel: Option<u8>,
}

fn lost(e: &std::io::Error) -> Error {
    match e.kind() {
        ErrorKind::TimedOut | ErrorKind::WouldBlock => {
            Error::Failed("the network camera went quiet".into())
        }
        _ => Error::Disconnected,
    }
}

impl<'a> Client<'a> {
    fn connect(address: &'a Address, feed: &'a Feed) -> Result<Self> {
        let link = (address.host.as_str(), address.port)
            .to_socket_addrs()
            .ok()
            .into_iter()
            .flatten()
            .find_map(|to| TcpStream::connect_timeout(&to, PATIENCE).ok())
            .ok_or_else(|| unreachable(address))?;
        link.set_read_timeout(Some(PATIENCE)).ok();
        link.set_write_timeout(Some(PATIENCE)).ok();
        link.set_nodelay(true).ok();
        Ok(Self {
            address,
            feed,
            link: BufReader::with_capacity(64 << 10, link),
            login: None,
            session: None,
            sent: 0,
            signed: Count::default(),
            renewed: false,
            channel: None,
        })
    }

    fn send(&mut self, method: &str, uri: &str, extra: &str) -> Result<()> {
        self.sent += 1;
        let mut text = format!(
            "{method} {uri} RTSP/1.0\r\nCSeq: {}\r\nUser-Agent: Viewfinder\r\n",
            self.sent
        );
        if let Some(login) = &self.login {
            let answer = login.header(self.address, method, uri, &mut self.signed);
            write!(text, "Authorization: {answer}\r\n").ok();
        }
        if let Some(session) = &self.session {
            write!(text, "Session: {session}\r\n").ok();
        }
        text += extra;
        text += "\r\n";
        self.link
            .get_mut()
            .write_all(text.as_bytes())
            .map_err(|e| lost(&e))
    }

    fn line(&mut self) -> Result<String> {
        let mut raw = Vec::new();
        let n = (&mut self.link)
            .take(MAX_TEXT)
            .read_until(b'\n', &mut raw)
            .map_err(|e| lost(&e))?;
        if n == 0 {
            return Err(Error::Disconnected);
        }
        Ok(String::from_utf8_lossy(&raw).trim_end().to_owned())
    }

    fn exactly(&mut self, out: &mut Vec<u8>, n: u64) -> Result<()> {
        out.clear();
        let got = (&mut self.link)
            .take(n)
            .read_to_end(out)
            .map_err(|e| lost(&e))?;
        if got as u64 == n {
            Ok(())
        } else {
            Err(Error::Disconnected)
        }
    }

    /// Reads an answer whose first line is already in.
    fn answer(&mut self, first: &str) -> Result<Answer> {
        let code = first
            .strip_prefix("RTSP/")
            .and_then(|l| l.split(' ').nth(1))
            .and_then(|c| c.parse().ok())
            .ok_or_else(|| {
                Error::Unsupported(format!(
                    "{} port {} isn't an RTSP camera.",
                    self.address.host, self.address.port
                ))
            })?;
        self.rest(code)
    }

    /// Reads the headers and body after a first line.
    fn rest(&mut self, code: u32) -> Result<Answer> {
        let mut headers = Vec::new();
        for n in 0.. {
            let line = self.line()?;
            if line.is_empty() {
                break;
            }
            if n > 100 || self.feed.stopped() {
                return Err(Error::Failed(
                    "the network camera sent endless headers".into(),
                ));
            }
            if let Some((k, v)) = line.split_once(':') {
                headers.push((k.trim().to_ascii_lowercase(), v.trim().to_owned()));
            }
        }
        let mut answer = Answer {
            code,
            headers,
            body: Vec::new(),
        };
        let length = answer
            .header("content-length")
            .and_then(|l| l.parse().ok())
            .unwrap_or(0);
        if length > MAX_TEXT {
            return Err(Error::Failed(
                "the network camera sent a huge answer".into(),
            ));
        }
        let mut body = Vec::new();
        self.exactly(&mut body, length)?;
        answer.body = body;
        Ok(answer)
    }

    /// The next thing the camera sent, which is a packet and its channel, or an answer. Some
    /// cameras also send blank lines, and requests to see whether anyone is still there.
    ///
    /// A camera on a bad connection can cut a packet short, which leaves this in the middle of a
    /// later one. Once the picture is on its way, anything unknown is skipped up to the next
    /// packet that makes sense.
    fn next(&mut self, packet: &mut Vec<u8>) -> Result<std::result::Result<u8, Answer>> {
        let mut first = self.byte()?;
        loop {
            // Packets can keep coming while an answer never does.
            if self.feed.stopped() {
                return Err(Error::Disconnected);
            }
            if first == b'$' {
                let channel = self.byte()?;
                // The picture's own channel, and the one after it for its reports.
                if self.channel.is_some_and(|c| channel.wrapping_sub(c) > 1) {
                    first = channel;
                    continue;
                }
                let length = u16::from_be_bytes([self.byte()?, self.byte()?]);
                self.exactly(packet, length.into())?;
                return Ok(Ok(channel));
            }
            if first == b'\r' || first == b'\n' {
                first = self.byte()?;
                continue;
            }
            let mut start = String::from(char::from(first));
            if self.channel.is_some() {
                // One letter isn't enough to go by, since video is full of those.
                start.clear();
                while (first.is_ascii_uppercase() || first == b'_') && start.len() < 16 {
                    start.push(char::from(first));
                    first = self.byte()?;
                }
                if !WORDS.contains(&start.as_str()) {
                    if start.is_empty() {
                        first = self.byte()?;
                    }
                    continue;
                }
                start.push(char::from(first));
            }
            let line = format!("{start}{}", self.line()?);
            if !line.ends_with(" RTSP/1.0") {
                return self.answer(&line).map(Err);
            }
            let asked = self.rest(0)?;
            let number = asked.header("cseq").unwrap_or("0");
            let text = format!("RTSP/1.0 200 OK\r\nCSeq: {number}\r\n\r\n");
            self.link
                .get_mut()
                .write_all(text.as_bytes())
                .map_err(|e| lost(&e))?;
            first = self.byte()?;
        }
    }

    fn byte(&mut self) -> Result<u8> {
        let mut byte = [0];
        self.link.read_exact(&mut byte).map_err(|e| lost(&e))?;
        let [byte] = byte;
        Ok(byte)
    }

    /// Sends a request and waits for its answer, signing in if the camera asks.
    fn ask(&mut self, method: &str, uri: &str, extra: &str) -> Result<Answer> {
        // A camera can want a new nonce for each request without calling the old one stale.
        let (worked, mut renewed) = (self.login.is_some(), false);
        loop {
            self.send(method, uri, extra)?;
            let mut scrap = Vec::new();
            let answer = loop {
                if let Err(answer) = self.next(&mut scrap)? {
                    break answer;
                }
            };
            match answer.code {
                200..300 => return Ok(answer),
                401 if self.address.has_login()
                    && (self.login.is_none() || ((worked || answer.stale()) && !renewed)) =>
                {
                    renewed = self.login.is_some();
                    self.login = Some(
                        Login::read(&answer.headers)
                            .ok_or_else(|| unknown_login(self.address, &answer.headers))?,
                    );
                }
                401 => return Err(wants_login(self.address)),
                403 => return Err(forbidden(self.address, self.login.is_some())),
                404 => return Err(nothing_there(self.address)),
                code => {
                    return Err(Error::Unsupported(format!(
                        "{} answered {method} with error {code}.",
                        self.address.host
                    )));
                }
            }
        }
    }
}

impl Client<'_> {
    fn keep_alive(&mut self, base: &str) -> Result<()> {
        // The answer to the last one can get lost, so each has a renewal of its own.
        self.renewed &= self.login.is_none();
        self.send("OPTIONS", base, "")
    }

    /// Signs a refused keep-alive again. Not all cameras say that it's only the challenge that ran
    /// out.
    fn refused(&mut self, headers: &[(String, String)], base: &str) -> Result<()> {
        if std::mem::replace(&mut self.renewed, true) {
            // Refused with a new challenge too, so the password has changed. Cameras lock an
            // account after a few of those.
            self.login = None;
            return Ok(());
        }
        self.login = Login::read(headers).or_else(|| self.login.take());
        self.send("OPTIONS", base, "")
    }
}

/// The address the session itself gives for playing it, which some cameras insist on.
fn control(sdp: &str) -> Option<&str> {
    sdp.lines()
        .take_while(|l| !l.starts_with("m="))
        .find_map(|l| l.strip_prefix("a=control:"))
        .map(str::trim)
        .filter(|c| c.to_ascii_lowercase().starts_with("rtsp://"))
}

/// The video track in a session description.
#[derive(Debug, PartialEq, Eq)]
struct Track {
    kind: u8,
    codec: String,
    control: String,
    /// The decoder's settings, which some cameras send only here.
    sets: Vec<Vec<u8>>,
}

fn track(sdp: &str) -> Option<Track> {
    let mut lines = sdp
        .lines()
        .map(str::trim_end)
        .skip_while(|l| !l.starts_with("m=video"));
    let media = lines.next()?;
    let kind: u8 = media.split(' ').nth(3)?.parse().ok()?;
    let mut found = Track {
        kind,
        codec: String::new(),
        control: String::new(),
        sets: Vec::new(),
    };
    for line in lines.take_while(|l| !l.starts_with("m=")) {
        let Some((key, value)) = line.strip_prefix("a=").and_then(|l| l.split_once(':')) else {
            continue;
        };
        let mine = value.strip_prefix(&format!("{kind} "));
        match (key, mine) {
            ("control", _) => value.trim().clone_into(&mut found.control),
            ("rtpmap", Some(map)) => {
                found.codec = map.split('/').next()?.trim().to_ascii_uppercase();
            }
            ("fmtp", Some(settings)) => {
                let settings = format!(" {settings}");
                for name in [
                    "sprop-parameter-sets",
                    "sprop-vps",
                    "sprop-sps",
                    "sprop-pps",
                ] {
                    // Base64 never holds the separators these split on.
                    let Some((_, after)) = settings.split_once(&format!("{name}=")) else {
                        continue;
                    };
                    let list = after.split([';', ' ']).next().unwrap_or_default();
                    found.sets.extend(
                        list.split(',')
                            .filter_map(from_base64)
                            .filter(|s| !s.is_empty()),
                    );
                }
            }
            _ => {}
        }
    }
    Some(found)
}

/// Where to ask for a track, from its own `control` line and the address of the whole session.
fn resolve(base: &str, control: &str) -> String {
    if control.is_empty() || control == "*" {
        base.to_owned()
    } else if control.to_ascii_lowercase().starts_with("rtsp://") {
        control.to_owned()
    } else {
        format!(
            "{}/{}",
            base.trim_end_matches('/'),
            control.trim_start_matches('/')
        )
    }
}

/// How long a picture stays still after a lost packet, in RTP's 90 kHz. Each one builds on the
/// last, so the rest would smear until a key frame, but some cameras never send another.
const KEY_WAIT: u32 = 2 * 90_000;

/// Puts packets back together into whole pictures, each piece marked the way decoders want it.
#[derive(Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent facts about the picture so far"
)]
struct Joiner {
    hevc: bool,
    unit: Vec<u8>,
    time: u32,
    /// Whether `unit` can be decoded with nothing before it.
    key: bool,
    /// Who sends the video, as a camera can put its sound on the same channel.
    source: Option<[u8; 4]>,
    /// The number on the last packet from there.
    number: u16,
    /// Packets went missing since the last one that was used.
    missed: bool,
    /// When a packet went missing, until a key frame puts the picture right.
    gap: Option<u32>,
    /// `unit` has a hole in it.
    torn: bool,
}

impl Joiner {
    /// Adds an RTP packet, and hands `done` each picture that's then complete.
    fn push(
        &mut self,
        packet: &[u8],
        kind: u8,
        done: &mut dyn FnMut(&[u8]) -> Result<()>,
    ) -> Result<()> {
        let used = payload(packet, kind);
        self.count(packet, used.is_some());
        let Some((time, last, payload)) = used else {
            return Ok(());
        };
        let missed = std::mem::take(&mut self.missed);
        // Some cameras forget to mark a picture's last packet, but the time still moves on.
        if time != self.time {
            self.torn |= missed && !self.unit.is_empty();
            self.finish(done)?;
        }
        self.time = time;
        if missed {
            self.gap.get_or_insert(time);
            // What went missing can all be from the pictures before this one.
            self.torn = !(self.unit.is_empty() && self.opens(payload));
        }
        if self.unit.len() > MAX_FRAME {
            self.unit.clear();
        }
        self.add(payload);
        if last { self.finish(done) } else { Ok(()) }
    }

    /// Notes whether packets went missing before this one. A camera that never counts them up
    /// can't say.
    fn count(&mut self, packet: &[u8], used: bool) {
        let Some(&[_, _, a, b, _, _, _, _, ref source @ ..]) = packet.first_chunk::<12>() else {
            return;
        };
        let now = u16::from_be_bytes([a, b]);
        if self.source == Some(*source) {
            self.missed |= now != self.number && now != self.number.wrapping_add(1);
        } else if used {
            // The stream started over, so whatever the last sender hadn't finished is lost, and
            // its times mean nothing to this one.
            (self.missed, self.gap) = (self.source.is_some(), None);
            self.source = Some(*source);
        } else {
            return;
        }
        self.number = now;
    }

    /// Whether a packet's payload is the start of a picture. A bundle can't hold another one, and
    /// one that says it does isn't followed down.
    fn opens(&self, p: &[u8]) -> bool {
        // A slice says in its first bit whether it holds the picture's first block.
        let first = |data: &[u8]| data.first().is_some_and(|b| b & 0x80 != 0);
        match (self.hevc, p) {
            (false, [head, rest @ ..]) => match (head & 0x1F, rest) {
                (1 | 5, _) => first(rest),
                (6..=9, _) => true,
                (24, [_, _, piece @ ..]) => {
                    piece.first().is_some_and(|k| k & 0x1F != 24) && self.opens(piece)
                }
                (28, [flags, data @ ..]) => {
                    flags & 0x80 != 0 && matches!(flags & 0x1F, 1 | 5) && first(data)
                }
                _ => false,
            },
            (true, [head, _, rest @ ..]) => match (head >> 1 & 0x3F, rest) {
                (0..=31, _) => first(rest),
                (32..=35 | 39, _) => true,
                (48, [_, _, piece @ ..]) => {
                    piece.first().is_some_and(|k| k >> 1 & 0x3F != 48) && self.opens(piece)
                }
                (49, [flags, data @ ..]) => flags & 0x80 != 0 && flags & 0x3F < 32 && first(data),
                _ => false,
            },
            _ => false,
        }
    }

    /// Hands on the picture so far, unless it has a hole in it or builds on one that did.
    fn finish(&mut self, done: &mut dyn FnMut(&[u8]) -> Result<()>) -> Result<()> {
        let (key, torn) = (
            std::mem::take(&mut self.key),
            std::mem::take(&mut self.torn),
        );
        // Pictures can come out of order, and then the time goes back a little. Any further, and
        // the camera has set its clock.
        let waited = |since| {
            let moved = self.time.wrapping_sub(since).cast_signed();
            moved.unsigned_abs() > KEY_WAIT
        };
        if !torn && (key || self.gap.is_some_and(waited)) {
            self.gap = None;
        }
        let good = !torn && self.gap.is_none() && !self.unit.is_empty();
        let sent = if good { done(&self.unit) } else { Ok(()) };
        self.unit.clear();
        sent
    }

    /// Notes whether a piece that starts with `first` belongs to a key frame.
    fn mark(&mut self, first: u8) {
        self.key |= if self.hevc {
            (16..=21).contains(&(first >> 1 & 0x3F))
        } else {
            first & 0x1F == 5
        };
    }

    fn whole(&mut self, piece: &[u8]) {
        if let Some(&first) = piece.first() {
            self.mark(first);
            self.unit.extend(START);
            self.unit.extend_from_slice(piece);
        }
    }

    fn several(&mut self, mut rest: &[u8]) {
        while let [a, b, tail @ ..] = rest {
            let n = usize::from(u16::from_be_bytes([*a, *b]));
            let Some((piece, after)) = tail.split_at_checked(n) else {
                return;
            };
            self.whole(piece);
            rest = after;
        }
    }

    fn part(&mut self, header: &[u8], flags: u8, data: &[u8]) {
        if flags & 0x80 != 0 {
            self.mark(header.first().copied().unwrap_or_default());
            self.unit.extend(START);
            self.unit.extend_from_slice(header);
        }
        self.unit.extend_from_slice(data);
    }

    fn add(&mut self, p: &[u8]) {
        match (self.hevc, p) {
            (false, [first, rest @ ..]) => match (first & 0x1F, rest) {
                (1..=23, _) => self.whole(p),
                (24, _) => self.several(rest),
                (28, [flags, data @ ..]) => {
                    self.part(&[first & 0xE0 | flags & 0x1F], *flags, data);
                }
                _ => {}
            },
            (true, [first, second, rest @ ..]) => match (first >> 1 & 0x3F, rest) {
                (0..=47, _) => self.whole(p),
                (48, _) => self.several(rest),
                (49, [flags, data @ ..]) => {
                    let first = first & 0x81 | (flags & 0x3F) << 1;
                    self.part(&[first, *second], *flags, data);
                }
                _ => {}
            },
            _ => {}
        }
    }
}

/// An RTP packet's time, whether it ends a picture, and what it carries, if it's of `kind`.
fn payload(d: &[u8], kind: u8) -> Option<(u32, bool, &[u8])> {
    let (head, mut rest) = d.split_at_checked(12)?;
    let [flags, marked, _, _, t0, t1, t2, t3, ..] = *head else {
        return None;
    };
    if flags >> 6 != 2 || marked & 0x7F != kind {
        return None;
    }
    rest = rest.get(usize::from(flags & 0x0F) * 4..)?;
    if flags & 0x10 != 0 {
        let [_, _, a, b, tail @ ..] = rest else {
            return None;
        };
        rest = tail.get(usize::from(u16::from_be_bytes([*a, *b])) * 4..)?;
    }
    if flags & 0x20 != 0 {
        let pad = usize::from(*rest.last()?);
        rest = rest.get(..rest.len().checked_sub(pad)?)?;
    }
    let time = u32::from_be_bytes([t0, t1, t2, t3]);
    Some((time, marked & 0x80 != 0, rest))
}

pub(super) fn stream(address: &Address, feed: &Feed) -> Result<()> {
    let mut client = Client::connect(address, feed)?;
    let whole = address.bare();
    let described = client.ask("DESCRIBE", &whole, "Accept: application/sdp\r\n")?;
    let sdp = String::from_utf8_lossy(&described.body);
    let given = described
        .header("content-base")
        .or_else(|| described.header("content-location"))
        .filter(|b| b.contains("://"));
    let base = control(&sdp).or(given).unwrap_or(&whole).to_owned();
    let track = track(&sdp).ok_or_else(|| {
        Error::Unsupported(format!("{} has no video at that address.", address.host))
    })?;
    let hevc = track.codec == "H265";
    if !hevc && track.codec != "H264" {
        let codec = if track.codec.is_empty() {
            "an unknown kind of"
        } else {
            &track.codec
        };
        return Err(Error::Unsupported(format!(
            "{} sends {codec} video. Set it to H.264.",
            address.host
        )));
    }
    let decoder = Decoder::new(hevc)?;
    let setup = client.ask(
        "SETUP",
        &resolve(&base, &track.control),
        "Transport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n",
    )?;
    // The camera can pick other channels, and only the first carries the picture.
    let channel = setup
        .header("transport")
        .and_then(|t| field(t, "interleaved"))
        .and_then(|c| c.split('-').next()?.parse().ok())
        .unwrap_or(0);
    let session = setup.header("session").unwrap_or_default();
    let timeout: u64 = field(session, "timeout")
        .and_then(|t| t.parse().ok())
        .unwrap_or(60);
    let id = session.split(';').next().unwrap_or_default().trim();
    client.session = (!id.is_empty()).then(|| id.to_owned());
    client.channel = Some(channel);
    let ended = client
        .ask("PLAY", &base, "Range: npt=0.000-\r\n")
        .and_then(|_| watch(&mut client, &track, decoder, &base, timeout));
    // A camera can allow only a few sessions, and keeps one that isn't ended for a minute.
    client.send("TEARDOWN", &base, "").ok();
    ended
}

/// Decodes what a playing session sends until the feed stops.
fn watch(
    client: &mut Client<'_>,
    track: &Track,
    mut decoder: Decoder,
    base: &str,
    timeout: u64,
) -> Result<()> {
    let feed = client.feed;
    let mut joiner = Joiner {
        hevc: track.codec == "H265",
        ..Joiner::default()
    };
    for set in &track.sets {
        joiner.whole(set);
    }
    let sets = std::mem::take(&mut joiner.unit);
    let (mut packet, mut frame) = (Vec::new(), Vec::new());
    if !sets.is_empty() {
        decoder.decode(&sets, &mut frame)?;
    }
    let mut kept = Instant::now();
    while !feed.stopped() {
        // Cameras hang up on a session that goes quiet for its whole timeout.
        if kept.elapsed().as_secs() * 2 >= timeout.max(2) {
            kept = Instant::now();
            client.keep_alive(base)?;
        }
        match client.next(&mut packet)? {
            Ok(c) if Some(c) == client.channel => {
                joiner.push(&packet, track.kind, &mut |unit| {
                    if let Some(format) = decoder.decode(unit, &mut frame)? {
                        feed.post(&mut frame, format);
                    }
                    Ok(())
                })?;
            }
            Err(answer) if answer.code == 401 && client.address.has_login() => {
                client.refused(&answer.headers, base)?;
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::first;
    use super::*;
    use crate::Format;
    use std::net::TcpListener;

    /// One red 320 by 180 picture from x264, whose settings are in the description below.
    const SLICE: &[u8] = b"\x65\x88\x84\x04\xbf\xfe\xe8\xc9\xfc\xcb\x2b\x2f\xe3\xd4\x37\xb3\x46\x29\xb3\x49\xa7\x1c\xc2\x3d\x1d\x30\xea\xf5\x1c\xa3\xe4\x36\x8c\x45\xe5\x11\x0c\0\x06\x02\x28\xa1\x23\xc3\x6c\x88\x8b\xd5\x3b\x03\x90\0\0\x22\x60\xff\x8e\x2d\x94\xc9\x66\xf1\xa5\xc1";

    fn rtp(time: u32, last: bool, body: &[u8]) -> Vec<u8> {
        let mut p = vec![0x80, if last { 0xE0 } else { 0x60 }, 0, 0];
        p.extend(time.to_be_bytes());
        p.extend([1; 4]);
        p.extend(body);
        let mut d = b"$\x02".to_vec();
        d.extend((p.len() as u16).to_be_bytes());
        d.extend(p);
        d
    }

    /// A camera that wants a digest login, then plays the red picture in two pieces.
    fn camera() -> (u16, std::thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let camera = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut lines = BufReader::new(socket.try_clone().unwrap()).lines();
            let sdp = "v=0\r\nm=audio 0 RTP/AVP 0\r\na=control:track0\r\nm=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\na=fmtp:96 packetization-mode=1;sprop-parameter-sets=Z2QQDay4KDPz4CIAAAMAAgAAAwB4CA==,aO4PLIs=\r\na=control:track1\r\n";
            let mut asked = Vec::new();
            for reply in [
                "RTSP/1.0 401 No\r\nWWW-Authenticate: Basic realm=\"c\", Digest realm=\"c\", nonce=\"n\"\r\n\r\n".to_owned(),
                format!("RTSP/1.0 200 OK\r\nContent-Length: {}\r\n\r\n{sdp}", sdp.len()),
                "RTSP/1.0 401 No\r\nWWW-Authenticate: Digest realm=\"c\", nonce=\"n2\", stale=TRUE\r\n\r\n\r\n".to_owned(),
                "RTSP/1.0 200 OK\r\nSession: 77;timeout=60\r\nTransport: RTP/AVP/TCP;unicast;interleaved=2-3\r\n\r\n".to_owned(),
                "RTSP/1.0 200 OK\r\n\r\nGET_PARAMETER rtsp://h/live RTSP/1.0\r\nCSeq: 9\r\n\r\n".to_owned(),
            ] {
                let request: Vec<String> = lines
                    .by_ref()
                    .map_while(std::io::Result::ok)
                    .take_while(|l| !l.is_empty())
                    .collect();
                asked.push(request.join("\n"));
                socket.write_all(reply.as_bytes()).unwrap();
            }
            let (head, rest) = SLICE.split_first().unwrap();
            let (a, b) = rest.split_at(40);
            let fu = |flags: u8, data: &[u8]| {
                let mut p = vec![head & 0xE0 | 0x1C, flags | head & 0x1F];
                p.extend(data);
                p
            };
            // Cut short, so its length runs on into the packets after it.
            socket.write_all(b"$\x02\x01\xF4\x80\x60").unwrap();
            for time in 0..90 {
                socket
                    .write_all(&rtp(time * 3000, false, &fu(0x80, a)))
                    .unwrap();
                socket
                    .write_all(&rtp(time * 3000, true, &fu(0x40, b)))
                    .unwrap();
            }
            // Keeps the line open until the viewer hangs up.
            let after: Vec<String> = lines.map_while(std::io::Result::ok).collect();
            asked.push(after.join("\n"));
            asked
        });
        (port, camera)
    }

    #[test]
    fn a_red_picture_comes_through_red() {
        let (port, camera) = camera();
        let address = Address::parse(&format!("rtsp://bob:pw@127.0.0.1:{port}/live")).unwrap();
        let (cam, out, format) = first(&address).unwrap();
        let Format::Raw {
            pixels,
            width,
            height,
            bt709,
            full,
        } = format
        else {
            panic!("no picture");
        };
        assert_eq!((width, height), (320, 180), "the padding is cut off");
        let mut rgb = Vec::new();
        crate::convert::to_rgb(pixels, (width, height), (bt709, full), &out, &mut rgb).unwrap();
        let [r, g, b] = rgb.as_chunks::<3>().0.get(320 * 90).copied().unwrap();
        assert!(r > 235 && g < 20 && b < 20, "{r} {g} {b}");
        drop(cam);
        let mut asked = camera.join().unwrap();
        let after = asked.pop().unwrap();
        assert!(after.starts_with("RTSP/1.0 200 OK\nCSeq: 9"), "{after}");
        let starts: Vec<&str> = asked
            .iter()
            .map(|a| a.split(" RTSP/1.0").next().unwrap_or_default())
            .collect();
        let live = format!("rtsp://127.0.0.1:{port}/live");
        assert_eq!(
            starts,
            [
                format!("DESCRIBE {live}"),
                format!("DESCRIBE {live}"),
                format!("SETUP {live}/track1"),
                format!("SETUP {live}/track1"),
                format!("PLAY {live}"),
            ]
        );
        assert!(
            after.contains(&format!("\nTEARDOWN {live} RTSP/1.0")),
            "{after}"
        );
        assert!(
            asked
                .iter()
                .skip(1)
                .all(|a| a.contains("Authorization: Digest ")),
            "{asked:?}"
        );
        assert!(asked.last().is_some_and(|a| a.contains("Session: 77")));
    }

    #[test]
    fn a_lost_answer_does_not_lose_the_login() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let address = Address::parse(&format!("rtsp://bob:pw@127.0.0.1:{port}/live")).unwrap();
        let feed = Feed::default();
        let mut client = Client::connect(&address, &feed).unwrap();
        let challenge = "Digest realm=\"c\", nonce=\"n\"".to_owned();
        let headers = [("www-authenticate".to_owned(), challenge)];
        for _ in 0..3 {
            client.keep_alive("rtsp://h/live").unwrap();
            client.refused(&headers, "rtsp://h/live").unwrap();
            assert!(client.login.is_some(), "the answer to this one is lost");
        }
        client.refused(&headers, "rtsp://h/live").unwrap();
        assert!(client.login.is_none(), "the password has changed");
        client.keep_alive("rtsp://h/live").unwrap();
        client.refused(&headers, "rtsp://h/live").unwrap();
        assert!(client.login.is_none(), "or the account gets locked");
    }

    #[test]
    fn logins_match_the_rfcs() {
        let a = Address::parse("rtsp://Mufasa:Circle%20Of%20Life@h/dir/index.html").unwrap();
        // The example in RFC 2617 with a shorter realm and no qop, worked out by Python's hashlib.
        let asks = |more: &str| {
            let text = format!(
                "Digest realm=\"testrealm\", nonce=\"dcd98b7102dd2f0e8b11d0f600bfb0c093\"{more}"
            );
            vec![("www-authenticate".to_owned(), text)]
        };
        let answer = |more: &str| {
            Login::read(&asks(more)).unwrap().header(
                &a,
                "GET",
                "/dir/index.html",
                &mut Count::default(),
            )
        };
        assert!(answer("").contains("response=\"08fe934384b071e0a4fdeda5e2da084c\""));
        let sha = answer(", algorithm=SHA-256");
        assert!(sha.contains("response=\"e59571766638caa3c4f0f14ad932db15617eb137b48940a450aa7e965da0d37d\", algorithm=SHA-256"));
        let odd = asks(", algorithm=SHA-512-256");
        assert_eq!(Login::read(&odd), None);
        let why = unknown_login(&a, &odd);
        assert!(matches!(why, Error::Unsupported(s) if s.contains("(SHA-512-256)")));
        let basic = Address::parse("rtsp://Aladdin:open%20sesame@h/").unwrap();
        assert_eq!(
            Login::Basic.header(&basic, "GET", "/", &mut Count::default()),
            "Basic QWxhZGRpbjpvcGVuIHNlc2FtZQ=="
        );
        assert_eq!(to_base64(b"ab"), "YWI=");
        assert_eq!(from_base64("YWI="), Some(b"ab".to_vec()));
        assert_eq!(from_base64(""), None);
    }

    #[test]
    fn a_new_nonce_starts_the_count_again() {
        let mut count = Count::default();
        let sent = ["a", "a", "b", "b", "a"].map(|nonce| count.next(nonce));
        assert_eq!(sent, [1, 2, 1, 2, 1]);
    }

    #[test]
    fn joins_h265_and_bundled_pieces() {
        let mut j = Joiner {
            hevc: true,
            ..Joiner::default()
        };
        j.add(&[48 << 1, 1, 0, 2, 0x40, 1, 0, 1, 7]);
        j.add(&[49 << 1, 1, 0x93, 5]);
        j.add(&[49 << 1, 1, 0x53, 6]);
        assert_eq!(
            j.unit,
            [
                0,
                0,
                0,
                1,
                0x40,
                1,
                0,
                0,
                0,
                1,
                7,
                0,
                0,
                0,
                1,
                19 << 1,
                1,
                5,
                6
            ]
        );
        j.unit.clear();
        j.add(&[48 << 1, 1, 0, 9, 1]);
        assert!(j.unit.is_empty(), "a length past the end");
    }

    #[test]
    fn a_lost_packet_stills_the_picture_until_a_key_frame() {
        let mut j = Joiner::default();
        let mut shown: Vec<u8> = Vec::new();
        // The packet's number, time, whether it ends a picture, and its kind of slice.
        let mut push = |number: u8, time: u32, last: bool, slice: u8| {
            let mut p = vec![0x80, if last { 0xE0 } else { 0x60 }, 0, number];
            p.extend((time * 3000).to_be_bytes());
            p.extend([0, 0, 0, 0, slice, number]);
            j.push(&p, 96, &mut |unit| {
                shown.extend(unit.last());
                Ok(())
            })
            .unwrap();
        };
        push(1, 0, true, 5);
        push(2, 1, true, 1);
        // Number 4 is lost from the middle of a picture.
        push(3, 2, false, 1);
        push(5, 2, true, 1);
        push(6, 3, true, 1);
        push(7, 4, true, 5);
        push(8, 5, true, 1);
        // Another goes missing, and no key frame ever comes.
        push(10, 6, true, 1);
        push(11, 60, true, 1);
        push(12, 67, true, 1);
        push(13, 68, true, 1);
        assert_eq!(shown, [1, 2, 7, 8, 12, 13]);
    }

    /// Each packet is its number, its time in pictures, its sender, and its payload, and is the
    /// last of its picture. Gives the last byte of every picture shown.
    fn shown(packets: &[(u8, u32, u8, &[u8])]) -> Vec<u8> {
        let mut j = Joiner::default();
        let mut shown = Vec::new();
        for (number, time, source, body) in packets {
            let kind = if *source == 0 { 0xE0 } else { 0x88 };
            let mut p = vec![0x80, kind, 0, *number];
            p.extend((time * 3000).to_be_bytes());
            p.extend([0, 0, 0, *source]);
            p.extend(*body);
            j.push(&p, 96, &mut |unit| {
                shown.extend(unit.last());
                Ok(())
            })
            .unwrap();
        }
        shown
    }

    #[test]
    fn sound_on_the_same_channel_is_not_a_gap() {
        let packets: [(u8, u32, u8, &[u8]); 5] = [
            (52, 0, 0, &[5, 0x80, 1]),
            (19, 7, 9, &[1]),
            (20, 8, 9, &[1]),
            (53, 1, 0, &[1, 0x80, 2]),
            (54, 2, 0, &[1, 0x80, 3]),
        ];
        assert_eq!(shown(&packets), [1, 2, 3]);
    }

    #[test]
    fn a_new_sender_starts_with_a_key_frame() {
        let mut j = Joiner::default();
        let mut shown: Vec<u8> = Vec::new();
        for (source, marked, time, body) in [
            (1, 0xE0, 0_u32, [5, 0x80, 1]),
            // This one never ends.
            (1, 0x60, 3000, [1, 0x80, 2]),
            (2, 0xE0, 900_000, [1, 0x80, 3]),
            (2, 0xE0, 903_000, [5, 0x80, 4]),
        ] {
            let mut p = vec![0x80, marked, 0, 0];
            p.extend(time.to_be_bytes());
            p.extend([0, 0, 0, source]);
            p.extend(body);
            j.push(&p, 96, &mut |unit| {
                shown.extend(unit.last());
                Ok(())
            })
            .unwrap();
        }
        assert_eq!(shown, [1, 4]);
    }

    #[test]
    fn a_clock_set_back_ends_the_wait() {
        let packets: [(u8, u32, u8, &[u8]); 3] = [
            (1, 200, 0, &[5, 0x80, 1]),
            (3, 210, 0, &[1, 0x80, 2]),
            (4, 10, 0, &[1, 0x80, 3]),
        ];
        assert_eq!(shown(&packets), [1, 3]);
    }

    #[test]
    fn bundles_inside_bundles_are_not_followed() {
        let nested = [0x18, 0, 0].repeat(20_000);
        assert!(!Joiner::default().opens(&nested));
        assert!(Joiner::default().opens(&[24, 0, 2, 0x65, 0x80]));
    }

    #[test]
    fn a_whole_key_frame_after_a_gap_is_shown() {
        let key: [(u8, u32, u8, &[u8]); 3] = [
            (1, 0, 0, &[5, 0x80, 1]),
            (9, 3, 0, &[0x7C, 0x85, 0x80, 2]),
            (10, 4, 0, &[1, 0x80, 3]),
        ];
        assert_eq!(shown(&key), [1, 2, 3]);
        let cut: [(u8, u32, u8, &[u8]); 2] =
            [(1, 0, 0, &[5, 0x80, 1]), (9, 3, 0, &[0x7C, 5, 0x80, 2])];
        assert_eq!(shown(&cut), [1], "its start is missing");
    }

    #[test]
    fn an_earlier_time_does_not_end_the_wait() {
        let packets: [(u8, u32, u8, &[u8]); 4] = [
            (1, 0, 0, &[5, 0x80, 1]),
            (3, 6, 0, &[1, 0, 2]),
            (4, 4, 0, &[1, 0x80, 3]),
            (5, 5, 0, &[1, 0x80, 4]),
        ];
        assert_eq!(shown(&packets), [1]);
    }

    #[test]
    fn a_header_can_hold_several_logins() {
        let basic = "Basic realm=\"a, b c\"";
        let digest = "Digest realm = \"x\\\", Basic y\", nonce=\"n\", qop=\"auth,auth-int\"";
        assert_eq!(
            challenges(&format!("{basic}, {digest}")),
            [basic, digest],
            "commas and words in quotes don't start another"
        );
        let bare = "Digest realm=\"cam\", qop=auth,auth-int, nonce=\"abc\"";
        assert_eq!(challenges(bare), [bare]);
    }

    #[test]
    fn a_session_can_give_its_own_address() {
        let sdp = "v=0\r\na=control:rtsp://h/live?a=1\r\nm=video 0 RTP/AVP 96\r\na=control:rtsp://h/t\r\n";
        assert_eq!(control(sdp), Some("rtsp://h/live?a=1"));
        assert_eq!(control("a=control:*\r\nm=video 0 RTP/AVP 96\r\n"), None);
        assert_eq!(
            control("m=video 0 RTP/AVP 96\r\na=control:rtsp://h/t\r\n"),
            None
        );
    }

    #[test]
    fn broken_packets_are_dropped() {
        let good = [0x80, 0xE0, 0, 0, 0, 0, 0, 9, 1, 1, 1, 1, 5];
        assert_eq!(payload(&good, 96), Some((9, true, &[5][..])));
        assert_eq!(payload(&good, 97), None);
        let mut padded = good;
        padded[0] = 0xA0;
        assert_eq!(payload(&padded, 96), None, "more padding than packet");
        let mut extended = good;
        extended[0] = 0x90;
        assert_eq!(payload(&extended, 96), None);
        assert_eq!(payload(&good[..11], 96), None);
    }

    #[test]
    fn finds_the_video_track() {
        assert_eq!(track("v=0\r\nm=audio 0 RTP/AVP 0\r\n"), None);
        let t = track("m=video 0 RTP/AVP 26\r\na=control:rtsp://h/x\r\n").unwrap();
        assert_eq!((t.kind, t.codec.as_str()), (26, ""));
        assert_eq!(resolve("rtsp://h/live/", &t.control), "rtsp://h/x");
        assert_eq!(resolve("rtsp://h/live/", "track1"), "rtsp://h/live/track1");
        assert_eq!(resolve("rtsp://h/live", "*"), "rtsp://h/live");
    }
}

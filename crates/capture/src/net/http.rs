//! Motion JPEG and snapshots through `WinHTTP`, which brings HTTPS and redirects.

use std::cell::RefCell;
use std::ffi::c_void;
use std::ptr::null_mut;
use std::time::{Duration, Instant};

use windows::Win32::Networking::WinHttp::{
    ERROR_WINHTTP_INVALID_SERVER_RESPONSE, ERROR_WINHTTP_SECURE_FAILURE,
    WINHTTP_ACCESS_TYPE_NO_PROXY, WINHTTP_ADDREQ_FLAG_ADD, WINHTTP_DISABLE_AUTHENTICATION,
    WINHTTP_DISABLE_REDIRECTS, WINHTTP_FLAG_SECURE, WINHTTP_OPEN_REQUEST_FLAGS,
    WINHTTP_OPTION_DISABLE_FEATURE, WINHTTP_OPTION_URL, WINHTTP_QUERY_CONTENT_TYPE,
    WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_LOCATION, WINHTTP_QUERY_STATUS_CODE,
    WINHTTP_QUERY_WWW_AUTHENTICATE, WinHttpAddRequestHeaders, WinHttpCloseHandle, WinHttpConnect,
    WinHttpOpen, WinHttpOpenRequest, WinHttpQueryDataAvailable, WinHttpQueryHeaders,
    WinHttpQueryOption, WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest,
    WinHttpSetOption, WinHttpSetTimeouts,
};
use windows_core::{HSTRING, PCWSTR, w};

use super::address::Scheme;
use super::rtsp::{Count, Login, is_stale, unknown_login};
use super::{
    Address, Feed, MAX_FRAME, PATIENCE, STEP, forbidden, nothing_there, unreachable, wants_login,
};
use crate::ptp::jpeg_end;
use crate::{Error, Format, Result};

/// Apps get 30 fps, so asking a snapshot address any faster only warms the camera.
const SNAPSHOT_GAP: Duration = Duration::from_millis(33);

struct Handle(*mut c_void);

impl Handle {
    fn new(h: *mut c_void) -> Result<Self> {
        if h.is_null() {
            let e = windows_core::Error::from_thread();
            return Err(Error::Failed(format!(
                "Windows couldn't start the request ({e})"
            )));
        }
        Ok(Self(h))
    }
}

impl Drop for Handle {
    #[expect(unsafe_code, reason = "closing a WinHTTP handle is a Win32 call")]
    fn drop(&mut self) {
        // SAFETY: WinHTTP made the handle, and this is its only owner.
        unsafe { WinHttpCloseHandle(self.0) }.ok();
    }
}

struct Session {
    handle: Handle,
    signed: RefCell<Count>,
    /// The login that last worked and where, so a snapshot camera isn't asked twice each time.
    known: RefCell<Option<(Login, Address)>>,
}

/// A request and its connection, declared so the request closes first.
struct Request {
    handle: Handle,
    _connection: Handle,
}

#[expect(unsafe_code, reason = "WinHTTP is a C interface")]
fn session() -> Result<Session> {
    let null = PCWSTR::null();
    // SAFETY: the agent is a static and the rest is null.
    let handle = Handle::new(unsafe {
        WinHttpOpen(
            w!("Viewfinder"),
            WINHTTP_ACCESS_TYPE_NO_PROXY,
            null,
            null,
            0,
        )
    })?;
    let ms = PATIENCE.as_millis() as i32;
    // SAFETY: the session is live.
    unsafe { WinHttpSetTimeouts(handle.0, ms, ms, ms, ms) }.ok();
    Ok(Session {
        handle,
        signed: RefCell::default(),
        known: RefCell::default(),
    })
}

#[expect(unsafe_code, reason = "WinHTTP is a C interface")]
fn status(request: &Request) -> u32 {
    let (mut code, mut size) = (0_u32, 4);
    // SAFETY: the flag asks for a number, and `code` holds the 4 bytes `size` says.
    unsafe {
        WinHttpQueryHeaders(
            request.handle.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some((&raw mut code).cast()),
            &raw mut size,
            null_mut(),
        )
    }
    .ok();
    code
}

/// The header Windows numbers `which`, or the next one of the same name for a higher `index`.
#[expect(unsafe_code, reason = "WinHTTP is a C interface")]
fn header(request: &Request, which: u32, mut index: u32) -> Option<String> {
    let mut text = [0_u16; 2048];
    let mut size = size_of_val(&text) as u32;
    // SAFETY: `size` says how many bytes `text` holds, and a longer header fails instead.
    unsafe {
        WinHttpQueryHeaders(
            request.handle.0,
            which,
            PCWSTR::null(),
            Some(text.as_mut_ptr().cast()),
            &raw mut size,
            &raw mut index,
        )
    }
    .ok()?;
    text.get(..(size >> 1) as usize)
        .map(String::from_utf16_lossy)
}

/// Where redirects ended up.
#[expect(unsafe_code, reason = "WinHTTP is a C interface")]
fn landed(request: &Request) -> Option<Address> {
    let mut text = [0_u16; 4096];
    let mut size = size_of_val(&text) as u32;
    // SAFETY: `size` says how many bytes `text` holds, and a longer address fails instead.
    unsafe {
        WinHttpQueryOption(
            request.handle.0,
            WINHTTP_OPTION_URL,
            Some(text.as_mut_ptr().cast()),
            &raw mut size,
        )
    }
    .ok()?;
    let text = String::from_utf16_lossy(text.get(..(size >> 1) as usize)?);
    Address::parse(text.trim_end_matches('\0'))
}

fn failed(address: &Address) -> impl Fn(windows_core::Error) -> Error + '_ {
    move |e| {
        if e.code().0 as u32 & 0xFFFF == ERROR_WINHTTP_SECURE_FAILURE {
            return Error::Unsupported(format!(
                "Windows doesn't trust the certificate {} uses. On your own network, an http address skips it.",
                address.host
            ));
        }
        if e.code().0 as u32 & 0xFFFF == ERROR_WINHTTP_INVALID_SERVER_RESPONSE {
            return Error::Unsupported(format!(
                "{} port {} answers, but not as a web page would. If it's an RTSP camera, start the address with rtsp://.",
                address.host, address.port
            ));
        }
        unreachable(address)
    }
}

#[expect(unsafe_code, reason = "WinHTTP is a C interface")]
fn ask(session: &Session, address: &Address, login: Option<&str>) -> Result<Request> {
    let refused = |e| Error::Failed(format!("Windows couldn't start the request ({e})"));
    let (host, path) = (
        HSTRING::from(address.bracketed()),
        HSTRING::from(&address.path),
    );
    let null = PCWSTR::null();
    let flags = if address.scheme == Scheme::Https {
        WINHTTP_FLAG_SECURE
    } else {
        WINHTTP_OPEN_REQUEST_FLAGS::default()
    };
    // SAFETY: the session is live and `host` outlives the call.
    let connection =
        Handle::new(unsafe { WinHttpConnect(session.handle.0, &host, address.port, 0) })?;
    // SAFETY: the connection is live and `path` outlives the call.
    let handle = Handle::new(unsafe {
        WinHttpOpenRequest(
            connection.0,
            w!("GET"),
            &path,
            null,
            null,
            std::ptr::null(),
            flags,
        )
    })?;
    // Left on, Windows signs in as the current user to any device whose name has no dot. A
    // redirect would also carry the camera's login off to wherever it points.
    let off = if login.is_some() {
        WINHTTP_DISABLE_AUTHENTICATION | WINHTTP_DISABLE_REDIRECTS
    } else {
        WINHTTP_DISABLE_AUTHENTICATION
    };
    // SAFETY: the request is live, and the option is this 4 byte number.
    unsafe {
        WinHttpSetOption(
            Some(handle.0),
            WINHTTP_OPTION_DISABLE_FEATURE,
            Some(&off.to_ne_bytes()),
        )
    }
    .map_err(refused)?;
    if let Some(login) = login {
        let line: Vec<u16> = format!("Authorization: {login}").encode_utf16().collect();
        // SAFETY: the request is live, and the call takes the length along with `line`.
        unsafe { WinHttpAddRequestHeaders(handle.0, &line, WINHTTP_ADDREQ_FLAG_ADD) }
            .map_err(refused)?;
    }
    // SAFETY: the request is live and has no body.
    unsafe {
        WinHttpSendRequest(handle.0, None, None, 0, 0, 0)
            .and_then(|()| WinHttpReceiveResponse(handle.0, null_mut()))
    }
    .map_err(failed(address))?;
    Ok(Request {
        handle,
        _connection: connection,
    })
}

/// What kinds of login a refusal asks for.
fn asks(refused: &Request) -> Vec<(String, String)> {
    (0..8)
        .map_while(|i| header(refused, WINHTTP_QUERY_WWW_AUTHENTICATE, i))
        .map(|h| ("www-authenticate".to_owned(), h))
        .collect()
}

/// The sentence for a redirect to somewhere the login wasn't meant for.
fn held_back(address: &Address, to: &Address) -> Error {
    Error::Unsupported(format!(
        "{} sends Viewfinder on to {} port {}, which didn't get the user name and password. If that's the camera too, enter its address instead.",
        address.host, to.host, to.port
    ))
}

/// Asks again with the login, unless the camera sent the request on to another service.
fn sign_in(session: &Session, address: &Address, refused: &Request) -> Result<Request> {
    let to = landed(refused).unwrap_or_else(|| address.clone());
    if !address.has_login() {
        return Err(wants_login(address));
    }
    if !address.trusts(&to) {
        return Err(held_back(address, &to));
    }
    let asks = asks(refused);
    let login = Login::read(&asks).ok_or_else(|| unknown_login(address, &asks))?;
    let request = signed(session, address, &login, &to)?;
    // What a redirect led to can be one old snapshot, so only the typed address is kept.
    if status(&request) == 200 && to.path == address.path {
        session.known.replace(Some((login, to)));
    }
    Ok(request)
}

fn signed(session: &Session, address: &Address, login: &Login, to: &Address) -> Result<Request> {
    let mut to = to.clone();
    // Windows would take the login along to anywhere, so these are followed by hand.
    for _ in 0..5 {
        let login = login.header(address, "GET", &to.path, &mut session.signed.borrow_mut());
        let request = ask(session, &to, Some(&login))?;
        if !(300..400).contains(&status(&request)) {
            return Ok(request);
        }
        let next = header(&request, WINHTTP_QUERY_LOCATION, 0).and_then(|l| to.follow(&l));
        let Some(next) = next else {
            return Ok(request);
        };
        if !address.trusts(&next) {
            return Err(held_back(address, &next));
        }
        to = next;
    }
    Err(Error::Unsupported(format!(
        "{} keeps sending Viewfinder on to another address.",
        address.host
    )))
}

fn get(session: &Session, address: &Address) -> Result<Request> {
    // Forgotten as soon as it stops working, since the camera then gives a new challenge.
    if let Some((login, to)) = session.known.take() {
        let request = signed(session, address, &login, &to)?;
        if status(&request) == 200 {
            session.known.replace(Some((login, to)));
            return Ok(request);
        }
    }
    let mut request = ask(session, address, None)?;
    let signed = status(&request) == 401;
    if signed {
        let first = landed(&request);
        request = sign_in(session, address, &request)?;
        // A redirect past the login means it was right, but the new place can want its own.
        let moved = landed(&request) != first;
        if status(&request) == 401 && (moved || is_stale(&asks(&request))) {
            request = sign_in(session, address, &request)?;
        }
    }
    match status(&request) {
        200..300 => Ok(request),
        401 => Err(wants_login(address)),
        403 => Err(forbidden(address, signed)),
        404 => Err(nothing_there(address)),
        code => Err(Error::Unsupported(format!(
            "{} answered with error {code}.",
            address.host
        ))),
    }
}

/// Adds whatever has come to `out`, and returns false at the end.
#[expect(unsafe_code, reason = "WinHTTP is a C interface")]
fn read(request: &Request, out: &mut Vec<u8>) -> Result<bool> {
    const CHUNK: u32 = 64 << 10;
    let lost = |_| Error::Disconnected;
    let mut ready = 0;
    // SAFETY: the request is live. Reading more than is ready would wait to fill the buffer.
    unsafe { WinHttpQueryDataAvailable(request.handle.0, &raw mut ready) }.map_err(lost)?;
    if ready == 0 {
        return Ok(false);
    }
    let (at, want, mut got) = (out.len(), ready.min(CHUNK), 0);
    out.resize(at + want as usize, 0);
    let to = out.get_mut(at..).unwrap_or_default();
    // SAFETY: `to` holds the `want` bytes just added.
    unsafe { WinHttpReadData(request.handle.0, to.as_mut_ptr().cast(), want, &raw mut got) }
        .map_err(lost)?;
    out.truncate(at + got as usize);
    Ok(got > 0)
}

/// Cuts whole JPEGs out of a stream. It goes by the pictures themselves, because cameras get
/// the boundary and length lines between them wrong in every possible way.
#[derive(Default)]
struct Cutter {
    held: Vec<u8>,
    /// How much of `held` has been searched for the start of a picture.
    seen: usize,
    /// How much of the picture at the front has been searched for its end. A big one comes in
    /// hundreds of pieces, and searching it all for each is slower than the camera.
    looked: usize,
    /// Its pictures end the way they should, so one that doesn't was cut short.
    clean: bool,
}

impl Cutter {
    /// Takes out the newest whole picture and drops everything before it.
    fn cut(&mut self, out: &mut Vec<u8>) -> bool {
        let mut found = false;
        loop {
            let tail = self.held.get(self.seen..).unwrap_or_default();
            let Some(start) = tail.windows(3).position(|w| w == [0xFF, 0xD8, 0xFF]) else {
                let keep = self.held.len().min(2);
                self.held.drain(..self.held.len() - keep);
                (self.seen, self.looked) = (0, 0);
                return found;
            };
            let before = self.seen + start;
            self.held.drain(..before);
            self.seen = 0;
            if before > 0 {
                self.looked = 0;
            }
            // Far enough back for a mark split between two pieces.
            let from = self.looked.saturating_sub(6).max(2);
            self.looked = self.held.len();
            let new = self.held.get(from..).unwrap_or_default();
            let ends = new.windows(2).any(|w| w == [0xFF, 0xD9]);
            if let Some(end) = ends.then(|| jpeg_end(&self.held)).flatten() {
                out.clear();
                out.extend(self.held.drain(..end));
                self.looked = 0;
                (found, self.clean) = (true, true);
                continue;
            }
            // A picture cut short is skipped once the next one's header has come. Some cameras
            // leave the end off every picture, and those decode as they are.
            let next = new.windows(7).position(|w| {
                w.ends_with(b"\xFF\xD8\xFF")
                    && (w.starts_with(b"\r\n\r\n") || w.get(2..4) == Some(b"\n\n"))
            });
            match next {
                Some(n) if !self.clean => {
                    out.clear();
                    out.extend(self.held.drain(..from + n + 4));
                    self.looked = 0;
                    found = true;
                }
                Some(n) => self.seen = from + n + 4,
                None if self.held.len() > MAX_FRAME => {
                    self.held.clear();
                    self.looked = 0;
                }
                None => return found,
            }
        }
    }

    fn started(&self) -> bool {
        self.held.starts_with(&[0xFF, 0xD8, 0xFF])
    }
}

/// Passes on every picture in one reply, and returns whether there was one and whether the reply
/// was a stream of them.
fn reply(
    session: &Session,
    address: &Address,
    feed: &Feed,
    frame: &mut Vec<u8>,
    cutter: &mut Cutter,
) -> Result<(bool, bool)> {
    let request = get(session, address)?;
    let kind = header(&request, WINHTTP_QUERY_CONTENT_TYPE, 0)
        .unwrap_or_default()
        .to_ascii_lowercase();
    cutter.held.clear();
    (cutter.seen, cutter.looked) = (0, 0);
    let mut any = false;
    while !feed.stopped() {
        let more = match read(&request, &mut cutter.held) {
            // Some cameras give a length that's too long, but the picture came.
            Err(_) if any => break,
            more => more?,
        };
        let mut whole = cutter.cut(frame);
        if !whole && !more && !any && !cutter.clean && cutter.started() {
            std::mem::swap(frame, &mut cutter.held);
            whole = true;
        }
        if whole {
            any = true;
            feed.post(frame, Format::Jpeg);
        }
        // A page isn't worth reading to the end. Neither is what follows a snapshot, as a camera
        // that gives no length can keep the line open.
        let done = if any { "image/" } else { "text/" };
        // Some scripts send their picture as text.
        if !more || kind.starts_with(done) && (any || !cutter.started()) {
            break;
        }
    }
    Ok((any, kind.starts_with("multipart/")))
}

#[expect(
    clippy::disallowed_methods,
    reason = "runs on the network camera's own thread"
)]
pub(super) fn stream(address: &Address, feed: &Feed) -> Result<()> {
    let session = session()?;
    let (mut frame, mut cutter) = (Vec::new(), Cutter::default());
    let mut works = false;
    while !feed.stopped() {
        let asked = Instant::now();
        let (any, endless) = match reply(&session, address, feed, &mut frame, &mut cutter) {
            // One bad snapshot is worth asking again, and `Network` gives up on a run of them.
            Err(e) if !works || matches!(e, Error::Login(_)) => return Err(e),
            Err(_) => (false, false),
            Ok(got) => got,
        };
        works |= any;
        if !works && !feed.stopped() {
            return Err(Error::Unsupported(format!(
                "That address on {} isn't video. Use the camera's own MJPEG, snapshot, or RTSP address.",
                address.host
            )));
        }
        if endless {
            return Err(Error::Disconnected);
        }
        let gap = if any { SNAPSHOT_GAP } else { STEP };
        std::thread::sleep(gap.saturating_sub(asked.elapsed()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::first;
    use super::*;
    use crate::Source as _;
    use crate::ptp::tests::tricky_jpeg;
    use std::io::{BufRead, BufReader, Write};
    use std::net::{TcpListener, TcpStream};

    fn request(socket: &TcpStream) -> String {
        let lines: Vec<String> = BufReader::new(socket)
            .lines()
            .map_while(std::io::Result::ok)
            .take_while(|l| !l.is_empty())
            .collect();
        lines.join("\n")
    }

    /// Answers each request with the next of `replies`, and returns what was asked for.
    fn serve(replies: Vec<Vec<u8>>) -> (u16, std::thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let served = std::thread::spawn(move || {
            let mut asked = Vec::new();
            for reply in replies {
                let (mut socket, _) = listener.accept().unwrap();
                asked.push(request(&socket));
                socket.write_all(&reply).unwrap();
            }
            asked
        });
        (port, served)
    }

    fn at(port: u16, login: &str) -> Address {
        Address::parse(&format!("http://{login}127.0.0.1:{port}/video")).unwrap()
    }

    fn multipart(frames: usize) -> Vec<u8> {
        let mut d =
            b"HTTP/1.1 200 OK\r\nContent-Type: multipart/x-mixed-replace; boundary=x\r\n\r\n"
                .to_vec();
        for _ in 0..frames {
            d.extend(b"--x\r\nContent-Type: image/jpeg\r\n\r\n");
            d.extend(tricky_jpeg());
            d.extend(b"\r\n");
        }
        d
    }

    #[test]
    fn motion_jpeg_behind_a_login() {
        let asks = b"HTTP/1.1 401 No\r\nWWW-Authenticate: Digest realm=\"cam\", nonce=\"n1\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        let (port, served) = serve(vec![asks.to_vec(), multipart(3)]);
        let (_cam, out, format) = first(&at(port, "bob:pw@")).unwrap();
        assert_eq!((out, format), (tricky_jpeg(), Format::Jpeg));
        let asked = served.join().unwrap();
        let [first, second] = asked.as_slice() else {
            panic!("{asked:?}");
        };
        assert!(first.starts_with("GET /video HTTP/1.1") && !first.contains("Authorization"));
        assert!(second.contains("Digest username=\"bob\"") && !second.contains("pw"));
    }

    #[test]
    fn wrong_addresses_say_what_is_wrong() {
        let said = |reply: &[u8]| {
            let (port, _served) = serve(vec![reply.to_vec()]);
            match first(&at(port, "")).map(drop) {
                Err(Error::Unsupported(why) | Error::Login(why)) => why,
                other => panic!("{other:?}"),
            }
        };
        // Some cameras take the password in the path, and this sentence is logged.
        let missing = said(b"HTTP/1.1 404 No\r\nContent-Length: 0\r\n\r\n");
        assert!(missing.contains("nothing at that address") && !missing.contains("/video"));
        let login =
            b"HTTP/1.1 401 No\r\nWWW-Authenticate: Basic realm=\"c\"\r\nContent-Length: 0\r\n\r\n";
        assert!(said(login).contains("wants a user name"));
        let page = b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 6\r\n\r\n<html>";
        assert!(said(page).contains("isn't video"));
    }

    /// Sends the reader on to `port` under another name.
    fn moved(port: u16) -> Vec<u8> {
        format!(
            "HTTP/1.1 302 Go\r\nLocation: http://localhost:{port}/video\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
        .into_bytes()
    }

    /// Asks for a Windows sign-in on every request, and keeps what each one said.
    fn asks_for_ntlm() -> (u16, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let theirs = asked.clone();
        std::thread::spawn(move || {
            for mut socket in listener.incoming().map_while(std::io::Result::ok) {
                let theirs = theirs.clone();
                std::thread::spawn(move || {
                    let mut lines = BufReader::new(socket.try_clone().unwrap()).lines();
                    loop {
                        let request: Vec<String> = lines
                            .by_ref()
                            .map_while(std::io::Result::ok)
                            .take_while(|l| !l.is_empty())
                            .collect();
                        if request.is_empty() {
                            return;
                        }
                        theirs.lock().unwrap().push(request.join("\n"));
                        let no = b"HTTP/1.1 401 No\r\nWWW-Authenticate: NTLM\r\nContent-Length: 0\r\n\r\n";
                        socket.write_all(no).unwrap();
                    }
                });
            }
        });
        (port, asked)
    }

    #[test]
    fn windows_never_signs_in_by_itself() {
        for redirected in [false, true] {
            let (port, asked) = asks_for_ntlm();
            let address = if redirected {
                at(serve(vec![moved(port)]).0, "")
            } else {
                Address::parse(&format!("http://localhost:{port}/video")).unwrap()
            };
            let refused = first(&address).map(drop);
            let asked = asked.lock().unwrap().clone();
            assert!(!asked.is_empty());
            assert!(
                asked.iter().all(|a| !a.contains("Authorization")),
                "{asked:?}"
            );
            assert!(matches!(refused, Err(Error::Login(_))));
        }
    }

    #[test]
    fn a_login_stays_with_the_camera_it_is_for() {
        let asks = b"HTTP/1.1 401 No\r\nWWW-Authenticate: Basic realm=\"c\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        // The camera takes the login, then points somewhere else.
        let (other, asked) = asks_for_ntlm();
        let (port, served) = serve(vec![asks.to_vec(), moved(other)]);
        assert!(first(&at(port, "bob:pw@")).is_err());
        let camera = served.join().unwrap();
        assert!(
            camera
                .last()
                .is_some_and(|a| a.contains("Authorization: Basic Ym9iOnB3"))
        );
        assert!(asked.lock().unwrap().is_empty());
        // Somewhere else asks for the login itself.
        let (other, served) = serve(vec![asks.to_vec()]);
        let (port, _) = serve(vec![moved(other)]);
        let refused = first(&at(port, "bob:pw@")).map(drop);
        assert!(
            matches!(&refused, Err(Error::Unsupported(why)) if why.contains(&format!("port {other}"))),
            "{refused:?}"
        );
        assert_eq!(served.join().unwrap().len(), 1);
        // The same host, but another port, which may be the router's own page.
        let (other, served) = serve(vec![asks.to_vec()]);
        let to = format!(
            "HTTP/1.1 302 Go\r\nLocation: http://127.0.0.1:{other}/video\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        let (port, _) = serve(vec![to.into_bytes()]);
        assert!(first(&at(port, "bob:pw@")).is_err());
        assert_eq!(served.join().unwrap().len(), 1);
    }

    #[test]
    fn a_camera_can_move_the_address_after_the_login() {
        let to =
            b"HTTP/1.1 302 Go\r\nLocation: 7.jpg\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        let (port, served) = serve(vec![wants_digest("n1"), to.to_vec(), multipart(1)]);
        first(&at(port, "bob:pw@")).unwrap();
        let asked = served.join().unwrap();
        let last = asked.last().unwrap();
        assert!(last.starts_with("GET /7.jpg ") && last.contains("uri=\"/7.jpg\""));

        // The new address can ask again, without saying that the first login ran out.
        let other = String::from_utf8(wants_digest("n2")).unwrap();
        let other = other.replace(", stale=true", "").into_bytes();
        let replies = vec![wants_digest("n1"), to.to_vec(), other, multipart(1)];
        let (port, served) = serve(replies);
        first(&at(port, "bob:pw@")).unwrap();
        let asked = served.join().unwrap();
        assert!(
            asked
                .last()
                .is_some_and(|a| a.starts_with("GET /7.jpg ") && a.contains("n2"))
        );
    }

    #[test]
    fn pictures_with_no_end_mark_are_passed_on() {
        let bare = tricky_jpeg();
        let bare = bare.strip_suffix(&[0xFF, 0xD9]).unwrap();
        // As text and all by itself, the way a home-made script sends one.
        let mut snapshot = b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\r\n".to_vec();
        snapshot.extend(bare);
        let (port, _) = serve(vec![snapshot]);
        assert_eq!(first(&at(port, "")).unwrap().1, bare);
        // In a stream with bare line feeds between the parts.
        let mut c = Cutter::default();
        for _ in 0..2 {
            c.held.extend(b"--x\nContent-Type: image/jpeg\n\n");
            c.held.extend(bare);
        }
        let mut out = Vec::new();
        assert!(c.cut(&mut out));
        assert!(out.starts_with(bare), "{out:?}");
    }

    #[test]
    fn a_camera_can_move_the_address_before_it_asks() {
        let asks = b"HTTP/1.1 401 No\r\nWWW-Authenticate: Digest realm=\"cam\", nonce=\"n1\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        let to = b"HTTP/1.1 302 Go\r\nLocation: /live?id=1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        let (port, served) = serve(vec![to.to_vec(), asks.to_vec(), multipart(1)]);
        first(&at(port, "bob:pw@")).unwrap();
        let asked = served.join().unwrap();
        let last = asked.last().unwrap();
        assert!(last.starts_with("GET /live?id=1 ") && last.contains("uri=\"/live?id=1\""));
    }

    fn wants_digest(nonce: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 401 No\r\nWWW-Authenticate: Digest realm=\"cam\", nonce=\"{nonce}\", qop=\"auth\", stale=true\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
        .into_bytes()
    }

    #[test]
    fn an_expired_login_is_signed_again_from_one() {
        let replies = vec![wants_digest("n1"), wants_digest("n2"), multipart(1)];
        let (port, served) = serve(replies);
        first(&at(port, "bob:pw@")).unwrap();
        let asked = served.join().unwrap();
        for (request, nonce) in asked.iter().skip(1).zip(["n1", "n2"]) {
            assert!(request.contains(&format!("nonce=\"{nonce}\"")), "{request}");
            assert!(request.contains("nc=00000001"), "{request}");
        }
        let (port, served) = serve(vec![wants_digest("n1"); 3]);
        let refused = first(&at(port, "bob:pw@")).map(drop);
        assert!(matches!(refused, Err(Error::Login(_))), "{refused:?}");
        assert_eq!(served.join().unwrap().len(), 3);
    }

    #[test]
    fn a_snapshot_camera_is_asked_once_for_each_picture() {
        let mut picture = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            tricky_jpeg().len()
        )
        .into_bytes();
        picture.extend(tricky_jpeg());
        let (port, served) = serve(vec![
            wants_digest("n1"),
            picture.clone(),
            picture.clone(),
            wants_digest("n2"),
            wants_digest("n2"),
            picture,
        ]);
        let (mut cam, mut out, _) = first(&at(port, "bob:pw@")).unwrap();
        for _ in 0..2 {
            while cam.frame(&mut out).unwrap().is_none() {}
        }
        let sent: Vec<(bool, bool)> = served
            .join()
            .unwrap()
            .iter()
            .map(|a| (a.contains("nonce="), a.contains("nc=00000001")))
            .collect();
        let (bare, fresh, again) = ((false, false), (true, true), (true, false));
        assert_eq!(sent, [bare, fresh, again, again, bare, fresh]);
    }

    #[test]
    fn a_camera_at_an_ipv6_address() {
        let listener = TcpListener::bind("[::1]:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            request(&socket);
            socket.write_all(&multipart(1)).unwrap();
        });
        let address = Address::parse(&format!("http://[::1]:{port}/video")).unwrap();
        assert_eq!(first(&address).unwrap().1, tricky_jpeg());
    }

    #[test]
    fn big_pictures_keep_up() {
        // 4 MB that look like picture data the whole way, in the pieces WinHTTP hands over.
        let whole = tricky_jpeg();
        let (head, end) = whole.split_at(whole.len() - 3);
        let mut picture = head.to_vec();
        picture.resize(4 << 20, 0x55);
        picture.extend(end);
        let (mut cutter, mut out) = (Cutter::default(), Vec::new());
        let begun = Instant::now();
        let mut cuts = 0;
        for piece in picture.chunks(8 << 10) {
            cutter.held.extend(piece);
            cuts += u32::from(cutter.cut(&mut out));
        }
        assert_eq!((cuts, out.len()), (1, picture.len()));
        // Searching it all for every piece takes seconds.
        let took = begun.elapsed();
        assert!(took < Duration::from_millis(400), "{took:?}");
    }

    #[test]
    fn one_bad_snapshot_is_skipped() {
        let picture = |body: Vec<u8>| {
            let mut d = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .into_bytes();
            d.extend(body);
            d
        };
        let good = picture(tricky_jpeg());
        let (port, _) = serve(vec![good.clone(), picture(Vec::new()), good]);
        let (mut cam, mut out, _) = first(&at(port, "")).unwrap();
        out.clear();
        while cam.frame(&mut out).unwrap().is_none() {}
        assert_eq!(out, tricky_jpeg());
    }

    #[test]
    fn a_snapshot_that_never_ends_is_asked_for_again() {
        let mut reply = b"HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\n\r\n".to_vec();
        reply.extend(tricky_jpeg());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let sockets: Vec<_> = listener
                .incoming()
                .take(2)
                .map(|socket| {
                    let mut socket = socket.unwrap();
                    request(&socket);
                    socket.write_all(&reply).unwrap();
                    socket
                })
                .collect();
            // Never hangs up by itself.
            std::thread::park_timeout(PATIENCE * 2);
            drop(sockets);
        });
        let begun = Instant::now();
        let (mut cam, mut out, _) = first(&at(port, "")).unwrap();
        while cam.frame(&mut out).unwrap().is_none() {}
        assert!(
            begun.elapsed() < Duration::from_secs(4),
            "{:?}",
            begun.elapsed()
        );
    }

    #[test]
    fn a_length_that_is_too_long_still_gives_pictures() {
        let mut reply =
            b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: 9999\r\n\r\n".to_vec();
        reply.extend(tricky_jpeg());
        let (port, _) = serve(vec![reply.clone(), reply]);
        let (mut cam, mut out, _) = first(&at(port, "")).unwrap();
        out.clear();
        while cam.frame(&mut out).unwrap().is_none() {}
        assert_eq!(out, tricky_jpeg());
    }

    #[test]
    fn cuts_pictures_however_they_arrive() {
        let body = multipart(2);
        for size in [1, 7, 4096] {
            let (mut c, mut out, mut n) = (Cutter::default(), Vec::new(), 0);
            for chunk in body.chunks(size) {
                c.held.extend(chunk);
                if c.cut(&mut out) {
                    n += 1;
                    assert_eq!(out, tricky_jpeg());
                }
            }
            assert_eq!(n, if size == 4096 { 1 } else { 2 }, "{size} at a time");
        }
        // A picture cut short, then a whole one, from a camera whose pictures do end.
        let mut c = Cutter {
            clean: true,
            ..Cutter::default()
        };
        c.held.extend(tricky_jpeg().iter().take(20));
        c.held.extend(b"\r\n--x\r\n\r\n");
        c.held.extend(tricky_jpeg());
        let mut out = Vec::new();
        assert!(c.cut(&mut out));
        assert_eq!(out, tricky_jpeg());
    }
}

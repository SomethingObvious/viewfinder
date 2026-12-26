//! Cameras on the network, over HTTP as motion JPEG or snapshots, and over RTSP as H.264 or
//! H.265.

mod address;
mod decoder;
mod http;
mod rtsp;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

pub use address::Address;

use crate::{Error, Format, Result, Source};

/// How long the network gets for any one answer.
const PATIENCE: Duration = Duration::from_secs(8);
/// How long one `frame` call waits, so the camera thread still sees quit and switches.
const STEP: Duration = Duration::from_millis(250);
/// The biggest frame worth waiting for. An 8K JPEG at full quality is smaller.
const MAX_FRAME: usize = 32 << 20;

#[derive(Debug, Default)]
struct Slot {
    frame: Vec<u8>,
    /// Set when `frame` is new.
    format: Option<Format>,
    ended: Option<Error>,
}

/// Where the network thread leaves its newest frame, so a slow reader never builds up delay.
#[derive(Debug, Default)]
struct Feed {
    slot: Mutex<Slot>,
    changed: Condvar,
    stopped: AtomicBool,
}

impl Feed {
    fn lock(&self) -> MutexGuard<'_, Slot> {
        self.slot.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Relaxed)
    }

    /// Swaps `frame` in, which hands back an old buffer to fill next.
    fn post(&self, frame: &mut Vec<u8>, format: Format) {
        let mut slot = self.lock();
        std::mem::swap(&mut slot.frame, frame);
        slot.format = Some(format);
        drop(slot);
        self.changed.notify_one();
    }

    fn end(&self, why: Error) {
        self.lock().ended = Some(why);
        self.changed.notify_one();
    }

    /// The next frame, or `None` if `wait` passes first. A frame that made it wins over the end.
    fn take(&self, out: &mut Vec<u8>, wait: Duration) -> Result<Option<Format>> {
        let (mut slot, _) = self
            .changed
            .wait_timeout_while(self.lock(), wait, |s| {
                s.format.is_none() && s.ended.is_none()
            })
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(format) = slot.format.take() {
            std::mem::swap(&mut slot.frame, out);
            return Ok(Some(format));
        }
        slot.ended.clone().map_or(Ok(None), Err)
    }
}

/// A camera at an address, read on its own thread.
#[derive(Debug)]
pub struct Network {
    feed: Arc<Feed>,
    /// Has sent a frame.
    works: bool,
    heard: Instant,
}

impl Network {
    /// Starts connecting. [`Source::frame`] says what's wrong if that fails, since waiting here
    /// would hold up switching to another camera.
    /// # Errors
    /// Fails when Windows has no thread to spare.
    pub fn open(address: &Address) -> Result<Self> {
        let feed = Arc::new(Feed::default());
        let (theirs, address) = (feed.clone(), address.clone());
        std::thread::Builder::new()
            .name("network camera".into())
            .spawn(move || {
                if address.host().is_empty() {
                    let lost =
                        "The saved address can't be read on this Windows account. Enter it again.";
                    return theirs.end(Error::Login(lost.into()));
                }
                let ended = if address.is_rtsp() {
                    rtsp::stream(&address, &theirs)
                } else {
                    http::stream(&address, &theirs)
                };
                theirs.end(ended.err().unwrap_or(Error::Disconnected));
            })
            .map_err(|e| Error::Failed(format!("no thread for the network camera ({e})")))?;
        Ok(Self {
            feed,
            works: false,
            heard: Instant::now(),
        })
    }
}

impl Drop for Network {
    fn drop(&mut self) {
        // The thread sees this within one network timeout and ends on its own.
        self.feed.stopped.store(true, Ordering::Relaxed);
    }
}

impl Source for Network {
    fn model(&self) -> &'static str {
        "Network Camera"
    }

    fn start(&mut self) -> Result<()> {
        Ok(())
    }

    fn frame(&mut self, out: &mut Vec<u8>) -> Result<Option<Format>> {
        let got = self.feed.take(out, STEP)?;
        if got.is_some() {
            (self.works, self.heard) = (true, Instant::now());
        } else if self.heard.elapsed() > PATIENCE * 2 {
            return Err(if self.works {
                Error::Failed("the network camera went quiet".into())
            } else {
                Error::Unsupported(
                    "No video came from the network camera. Check that it's on, and that its address is right.".into(),
                )
            });
        }
        Ok(got)
    }

    fn close(self: Box<Self>) -> Result<()> {
        Ok(())
    }
}

/// The sentence for a camera that wants a login it didn't get.
fn wants_login(address: &Address) -> Error {
    Error::Login(if address.has_login() {
        format!(
            "{} turned down that user name and password. Enter the address again to try another.",
            address.host
        )
    } else {
        format!(
            "{} wants a user name and password. Put them in the address before the host, like name:password@{}.",
            address.host,
            address.bracketed()
        )
    })
}

/// The sentence for a camera that refuses the address outright. It's only about the login when
/// one went along.
fn forbidden(address: &Address, signed: bool) -> Error {
    if signed || !address.has_login() {
        return wants_login(address);
    }
    Error::Unsupported(format!(
        "{} refuses that address without asking for a login. Check the end of the address, and what the camera's own settings allow.",
        address.host
    ))
}

/// The sentence for a wrong path, without the path, as that's where some cameras take a password.
fn nothing_there(address: &Address) -> Error {
    Error::Unsupported(format!(
        "{} has nothing at that address. Check the end of it.",
        address.host
    ))
}

fn unreachable(address: &Address) -> Error {
    Error::Unsupported(format!(
        "Nothing answers at {} port {}. Check the address, and that the camera is on the same network.",
        address.host, address.port
    ))
}

/// Opens a camera and waits for its first frame.
#[cfg(test)]
fn first(address: &Address) -> Result<(Network, Vec<u8>, Format)> {
    let mut camera = Network::open(address)?;
    let mut out = Vec::new();
    loop {
        if let Some(format) = camera.frame(&mut out)? {
            return Ok((camera, out, format));
        }
    }
}

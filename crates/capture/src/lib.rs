//! Live frames from Canon, Nikon, Sony, Fujifilm, Panasonic, Olympus, and Sigma bodies over WPD,
//! any webcam through Media Foundation or `DirectShow`, or a camera on the network.

mod canon;
mod choice;
pub mod convert;
pub mod dshow;
pub mod maker;
pub mod mf;
mod net;
pub mod nikon;
mod props;
pub mod ptp;
pub mod sony;
mod uvc;
mod watch;
mod wpd;

use std::fmt;

pub use choice::{Choice, Vendor, look_beside, moved_alone, opened};
pub use net::{Address, Network};
pub use watch::changes;
pub use wpd::{list, open, ptp_id};

use windows::Win32::System::Com::{CO_MTA_USAGE_COOKIE, CoDecrementMTAUsage, CoIncrementMTAUsage};

/// A raw frame's pixel layout, with packed rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pixels {
    /// A full-size Y plane, then interleaved U and V at half size both ways.
    Nv12,
    /// Y0 U Y1 V for each pair of pixels.
    Yuy2,
    /// One brightness byte a pixel, from infrared, microscope, and machine vision cameras.
    Grey,
    /// Two little-endian brightness bytes a pixel, from thermal and scientific cameras.
    Grey16,
    /// Red, green, and blue bytes.
    Rgb,
}

/// What kind of frame a [`Source`] put in the caller's buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// A baseline JPEG. A UVC MJPG frame may leave out its Huffman tables.
    Jpeg,
    /// Uncompressed.
    Raw {
        /// The pixel layout.
        pixels: Pixels,
        /// Width in pixels.
        width: u32,
        /// Height in pixels.
        height: u32,
        /// BT.709 colour, else BT.601.
        bt709: bool,
        /// Levels from 0 to 255, else 16 to 235.
        full: bool,
    },
}

/// What went wrong with a camera.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// No camera this backend handles is plugged in and on.
    NotFound,
    /// The camera went away.
    Disconnected,
    /// The camera can't stream as it's set up, with a sentence for the window that says why.
    Unsupported(String),
    /// The camera wants a login, or refused the one it got, with a sentence for the window. Asking
    /// again with the same one can lock the account.
    Login(String),
    /// The camera or Windows refused something, worded for the log.
    Failed(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => write!(f, "no camera found"),
            Self::Disconnected => write!(f, "camera disconnected"),
            Self::Unsupported(why) | Self::Login(why) | Self::Failed(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for Error {}

/// Result with this crate's [`Error`].
pub type Result<T> = std::result::Result<T, Error>;

/// A setting the camera offers, such as a webcam's exposure or a body's ISO.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Control {
    /// Which one it is to [`Source::set`]. The same setting keeps its id between runs.
    pub id: u32,
    /// The name to show.
    pub name: &'static str,
    /// What it's set to.
    pub value: i64,
    /// What the camera starts at, if it says.
    pub default: Option<i64>,
    /// What it can be set to.
    pub range: Range,
    /// Whether the camera is choosing the value itself, or `None` if it never does.
    pub auto: Option<bool>,
}

/// The values a [`Control`] takes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Range {
    /// A slider.
    Span {
        /// The lowest value.
        min: i64,
        /// The highest value.
        max: i64,
        /// The distance between values, at least 1.
        step: i64,
    },
    /// A list of values, each with the words for it.
    List(Vec<(i64, String)>),
}

/// The [`Control::id`] of the picture size, which takes effect the next time the camera opens.
pub const PICTURE_SIZE: u32 = 1;

/// One camera, open and ready to stream. Every call has to come from outside an STA.
pub trait Source: Send {
    /// The model name to show and to name the virtual camera after.
    fn model(&self) -> &str;

    /// Turns live view on. Safe to call when it already is.
    /// # Errors
    /// Fails when the camera refuses or is gone.
    fn start(&mut self) -> Result<()>;

    /// Replaces `out` with the next frame, or returns `None` if none is ready.
    /// # Errors
    /// Fails when the camera is gone or refuses.
    fn frame(&mut self, out: &mut Vec<u8>) -> Result<Option<Format>>;

    /// The settings the camera offers right now.
    fn controls(&mut self) -> Vec<Control> {
        Vec::new()
    }

    /// Changes one of [`Source::controls`]. `auto` hands it to the camera and ignores `value`.
    /// # Errors
    /// Fails when the camera refuses or is gone.
    fn set(&mut self, _id: u32, _value: i64, _auto: bool) -> Result<()> {
        Ok(())
    }

    /// Turns live view off and hands the camera back to its own controls.
    /// # Errors
    /// Returns the first failure, though every step is still tried.
    fn close(self: Box<Self>) -> Result<()>;
}

/// Keeps the process MTA alive while a source holds COM objects.
#[derive(Debug)]
pub struct Mta(CO_MTA_USAGE_COOKIE);

#[expect(unsafe_code, reason = "the usage cookie is a raw pointer")]
// SAFETY: the cookie is an opaque token that CoDecrementMTAUsage takes back on any thread.
unsafe impl Send for Mta {}

impl Mta {
    /// Joins the MTA for as long as the returned value lives.
    /// # Errors
    /// Fails when COM won't start.
    #[expect(unsafe_code, reason = "joining the MTA is a COM call")]
    pub fn enter() -> Result<Self> {
        // SAFETY: takes nothing, and Drop pairs it with CoDecrementMTAUsage.
        unsafe { CoIncrementMTAUsage() }
            .map(Self)
            .map_err(|e| Error::Failed(format!("COM didn't start ({e})")))
    }
}

impl Drop for Mta {
    #[expect(unsafe_code, reason = "leaving the MTA is a COM call")]
    fn drop(&mut self) {
        // SAFETY: the cookie came from CoIncrementMTAUsage and is used once.
        unsafe { CoDecrementMTAUsage(self.0) }.ok();
    }
}

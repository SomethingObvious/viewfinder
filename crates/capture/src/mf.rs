//! Webcams and capture cards through Media Foundation.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::ptr::null_mut;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Open_Device_Interface_KeyW, CR_SUCCESS, RegDisposition_OpenExisting,
};
use windows::Win32::Foundation::E_ACCESSDENIED;
use windows::Win32::Media::MediaFoundation::{
    IMF2DBuffer, IMFActivate, IMFAttributes, IMFMediaSource, IMFMediaType, IMFSample,
    IMFSourceReader, IMFSourceReaderCallback, IMFSourceReaderEx,
    MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME, MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK, MF_E_HW_MFT_FAILED_START_STREAMING,
    MF_E_VIDEO_RECORDING_DEVICE_INVALIDATED, MF_E_VIDEO_RECORDING_DEVICE_PREEMPTED, MF_LOW_LATENCY,
    MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE,
    MF_MT_MINIMUM_DISPLAY_APERTURE, MF_MT_SUBTYPE, MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_YUV_MATRIX,
    MF_SOURCE_READER_ALL_STREAMS, MF_SOURCE_READER_ASYNC_CALLBACK,
    MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, MF_SOURCE_READER_FIRST_VIDEO_STREAM,
    MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED, MF_SOURCE_READERF_ENDOFSTREAM,
    MF_SOURCE_READERF_NATIVEMEDIATYPECHANGED, MF_VERSION, MFCreateAttributes, MFCreateDeviceSource,
    MFCreateMediaType, MFCreateSourceReaderFromMediaSource, MFEnumDeviceSources, MFMediaType_Video,
    MFNominalRange_0_255, MFSTARTUP_FULL, MFShutdown, MFStartup, MFVideoFormat_MJPG,
    MFVideoFormat_NV12, MFVideoFormat_YUY2, MFVideoInterlace_Progressive,
    MFVideoTransferMatrix_BT601, MFVideoTransferMatrix_BT709,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Registry::{HKEY, KEY_READ, RRF_RT_REG_SZ, RegCloseKey, RegGetValueW};
use windows_core::{GUID, HSTRING, Interface, PWSTR, w};

use crate::{
    Choice, Control, Error, Format, Mta, PICTURE_SIZE, Pixels, Range, Result, Source, uvc,
};

/// Apps never get more than this, so a bigger mode only costs bandwidth.
const MAX_SIZE: (u32, u32) = (1920, 1080);
const STREAM: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
/// A webcam whose frames stop for this long has hung, and is opened again. Even 5 fps in the
/// dark comes well inside it.
pub(crate) const STALL: Duration = Duration::from_secs(5);
/// A capture card with no signal sends nothing at all, so a first frame gets longer.
pub(crate) const FIRST_FRAME: Duration = Duration::from_secs(30);
/// The same once one mode has already sent nothing for that long.
pub(crate) const NEXT_FRAME: Duration = Duration::from_secs(10);
/// How long one `frame` call waits, so the camera thread still sees quit and switches.
pub(crate) const STEP: Duration = Duration::from_millis(250);

/// What the reader hands back for one `ReadSample`.
struct Arrival {
    status: windows_core::HRESULT,
    flags: u32,
    sample: Option<IMFSample>,
}

#[expect(
    unsafe_code,
    reason = "the sample interface pointer isn't Send on its own"
)]
#[expect(
    clippy::non_send_fields_in_send_ty,
    reason = "Media Foundation samples are free-threaded"
)]
// SAFETY: Media Foundation samples are free-threaded.
unsafe impl Send for Arrival {}

#[expect(
    unsafe_code,
    trivial_casts,
    clippy::ref_as_ptr,
    clippy::inline_always,
    reason = "the COM glue #[implement] generates casts vtables and implements unsafe methods"
)]
mod arrivals {
    use std::sync::mpsc::Sender;

    use windows::Win32::Media::MediaFoundation::{
        IMFMediaEvent, IMFSample, IMFSourceReaderCallback, IMFSourceReaderCallback_Impl,
    };
    use windows_core::{HRESULT, Ref, Result, implement};

    use super::Arrival;

    /// Passes each sample from the reader's thread to the camera thread.
    #[derive(Debug)]
    #[implement(IMFSourceReaderCallback)]
    pub(super) struct Arrivals(pub(super) Sender<Arrival>);

    impl IMFSourceReaderCallback_Impl for Arrivals_Impl {
        fn OnReadSample(
            &self,
            status: HRESULT,
            _stream: u32,
            flags: u32,
            _time: i64,
            sample: Ref<'_, IMFSample>,
        ) -> Result<()> {
            // Nobody listening means the webcam closed, which is fine.
            self.0
                .send(Arrival {
                    status,
                    flags,
                    sample: sample.cloned(),
                })
                .ok();
            Ok(())
        }

        fn OnFlush(&self, _stream: u32) -> Result<()> {
            Ok(())
        }

        fn OnEvent(&self, _stream: u32, _event: Ref<'_, IMFMediaEvent>) -> Result<()> {
            Ok(())
        }
    }
}

/// How a capture mode's frames are coded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Coding {
    /// Anything else, such as H.264, RGB, 10 bit, or interlaced, which Windows turns into NV12.
    Other,
    /// Uncompressed brightness in 8 bits.
    Grey,
    /// Uncompressed brightness in 16 bits.
    Grey16,
    /// Uncompressed 4:2:2.
    Yuy2,
    /// Motion JPEG, which most webcams need for their bigger sizes.
    Mjpg,
    /// Uncompressed 4:2:0.
    Nv12,
}

/// One native capture mode of a device.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Mode {
    /// How frames are coded.
    pub coding: Coding,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Frames per second.
    pub fps: f32,
}

impl Mode {
    /// The size and rounded rate in one number, which is what gets saved for a picked mode.
    pub(crate) fn code(&self) -> i64 {
        // The rate has 16 bits, and a driver can claim any number.
        let fps = self.fps.round().min(65_535.0) as i64;
        (i64::from(self.width) << 32) | (i64::from(self.height) << 16) | fps
    }

    /// How much it asks of a USB port, near enough to compare two modes.
    pub(crate) fn weight(&self) -> u64 {
        u64::from(self.width) * u64::from(self.height) * self.fps.max(1.0) as u64
    }

    fn label(&self) -> String {
        format!("{} \u{d7} {}, {:.0} fps", self.width, self.height, self.fps)
    }
}

/// `modes` by position, best first. That's the size and rate picked in `code` if there is one,
/// then colour, then the biggest that fits 1080p at 30 fps, then NV12 before MJPG before YUY2.
#[must_use]
pub fn ranked(modes: &[Mode], code: i64) -> Vec<usize> {
    let key = |m: &Mode| {
        let area = i64::from(m.width) * i64::from(m.height);
        let fits = m.width <= MAX_SIZE.0 && m.height <= MAX_SIZE.1;
        // NTSC rates come in at 29.97.
        let smooth = m.fps >= 29.9;
        (
            m.code() == code,
            !matches!(m.coding, Coding::Grey | Coding::Grey16),
            smooth,
            fits,
            if fits { area } else { -area },
            m.coding,
            (m.fps * 100.0) as i64,
        )
    };
    let mut order: Vec<usize> = (0..modes.len()).collect();
    order.sort_by_key(|&i| std::cmp::Reverse(modes.get(i).map(key)));
    order
}

/// The mode after the best in `order` that asks least of the port. MJPG wins a tie, as it's the
/// smallest on the wire.
pub(crate) fn lightest(modes: &[Mode], order: &[usize]) -> Option<usize> {
    let (best, rest) = order.split_first()?;
    let most = modes.get(*best)?.weight();
    rest.iter()
        .filter_map(|&i| modes.get(i).map(|m| (i, m)))
        .filter(|(_, m)| m.weight() <= most)
        .min_by_key(|(_, m)| (m.weight(), m.coding != Coding::Mjpg))
        .map(|(i, _)| i)
}

/// A camera's link, and the size picked for it.
type Picked = (String, i64);

/// The mode that ended up streaming for each camera whose best one stayed silent, so every call
/// doesn't wait the silent one out again. Only good until [`crate::changes`] moves on, as another
/// cable or less on the same hub can be all the best mode needed.
static WORKED: Mutex<BTreeMap<Picked, (u64, Mode)>> = Mutex::new(BTreeMap::new());

pub(crate) fn remember(link: &str, size: i64, changes: u64, mode: Mode) {
    WORKED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert((link.to_ascii_lowercase(), size), (changes, mode));
}

/// For when a mode won't stream, so it isn't tried first forever.
pub(crate) fn forget(link: &str, size: i64) {
    WORKED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&(link.to_ascii_lowercase(), size));
}

/// `ranked`, but with the mode that worked last time first.
pub(crate) fn order(link: &str, modes: &[Mode], size: i64, changes: u64) -> Vec<usize> {
    let mut order = ranked(modes, size);
    let worked = WORKED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&(link.to_ascii_lowercase(), size))
        .filter(|w| w.0 == changes)
        .and_then(|w| order.iter().position(|&i| modes.get(i) == Some(&w.1)));
    if let Some(at) = worked {
        order.get_mut(..=at).unwrap_or_default().rotate_right(1);
    }
    order
}

/// Which mode to try next when one won't stream. A camera another app holds refuses every mode,
/// so only the lightest is tried after the best, and the rest once that has shown a picture.
/// Otherwise an app letting go partway through would leave the camera in a poor mode.
#[derive(Debug, Default)]
pub(crate) struct Tries<T> {
    /// Best last.
    all: Vec<T>,
    lightest: Option<T>,
    left: Vec<T>,
    now: Option<T>,
    stage: Stage,
}

#[derive(Debug, Default, PartialEq, Eq)]
enum Stage {
    #[default]
    Best,
    Lightest,
    Rest,
}

impl<T: Copy + PartialEq> Tries<T> {
    /// Takes the modes best first.
    pub(crate) fn new(mut all: Vec<T>, lightest: Option<T>) -> Self {
        all.reverse();
        Self {
            left: all.clone(),
            all,
            lightest,
            now: None,
            stage: Stage::Best,
        }
    }

    pub(crate) fn next(&mut self) -> Option<T> {
        self.now = self.left.pop();
        self.now
    }

    /// Whether there's another mode worth trying after the current one failed.
    pub(crate) fn failed(&mut self) -> bool {
        match self.stage {
            Stage::Best if self.lightest.is_some() && self.lightest != self.now => {
                self.stage = Stage::Lightest;
                self.left = self.lightest.into_iter().collect();
                true
            }
            Stage::Rest => !self.left.is_empty(),
            _ => false,
        }
    }

    /// Whether the best mode was given up on.
    pub(crate) fn settled(&self) -> bool {
        self.stage == Stage::Rest
    }

    /// Whether the first picture only proved the camera works, and better modes come next.
    pub(crate) fn streamed(&mut self) -> bool {
        if self.stage != Stage::Lightest {
            return false;
        }
        self.stage = Stage::Rest;
        self.left.clone_from(&self.all);
        true
    }
}

/// Every size and rate once, biggest and fastest first. `picked` can be one the camera won't
/// stream, and then the one that's `running` instead is named beside it.
pub(crate) fn sizes(modes: &[Mode], picked: i64, running: Option<&Mode>) -> Vec<(i64, String)> {
    let mut all: Vec<&Mode> = modes.iter().collect();
    all.sort_by_key(|m| {
        std::cmp::Reverse((u64::from(m.width) * u64::from(m.height), m.width, m.code()))
    });
    all.dedup_by_key(|m| m.code());
    let mut listed: Vec<(i64, String)> = std::iter::once((0, "Automatic".to_owned()))
        .chain(all.into_iter().map(|m| (m.code(), m.label())))
        .collect();
    if let Some(now) = running.filter(|m| m.code() != picked)
        && let Some(entry) = listed.iter_mut().find(|l| l.0 == picked)
    {
        let using = if picked == 0 { "" } else { "Using " };
        write!(entry.1, " ({using}{})", now.label()).ok();
    }
    listed
}

/// A video capture device Media Foundation lists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    /// The name Windows shows.
    pub name: String,
    /// The device interface path.
    pub link: String,
}

/// Keeps Media Foundation started while it lives. The calls nest.
#[derive(Debug)]
pub(crate) struct Mf;

impl Mf {
    #[expect(unsafe_code, reason = "starting Media Foundation is a Win32 call")]
    pub(crate) fn start() -> Result<Self> {
        // SAFETY: takes constants only.
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) }
            .map(|()| Self)
            .map_err(|e| Error::Failed(format!("Media Foundation didn't start ({e})")))
    }
}

impl Drop for Mf {
    #[expect(unsafe_code, reason = "stopping Media Foundation is a Win32 call")]
    fn drop(&mut self) {
        // SAFETY: pairs with the MFStartup in `start`.
        unsafe { MFShutdown() }.ok();
    }
}

pub(crate) const NO_ACCESS: &str = "Windows is keeping apps away from the camera. Turn on Camera Access and Let Desktop Apps Access Your Camera in Settings, under Privacy & Security, Camera.";
/// What a busy camera says.
pub const TAKEN: &str =
    "Another app is using the camera. Close it, or pick a different camera there.";

fn failed(what: &str) -> impl Fn(windows_core::Error) -> Error + '_ {
    move |e| match e.code() {
        MF_E_VIDEO_RECORDING_DEVICE_INVALIDATED => Error::Disconnected,
        E_ACCESSDENIED => Error::Unsupported(NO_ACCESS.into()),
        MF_E_VIDEO_RECORDING_DEVICE_PREEMPTED | MF_E_HW_MFT_FAILED_START_STREAMING => {
            Error::Unsupported(TAKEN.into())
        }
        _ => Error::Failed(format!("{what} ({e})")),
    }
}

#[expect(unsafe_code, reason = "attribute stores are COM objects")]
fn attributes(n: u32) -> Result<IMFAttributes> {
    let mut a = None;
    // SAFETY: `a` is a live out slot.
    unsafe { MFCreateAttributes(&raw mut a, n) }.map_err(failed("no attribute store"))?;
    a.ok_or_else(|| Error::Failed("no attribute store".into()))
}

#[expect(unsafe_code, reason = "the string comes back in COM task memory")]
fn string(a: &IMFAttributes, key: &GUID) -> String {
    let mut p = PWSTR::null();
    let mut len = 0;
    // SAFETY: both out slots are live locals.
    if unsafe { a.GetAllocatedString(key, &raw mut p, &raw mut len) }.is_err() || p.is_null() {
        return String::new();
    }
    // SAFETY: not null, and Media Foundation hands back NUL-terminated strings.
    let s = unsafe { p.to_string() }.unwrap_or_default();
    // SAFETY: allocated with CoTaskMemAlloc and owned by this function.
    unsafe { CoTaskMemFree(Some(p.0.cast())) };
    s
}

/// The media source CLSID of a Windows 11 virtual camera.
#[expect(unsafe_code, reason = "the device interface key is read through Win32")]
fn virtual_source(link: &str) -> Option<String> {
    let mut key = HKEY::default();
    // SAFETY: the path is a live wide string and `key` a live out slot.
    let r = unsafe {
        CM_Open_Device_Interface_KeyW(
            &HSTRING::from(link),
            KEY_READ.0,
            RegDisposition_OpenExisting,
            &raw mut key,
            0,
        )
    };
    if r != CR_SUCCESS {
        return None;
    }
    let mut buf = [0u16; 64];
    let mut len = size_of_val(&buf) as u32;
    // SAFETY: the buffer and its length in bytes are live locals, and the key is open.
    let got = unsafe {
        RegGetValueW(
            key,
            None,
            w!("CustomCaptureSourceClsid"),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&raw mut len),
        )
    };
    // SAFETY: opened above and not used after this.
    unsafe { RegCloseKey(key) }.ok().ok();
    got.ok().ok()?;
    let units = buf
        .iter()
        .take_while(|&&u| u != 0)
        .copied()
        .collect::<Vec<_>>();
    Some(String::from_utf16_lossy(&units))
}

/// Viewfinder's own virtual camera would feed back, and Canon's EOS Webcam Utility wants the
/// same camera.
fn excluded(d: &Device, source: Option<&str>) -> bool {
    let link = d.link.to_ascii_lowercase();
    d.name.starts_with("Viewfinder")
        || link.contains("root#eoswebcamsource")
        || source.is_some_and(|s| s.eq_ignore_ascii_case(shared::CLSID_STR))
}

#[expect(unsafe_code, reason = "device enumeration is a Media Foundation call")]
fn activates() -> Result<Vec<IMFActivate>> {
    let a = attributes(1)?;
    // SAFETY: both GUIDs are statics.
    unsafe {
        a.SetGUID(
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
        )
    }
    .map_err(failed("can't ask for video devices"))?;
    let mut list = null_mut();
    let mut n = 0;
    // SAFETY: both out slots are live locals.
    unsafe { MFEnumDeviceSources(&a, &raw mut list, &raw mut n) }
        .map_err(failed("can't list video devices"))?;
    if list.is_null() {
        return Ok(Vec::new());
    }
    // SAFETY: Media Foundation returned `n` slots at `list`, each owning one reference.
    let slots = unsafe { std::slice::from_raw_parts_mut(list, n as usize) };
    let out = slots.iter_mut().filter_map(Option::take).collect();
    // SAFETY: the array came from CoTaskMemAlloc, and its references were all taken out above.
    unsafe { CoTaskMemFree(Some(list.cast())) };
    Ok(out)
}

/// The name and link of every video capture device, Viewfinder's own included.
pub(crate) fn everything() -> Result<Vec<(String, String)>> {
    let _mta = Mta::enter()?;
    let _mf = Mf::start()?;
    Ok(activates()?
        .iter()
        .map(|a| {
            (
                string(a, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME),
                string(a, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK),
            )
        })
        .collect())
}

/// Every video capture device Viewfinder may stream from.
/// # Errors
/// Fails when Media Foundation won't start or list devices.
pub fn choices() -> Result<Vec<Choice>> {
    let _mta = Mta::enter()?;
    Ok(everything()?
        .into_iter()
        .map(|(name, link)| Device { name, link })
        .filter(|d| !excluded(d, virtual_source(&d.link).as_deref()))
        .map(|d| Choice::Video {
            link: d.link,
            name: d.name,
        })
        .collect())
}

/// Opens the webcam `choice` names.
/// # Errors
/// Fails when it isn't plugged in, or as [`Webcam::open`] does.
pub fn open_choice(choice: &Choice) -> Result<Webcam> {
    let mut found = choices()?;
    match choice.find(&found).map(|i| found.swap_remove(i)) {
        Some(Choice::Video { link, name }) => Webcam::open(&Device { name, link }),
        _ => Err(Error::NotFound),
    }
}

/// Brightness-only formats have no names in Media Foundation past the two Direct3D ones, so
/// they're told apart by the four characters drivers use.
fn grey(subtype: GUID) -> Option<Coding> {
    let base = MFVideoFormat_NV12;
    if (subtype.data2, subtype.data3, subtype.data4) != (base.data2, base.data3, base.data4) {
        return None;
    }
    match &subtype.data1.to_le_bytes() {
        b"Y800" | b"GREY" | b"Y8  " | [50, 0, 0, 0] => Some(Coding::Grey),
        b"Y16 " | [81, 0, 0, 0] => Some(Coding::Grey16),
        _ => None,
    }
}

#[expect(unsafe_code, reason = "reading a media type is a COM call")]
pub(crate) fn mode(t: &IMFMediaType) -> Option<Mode> {
    // SAFETY: the keys are statics.
    let (subtype, size, rate, interlace) = unsafe {
        (
            t.GetGUID(&MF_MT_SUBTYPE).ok()?,
            t.GetUINT64(&MF_MT_FRAME_SIZE).ok()?,
            t.GetUINT64(&MF_MT_FRAME_RATE).unwrap_or(0),
            t.GetUINT32(&MF_MT_INTERLACE_MODE).unwrap_or(0),
        )
    };
    let (width, height) = ((size >> 32) as u32, size as u32);
    let coding = match subtype {
        s if s == MFVideoFormat_MJPG => Coding::Mjpg,
        // Fields need weaving together, and the raw layouts can't hold an odd size.
        _ if (3..=6).contains(&interlace) || (width | height) & 1 != 0 => {
            grey(subtype).unwrap_or(Coding::Other)
        }
        s if s == MFVideoFormat_NV12 => Coding::Nv12,
        s if s == MFVideoFormat_YUY2 => Coding::Yuy2,
        s => grey(s).unwrap_or(Coding::Other),
    };
    let (num, den) = ((rate >> 32) as u32, rate as u32);
    let sides = 16..=4096;
    (sides.contains(&width) && sides.contains(&height)).then_some(Mode {
        coding,
        width,
        height,
        fps: if den == 0 {
            0.0
        } else {
            num as f32 / den as f32
        },
    })
}

#[expect(unsafe_code, reason = "reading a media type is a COM call")]
pub(crate) fn format_of(t: &IMFMediaType) -> Option<Format> {
    let m = mode(t)?;
    // SAFETY: the keys are statics.
    let (matrix, range) = unsafe {
        (
            t.GetUINT32(&MF_MT_YUV_MATRIX).ok(),
            t.GetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE).ok(),
        )
    };
    let bt709 = match matrix {
        Some(m) if m == MFVideoTransferMatrix_BT709.0 as u32 => true,
        Some(m) if m == MFVideoTransferMatrix_BT601.0 as u32 => false,
        // Unlabelled HD is BT.709 and SD is BT.601.
        _ => m.height >= 720,
    };
    let pixels = match m.coding {
        Coding::Mjpg => return Some(Format::Jpeg),
        Coding::Nv12 => Pixels::Nv12,
        Coding::Yuy2 => Pixels::Yuy2,
        Coding::Grey => Pixels::Grey,
        Coding::Grey16 => Pixels::Grey16,
        Coding::Other => return None,
    };
    Some(Format::Raw {
        pixels,
        width: m.width,
        height: m.height,
        bt709,
        full: range == Some(MFNominalRange_0_255.0 as u32),
    })
}

/// A Media Foundation device streaming one of its modes.
#[derive(Debug)]
pub struct Webcam {
    reader: IMFSourceReader,
    source: IMFMediaSource,
    name: String,
    /// What to open again when a mode won't stream, or `None` for a source someone else made.
    device: Option<Device>,
    types: Vec<IMFMediaType>,
    modes: Vec<Mode>,
    /// The size picked in the window, as [`Mode::code`] gives it, or 0.
    size: i64,
    /// A camera can list a mode its USB port can't carry.
    tries: Tries<usize>,
    running: Option<Mode>,
    format: Format,
    arrivals: Receiver<Arrival>,
    /// A `ReadSample` is out and its answer hasn't come yet.
    asked: bool,
    /// A frame has come since it opened.
    flowing: bool,
    /// How long the first frame gets.
    patience: Duration,
    /// When it opened or last sent something.
    heard: Instant,
    _mf: Mf,
    _mta: Mta,
}

#[expect(
    unsafe_code,
    reason = "the Media Foundation interface pointers aren't Send on their own"
)]
#[expect(
    clippy::non_send_fields_in_send_ty,
    reason = "the media source and source reader are free-threaded"
)]
// SAFETY: the device source and source reader are free-threaded, and `Mta` keeps the MTA up.
unsafe impl Send for Webcam {}

impl Webcam {
    /// Opens a device, which starts streaming with [`Source::start`].
    /// # Errors
    /// Fails when the device is gone, busy in another app, or lists no video mode.
    #[expect(unsafe_code, reason = "Media Foundation is COM")]
    pub fn open(device: &Device) -> Result<Self> {
        let _mta = Mta::enter()?;
        let _mf = Mf::start()?;
        let a = attributes(2)?;
        // SAFETY: the keys are statics and the link outlives the call.
        unsafe {
            a.SetGUID(
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
            )
            .and_then(|()| {
                a.SetString(
                    &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
                    &HSTRING::from(&device.link),
                )
            })
        }
        .map_err(failed("can't name the device"))?;
        // SAFETY: the attributes are live.
        let source =
            unsafe { MFCreateDeviceSource(&a) }.map_err(failed("can't open the camera"))?;
        let mut webcam = Self::over(source, &device.name)?;
        webcam.device = Some(device.clone());
        Ok(webcam)
    }

    fn link(&self) -> &str {
        self.device.as_ref().map_or("", |d| &d.link)
    }

    /// Goes on to another mode or gives up, once no picture has come for too long.
    fn quiet(&mut self) -> Result<Option<Format>> {
        let limit = if self.flowing { STALL } else { self.patience };
        if self.heard.elapsed() < limit {
            return Ok(None);
        }
        if self.moved_on(true) {
            return Ok(None);
        }
        let what = if self.flowing {
            "stopped sending frames"
        } else {
            "hasn't sent a frame"
        };
        Err(Error::Failed(format!("{} {what}", self.name)))
    }

    /// Goes on to another mode after one that was accepted but wouldn't stream. It's only to
    /// `blame` if the camera was free to use.
    fn moved_on(&mut self, blame: bool) -> bool {
        if self.flowing {
            return false;
        }
        if blame {
            forget(self.link(), self.size);
        }
        self.tries.failed() && self.reopen().is_ok()
    }

    /// The same after an error. Before the first frame this is often a USB port too slow for the
    /// mode.
    fn broke(&mut self, e: windows_core::Error) -> Result<Option<Format>> {
        let why = failed("lost the camera's stream")(e);
        if self.moved_on(!matches!(why, Error::Unsupported(_))) {
            return Ok(None);
        }
        Err(why)
    }

    /// Runs the next mode. A reader is no use after an error, so the camera is opened again.
    #[expect(unsafe_code, reason = "shutting the source down is a COM call")]
    fn reopen(&mut self) -> Result<()> {
        let Some(device) = self.device.clone() else {
            return self.next_mode();
        };
        // SAFETY: the source is live, and Drop shutting it down again is only an error.
        unsafe { self.source.Shutdown() }.ok();
        let mut again = Self::open(&device)?;
        again.tries = std::mem::take(&mut self.tries);
        again.size = self.size;
        again.patience = NEXT_FRAME;
        again.next_mode()?;
        *self = again;
        Ok(())
    }

    /// Reads any media source as if it were a webcam, and shuts it down when dropped.
    /// # Errors
    /// Fails when the source has no video mode or can't be read.
    #[expect(unsafe_code, reason = "Media Foundation is COM")]
    pub fn over(source: IMFMediaSource, name: &str) -> Result<Self> {
        let mta = Mta::enter()?;
        let mf = Mf::start()?;
        let (sender, arrivals): (Sender<Arrival>, _) = channel();
        let callback: IMFSourceReaderCallback = arrivals::Arrivals(sender).into();
        let opened = (|| {
            let ra = attributes(3)?;
            // SAFETY: the keys are statics. Low latency stops the reader queueing frames.
            unsafe {
                ra.SetUINT32(&MF_LOW_LATENCY, 1)
                    .and_then(|()| {
                        ra.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)
                    })
                    .and_then(|()| ra.SetUnknown(&MF_SOURCE_READER_ASYNC_CALLBACK, &callback))
            }
            .map_err(failed("can't set the reader up"))?;
            // SAFETY: both are live.
            let reader = unsafe { MFCreateSourceReaderFromMediaSource(&source, &ra) }
                .map_err(failed("can't read the camera"))?;
            // SAFETY: the stream constants are Windows'.
            unsafe {
                reader
                    .SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)
                    .and_then(|()| reader.SetStreamSelection(STREAM, true))
            }
            .map_err(failed("the camera has no video stream"))?;
            let usable: Vec<(IMFMediaType, Mode)> = (0..)
                // SAFETY: a type past the last one is an error, which ends the list.
                .map_while(|i| unsafe { reader.GetNativeMediaType(STREAM, i) }.ok())
                .filter_map(|t| mode(&t).map(|m| (t, m)))
                .collect();
            if usable.is_empty() {
                return Err(Error::Unsupported(format!(
                    "The {name} doesn't offer any picture size Viewfinder can use."
                )));
            }
            Ok((reader, usable))
        })();
        let (reader, usable) = match opened {
            Ok(o) => o,
            Err(e) => {
                // SAFETY: the source is live and not used after this.
                unsafe { source.Shutdown() }.ok();
                return Err(e);
            }
        };
        let (types, modes) = usable.into_iter().unzip();
        Ok(Self {
            reader,
            source,
            name: name.to_owned(),
            device: None,
            types,
            modes,
            size: 0,
            tries: Tries::default(),
            running: None,
            format: Format::Jpeg,
            arrivals,
            asked: false,
            flowing: false,
            patience: FIRST_FRAME,
            heard: Instant::now(),
            _mf: mf,
            _mta: mta,
        })
    }

    /// Sets the best mode not tried yet, going on to the next if the camera refuses it.
    fn next_mode(&mut self) -> Result<()> {
        let mut refused = Error::Unsupported(format!(
            "The {} turned down every picture size it offers.",
            self.name
        ));
        while let Some(i) = self.tries.next() {
            let (Some(native), Some(mode)) = (self.types.get(i), self.modes.get(i)) else {
                continue;
            };
            match set_type(&self.reader, native, mode.coding) {
                Ok(format) => {
                    (self.running, self.format) = (Some(*mode), format);
                    self.heard = Instant::now();
                    return Ok(());
                }
                Err(e) => refused = e,
            }
        }
        Err(refused)
    }
}

/// H.264 decodes in blocks of 16, so a 1080 row picture comes out with 8 rows of junk below it.
/// Cuts an NV12 `frame` down to the camera's own `size` and gives the format it's then in.
pub(crate) fn trimmed(frame: &mut Vec<u8>, format: Format, size: (u32, u32)) -> Format {
    let Format::Raw {
        pixels: Pixels::Nv12,
        width,
        height,
        bt709,
        full,
    } = format
    else {
        return format;
    };
    let (w, h) = (width.min(size.0 & !1), height.min(size.1 & !1));
    if (w, h) == (width, height) {
        return format;
    }
    let (from, to, rows) = (width as usize, w as usize, h as usize);
    let luma = (0..rows).map(|y| y * from);
    let chroma = (0..rows.div_euclid(2)).map(|y| (height as usize + y) * from);
    let mut end = 0;
    for start in luma.chain(chroma) {
        if start + to <= frame.len() {
            frame.copy_within(start..start + to, end);
            end += to;
        }
    }
    frame.truncate(end);
    Format::Raw {
        pixels: Pixels::Nv12,
        width: w,
        height: h,
        bt709,
        full,
    }
}

/// The picture's own size, which a decoder working in blocks pads out.
#[expect(unsafe_code, reason = "reading a media type is a COM call")]
pub(crate) fn aperture(t: &IMFMediaType) -> Option<(u32, u32)> {
    let mut area = [0; 16];
    // SAFETY: the key is a static, and a blob of any other size fails.
    unsafe { t.GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, &mut area, None) }.ok()?;
    let [_, _, w, h] = area.as_chunks::<4>().0 else {
        return None;
    };
    let (w, h) = (u32::from_le_bytes(*w), u32::from_le_bytes(*h));
    (w > 0 && h > 0).then_some((w, h))
}

/// Puts the camera in `native` and gives the format its frames then arrive in.
#[expect(unsafe_code, reason = "media types are set through COM calls")]
fn set_type(reader: &IMFSourceReader, native: &IMFMediaType, coding: Coding) -> Result<Format> {
    let refused = failed("the camera refused its own mode");
    if coding != Coding::Other {
        // SAFETY: the type came from this reader.
        unsafe { reader.SetCurrentMediaType(STREAM, None, native) }.map_err(refused)?;
        return format_of(native).ok_or_else(|| Error::Failed("the mode lost its format".into()));
    }
    // Windows finds the decoder, colour converter, and deinterlacer this needs.
    // SAFETY: the type came from this reader, and the keys and values are statics.
    unsafe {
        reader
            .cast::<IMFSourceReaderEx>()
            .and_then(|r| r.SetNativeMediaType(STREAM, native))
            .map_err(&refused)?;
        let nv12 = MFCreateMediaType().map_err(&refused)?;
        // Asked for by name, or interlaced NV12 would count as good enough already.
        let whole = MFVideoInterlace_Progressive.0 as u32;
        nv12.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .and_then(|()| nv12.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12))
            .and_then(|()| match native.GetUINT32(&MF_MT_INTERLACE_MODE) {
                Ok(3..=6) => nv12.SetUINT32(&MF_MT_INTERLACE_MODE, whole),
                _ => Ok(()),
            })
            .and_then(|()| reader.SetCurrentMediaType(STREAM, None, &nv12))
            .map_err(&refused)?;
        let current = reader.GetCurrentMediaType(STREAM).map_err(&refused)?;
        format_of(&current).ok_or_else(|| Error::Failed("Windows gave an odd NV12 size".into()))
    }
}

#[expect(unsafe_code, reason = "a sample's memory is read through COM")]
pub(crate) fn copy_out(
    buffer: &windows::Win32::Media::MediaFoundation::IMFMediaBuffer,
    out: &mut Vec<u8>,
) -> windows_core::Result<()> {
    // A 2D buffer can pad its rows, and the contiguous copy drops the padding.
    if let Ok(two) = buffer.cast::<IMF2DBuffer>() {
        // SAFETY: the buffer is live.
        let len = unsafe { two.GetContiguousLength()? } as usize;
        // The copy fills every byte, so a frame the same size as the last skips the zeroing.
        out.resize(len, 0);
        // SAFETY: `out` holds exactly the contiguous length.
        return unsafe { two.ContiguousCopyTo(out) };
    }
    out.clear();
    let mut p = null_mut();
    let mut len = 0;
    // SAFETY: both out slots are live locals, and Unlock pairs with this.
    unsafe { buffer.Lock(&raw mut p, None, Some(&raw mut len))? };
    if !p.is_null() {
        // SAFETY: locked, and the buffer holds `len` valid bytes.
        out.extend_from_slice(unsafe { std::slice::from_raw_parts(p, len as usize) });
    }
    // SAFETY: locked above.
    unsafe { buffer.Unlock() }
}

impl Source for Webcam {
    fn model(&self) -> &str {
        &self.name
    }

    fn start(&mut self) -> Result<()> {
        if self.running.is_some() {
            return Ok(());
        }
        let order = order(self.link(), &self.modes, self.size, crate::changes());
        let lightest = lightest(&self.modes, &order);
        self.tries = Tries::new(order, lightest);
        self.next_mode()
    }

    fn controls(&mut self) -> Vec<Control> {
        let mut all = vec![Control {
            id: PICTURE_SIZE,
            name: "Picture Size",
            value: self.size,
            default: Some(0),
            range: Range::List(sizes(&self.modes, self.size, self.running.as_ref())),
            auto: None,
        }];
        if let Ok(device) = self.source.cast() {
            all.extend(uvc::controls(&device));
        }
        all
    }

    fn set(&mut self, id: u32, value: i64, auto: bool) -> Result<()> {
        if id == PICTURE_SIZE {
            self.size = value;
            return Ok(());
        }
        let device = self
            .source
            .cast()
            .map_err(failed("the camera has no settings"))?;
        uvc::set(&device, id, value, auto)
    }

    #[expect(unsafe_code, reason = "reading a sample is a Media Foundation call")]
    fn frame(&mut self, out: &mut Vec<u8>) -> Result<Option<Format>> {
        if !self.asked {
            // SAFETY: the reader is async, so every out slot stays empty and the answer comes
            // through the callback.
            let asked = unsafe { self.reader.ReadSample(STREAM, 0, None, None, None, None) };
            if let Err(e) = asked {
                return self.broke(e);
            }
            self.asked = true;
        }
        let Arrival {
            status,
            flags,
            sample,
        } = match self.arrivals.recv_timeout(STEP) {
            Ok(arrival) => arrival,
            Err(RecvTimeoutError::Timeout) => return self.quiet(),
            Err(RecvTimeoutError::Disconnected) => return Err(Error::Disconnected),
        };
        self.asked = false;
        if let Err(e) = status.ok() {
            return self.broke(e);
        }
        if sample.is_some() && !self.flowing && self.tries.streamed() {
            self.reopen()?;
            return Ok(None);
        }
        if let Some(mode) = self.running.filter(|_| sample.is_some()) {
            if !self.flowing && self.tries.settled() {
                remember(self.link(), self.size, crate::changes(), mode);
            }
            (self.flowing, self.heard) = (true, Instant::now());
        }
        if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
            return if self.moved_on(true) {
                Ok(None)
            } else {
                Err(Error::Disconnected)
            };
        }
        // A webcam can change size mid-stream, after its own settings panel or a USB squeeze,
        // and every later frame is the new size.
        let changed = (MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0
            | MF_SOURCE_READERF_NATIVEMEDIATYPECHANGED.0) as u32;
        if flags & changed != 0 {
            // SAFETY: the stream index is Windows' constant for the first video stream.
            let current = unsafe { self.reader.GetCurrentMediaType(STREAM) }
                .map_err(failed("can't read the camera's new mode"))?;
            self.format = format_of(&current).ok_or_else(|| {
                Error::Failed(format!("{} switched to a mode it can't read", self.name))
            })?;
            if let (Some(m), Format::Raw { width, height, .. }) = (&mut self.running, self.format) {
                // Decoders that don't say how much is padding add less than one 16 pixel block.
                let padded = |new: u32, old: u32| (old..old + 16).contains(&new);
                if let Some(size) = aperture(&current) {
                    (m.width, m.height) = size;
                } else if !padded(width, m.width) || !padded(height, m.height) {
                    (m.width, m.height) = (width, height);
                }
            } else if let (Some(m), Some(new)) = (&mut self.running, mode(&current)) {
                (m.width, m.height) = (new.width, new.height);
            }
        }
        // A gap in the stream comes back with no sample.
        let Some(sample) = sample else {
            return self.quiet();
        };
        // SAFETY: the sample is live.
        let buffer =
            unsafe { sample.ConvertToContiguousBuffer() }.map_err(failed("empty frame"))?;
        copy_out(&buffer, out).map_err(failed("can't read the frame"))?;
        let format = match &self.running {
            Some(m) if m.coding == Coding::Other => trimmed(out, self.format, (m.width, m.height)),
            _ => self.format,
        };
        Ok((!out.is_empty()).then_some(format))
    }

    fn close(self: Box<Self>) -> Result<()> {
        drop(self);
        Ok(())
    }
}

impl Drop for Webcam {
    #[expect(unsafe_code, reason = "shutting the source down is a COM call")]
    fn drop(&mut self) {
        // SAFETY: the source is live and unused after this. Shutdown turns the light off.
        unsafe { self.source.Shutdown() }.ok();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(coding: Coding, width: u32, height: u32, fps: f32) -> Mode {
        Mode {
            coding,
            width,
            height,
            fps,
        }
    }

    fn best(modes: &[Mode]) -> Option<usize> {
        ranked(modes, 0).first().copied()
    }

    #[test]
    fn a_busy_camera_never_ends_up_in_a_poor_mode() {
        let mut busy = Tries::new(vec![1, 2, 3], Some(3));
        assert_eq!(busy.next(), Some(1));
        assert!(busy.failed());
        assert_eq!(busy.next(), Some(3), "straight to the lightest");
        assert!(
            !busy.failed(),
            "nothing streams, so it's opened again later"
        );

        let mut slow_port = Tries::new(vec![1, 2, 3], Some(3));
        slow_port.next();
        assert!(slow_port.failed());
        slow_port.next();
        assert!(slow_port.streamed());
        let walked: Vec<_> = std::iter::from_fn(|| slow_port.next()).collect();
        assert_eq!(walked, [1, 2, 3], "best first again");
        assert!(!slow_port.failed());

        let mut only = Tries::new(vec![1], Some(1));
        only.next();
        assert!(!only.failed() && !only.streamed());
    }

    #[test]
    fn best_takes_the_biggest_smooth_mode_that_fits() {
        let modes = [
            m(Coding::Yuy2, 640, 480, 30.0),
            m(Coding::Yuy2, 1920, 1080, 5.0),
            m(Coding::Mjpg, 1280, 720, 30.0),
            m(Coding::Mjpg, 1920, 1080, 30.0),
            m(Coding::Mjpg, 3840, 2160, 30.0),
            m(Coding::Nv12, 1280, 720, 30.0),
            m(Coding::Other, 1920, 1080, 30.0),
        ];
        assert_eq!(best(&modes), Some(3));
        assert_eq!(best(modes.get(..3).unwrap()), Some(2));
        assert_eq!(
            best(&[modes[2], modes[5]]),
            Some(1),
            "NV12 over MJPG at one size"
        );
        assert_eq!(
            best(&[modes[4], modes[0]]),
            Some(1),
            "4K is more than apps get"
        );
        let ntsc = [
            m(Coding::Yuy2, 1920, 1080, 29.97),
            m(Coding::Yuy2, 1920, 1080, 59.94),
        ];
        assert_eq!(best(&ntsc), Some(1));
        let slow = [
            m(Coding::Yuy2, 640, 480, 15.0),
            m(Coding::Yuy2, 1280, 720, 10.0),
        ];
        assert_eq!(best(&slow), Some(1));
        assert_eq!(best(&[]), None);
        assert_eq!(best(&modes[6..]), Some(0), "H.264 when that's all there is");
    }

    #[test]
    fn colour_comes_before_a_slightly_bigger_grey() {
        let thermal = [
            m(Coding::Grey16, 160, 122, 9.0),
            m(Coding::Yuy2, 160, 120, 9.0),
        ];
        assert_eq!(best(&thermal), Some(1));
        assert_eq!(best(&thermal[..1]), Some(0));
    }

    #[test]
    fn the_fallback_is_never_the_mode_that_failed() {
        let one_size = [
            m(Coding::Nv12, 1920, 1080, 30.0),
            m(Coding::Yuy2, 1920, 1080, 30.0),
            m(Coding::Mjpg, 1920, 1080, 30.0),
        ];
        let order = ranked(&one_size, 0);
        assert_eq!(order, [0, 2, 1]);
        assert_eq!(lightest(&one_size, &order), Some(2));
        assert_eq!(lightest(&one_size[..1], &[0]), None);
    }

    #[test]
    fn a_mode_that_worked_goes_first_next_time() {
        let modes = [
            m(Coding::Nv12, 1920, 1080, 30.0),
            m(Coding::Mjpg, 1920, 1080, 30.0),
            m(Coding::Mjpg, 1280, 720, 30.0),
        ];
        remember("USB#test", 0, 7, modes[2]);
        let first = |link: &str, size| order(link, &modes, size, 7).first().copied();
        for _ in 0..2 {
            assert_eq!(order("usb#TEST", &modes, 0, 7), [2, 0, 1]);
        }
        assert_eq!(first("usb#other", 0), Some(0));
        let since = order("usb#test", &modes, 0, 8);
        assert_eq!(since, [0, 1, 2], "something was plugged in or out");
        let code = modes[0].code();
        remember("usb#test", code, 7, modes[1]);
        assert_eq!(
            (first("usb#test", code), first("usb#test", 0)),
            (Some(1), Some(2))
        );
        forget("usb#TEST", 0);
        assert_eq!(
            (first("usb#test", code), first("usb#test", 0)),
            (Some(1), Some(0))
        );
    }

    #[test]
    fn a_picked_size_goes_first_and_the_rest_stay_as_fallbacks() {
        let modes = [
            m(Coding::Mjpg, 1920, 1080, 30.0),
            m(Coding::Yuy2, 3840, 2160, 30.0),
            m(Coding::Mjpg, 3840, 2160, 30.0),
            m(Coding::Mjpg, 1280, 720, 59.94),
        ];
        assert_eq!(ranked(&modes, modes[1].code()), [2, 1, 0, 3]);
        assert_eq!(ranked(&modes, 7), [0, 3, 2, 1], "a size it no longer has");
        let picked = sizes(&modes, modes[1].code(), Some(&modes[0]));
        let words: Vec<&str> = picked.iter().take(2).map(|l| l.1.as_str()).collect();
        assert_eq!(
            words,
            [
                "Automatic",
                "3840 \u{d7} 2160, 30 fps (Using 1920 \u{d7} 1080, 30 fps)"
            ]
        );
        let listed = sizes(&modes, 0, Some(&modes[0]));
        let words: Vec<&str> = listed.iter().map(|l| l.1.as_str()).collect();
        assert_eq!(
            words,
            [
                "Automatic (1920 \u{d7} 1080, 30 fps)",
                "3840 \u{d7} 2160, 30 fps",
                "1920 \u{d7} 1080, 30 fps",
                "1280 \u{d7} 720, 60 fps",
            ]
        );
    }

    #[test]
    fn padding_is_cut_off_a_decoded_frame() {
        let nv12 = |width, height| Format::Raw {
            pixels: Pixels::Nv12,
            width,
            height,
            bt709: true,
            full: false,
        };
        // 4 by 4 padded out to 6 by 6, with 9 for the padding.
        let mut frame = [[1, 1, 1, 1, 9, 9]; 4].concat();
        frame.extend([9; 12]);
        frame.extend([[2, 3, 2, 3, 9, 9]; 2].concat());
        frame.extend([9; 6]);
        assert_eq!(trimmed(&mut frame, nv12(6, 6), (4, 4)), nv12(4, 4));
        assert_eq!(frame, [vec![1; 16], [2, 3].repeat(4)].concat());
        assert_eq!(trimmed(&mut frame, nv12(4, 4), (4, 4)), nv12(4, 4));
        assert_eq!(frame.len(), 24);
    }

    /// Plays the clips in `VIEWFINDER_CLIPS` through the reader, each solid red. ffmpeg makes
    /// one with `-f lavfi -i color=red:s=640x360:r=30 -t 2`.
    #[test]
    #[expect(unsafe_code, reason = "opening a file as a media source is COM")]
    fn every_format_windows_can_decode_comes_out_red() {
        use windows::Win32::Media::MediaFoundation::{
            MF_OBJECT_TYPE, MF_RESOLUTION_MEDIASOURCE, MFCreateSourceResolver,
        };
        let Some(dir) = std::env::var_os("VIEWFINDER_CLIPS") else {
            return;
        };
        let _mta = Mta::enter().unwrap();
        let _mf = Mf::start().unwrap();
        for file in std::fs::read_dir(dir).unwrap() {
            let path = file.unwrap().path();
            let mut kind = MF_OBJECT_TYPE::default();
            let mut object = None;
            // SAFETY: the path and out slots outlive the call.
            unsafe {
                MFCreateSourceResolver().unwrap().CreateObjectFromURL(
                    &HSTRING::from(path.as_path()),
                    MF_RESOLUTION_MEDIASOURCE.0 as u32,
                    None,
                    &raw mut kind,
                    &raw mut object,
                )
            }
            .unwrap();
            let mut cam =
                Webcam::over(object.unwrap().cast().unwrap(), &path.display().to_string()).unwrap();
            cam.start().unwrap();
            let mut frame = Vec::new();
            let format = (0..200)
                .find_map(|_| cam.frame(&mut frame).unwrap())
                .unwrap();
            println!("{}: {:?} as {format:?}", path.display(), cam.running);
            if let Format::Raw {
                pixels,
                width,
                height,
                bt709,
                full,
            } = format
            {
                let mut rgb = Vec::new();
                crate::convert::to_rgb(pixels, (width, height), (bt709, full), &frame, &mut rgb)
                    .unwrap();
                assert_eq!((width, height), (640, 360));
                let middle = (height.div_euclid(2) * width + width.div_euclid(2)) as usize;
                let [r, g, b] = rgb.as_chunks::<3>().0.get(middle).copied().unwrap();
                assert!(r > 240 && g < 16 && b < 16, "{r} {g} {b}");
            }
        }
    }

    #[test]
    fn excludes_its_own_virtual_camera_and_canons_old_utility() {
        let d = |name: &str, link: &str| Device {
            name: name.into(),
            link: link.into(),
        };
        let vcam = r"\\?\swd#vcamdevapi#ad06#{e5323777-f976-4f5b-9b55-b94699c46e44}\{fcebba03-9d13-4c13-9940-cc84fcd132d1}";
        assert!(excluded(&d("Viewfinder (Canon EOS REBEL T3)", vcam), None));
        assert!(excluded(
            &d("Renamed", vcam),
            Some(&shared::CLSID_STR.to_lowercase())
        ));
        assert!(!excluded(
            &d("Pixel 11 Pro (Windows Virtual Camera)", vcam),
            Some("{E9F83CF2-E0C0-4CA7-AF01-E90C70BEF496}")
        ));
        let eos = r"\\?\ROOT#EOSWebcamSource#0000#{e5323777-f976-4f5b-9b55-b94699c46e44}\EOSWebcamCameraSource";
        assert!(excluded(&d("EOS Webcam Utility", eos), None));
        assert!(!excluded(
            &d(
                "Integrated Camera",
                r"\\?\usb#vid_30c9&pid_00ac&mi_00#8&198797cf&1&0000#{e5323777-f976-4f5b-9b55-b94699c46e44}\global"
            ),
            None
        ));
    }
}

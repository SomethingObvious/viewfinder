//! Cameras only `DirectShow` lists: virtual cameras from other apps, and older capture cards.

use std::ptr::null_mut;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{E_ACCESSDENIED, ERROR_BUSY, ERROR_NO_SYSTEM_RESOURCES};
use windows::Win32::Media::DirectShow::{
    IAMStreamConfig, IBaseFilter, ICaptureGraphBuilder2, ICreateDevEnum, IFilterGraph,
    IGraphBuilder, IMediaControl, IMediaEvent, IMediaFilter,
};
use windows::Win32::Media::MediaFoundation::{
    AM_MEDIA_TYPE, FORMAT_VideoInfo, IMFMediaType, MEDIASUBTYPE_RGB24, MEDIATYPE_Video,
    MF_MT_DEFAULT_STRIDE, MFCreateMediaType, MFInitMediaTypeFromAMMediaType,
};
use windows::Win32::System::Com::StructuredStorage::IPropertyBag;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree, CreateBindCtx, IBindCtx, IMoniker,
};
use windows::Win32::System::Variant::VARIANT;
use windows_core::{BSTR, GUID, Interface, PCWSTR, w};

use crate::mf::{
    Coding, FIRST_FRAME, Mf, Mode, NEXT_FRAME, NO_ACCESS, STALL, STEP, TAKEN, Tries, forget,
    format_of, lightest, mode, order, remember, sizes,
};
use crate::{
    Choice, Control, Error, Format, Mta, PICTURE_SIZE, Pixels, Range, Result, Source, uvc,
};

const DEVICE_ENUM: GUID = GUID::from_u128(0x62be5d10_60eb_11d0_bd3b_00a0c911ce86);
const VIDEO_INPUTS: GUID = GUID::from_u128(0x860bb310_5d01_11d0_bd3b_00a0c911ce86);
const FILTER_GRAPH: GUID = GUID::from_u128(0xe436ebb3_524f_11ce_9f53_0020af0ba770);
const GRAPH_BUILDER: GUID = GUID::from_u128(0xbf87b6e1_8c27_11d0_b3f0_00aa003761c5);
const SAMPLE_GRABBER: GUID = GUID::from_u128(0xc1f400a0_3f08_11d3_9f0b_006008039e37);
const NULL_RENDERER: GUID = GUID::from_u128(0xc1f400a4_3f08_11d3_9f0b_006008039e37);
/// `EC_COMPLETE`, `EC_USERABORT`, `EC_ERRORABORT`, `EC_STREAM_ERROR_STOPPED`, `EC_DEVICE_LOST`,
/// and `EC_ERRORABORTEX`.
const ENDINGS: [i32; 6] = [1, 2, 3, 6, 0x1f, 0x45];
const CAPTURE_PIN: GUID = GUID::from_u128(0xfb6c4281_0353_11d1_905f_0000c0cc16ba);

#[expect(
    unsafe_code,
    trivial_casts,
    clippy::ref_as_ptr,
    clippy::inline_always,
    clippy::transmute_ptr_to_ptr,
    reason = "the COM glue #[implement] and #[interface] generate casts vtables and unsafe methods"
)]
mod grabber {
    use std::ffi::c_void;
    use std::sync::Arc;

    use windows::Win32::Media::DirectShow::IBaseFilter;
    use windows::Win32::Media::MediaFoundation::AM_MEDIA_TYPE;
    use windows_core::{
        BOOL, HRESULT, IUnknown, IUnknown_Vtbl, Interface, Result, implement, interface,
    };

    use super::Latest;

    /// Windows still ships the Sample Grabber but dropped it from its headers.
    #[interface("6b652fff-11fe-4fce-92ad-0266b5d7c78f")]
    unsafe trait ISampleGrabber: IUnknown {
        fn set_one_shot(&self, once: BOOL) -> HRESULT;
        fn set_media_type(&self, kind: *const AM_MEDIA_TYPE) -> HRESULT;
        fn get_connected_media_type(&self, kind: *mut AM_MEDIA_TYPE) -> HRESULT;
        fn set_buffer_samples(&self, keep: BOOL) -> HRESULT;
        fn get_current_buffer(&self, size: *mut i32, buffer: *mut i32) -> HRESULT;
        fn get_current_sample(&self, sample: *mut *mut c_void) -> HRESULT;
        fn set_callback(&self, callback: *mut c_void, method: i32) -> HRESULT;
    }

    #[interface("0579154a-2b53-4994-b0d0-e773148eff85")]
    unsafe trait ISampleGrabberCB: IUnknown {
        fn sample_cb(&self, time: f64, sample: *mut c_void) -> HRESULT;
        fn buffer_cb(&self, time: f64, data: *const u8, len: i32) -> HRESULT;
    }

    #[implement(ISampleGrabberCB)]
    struct Catcher(Arc<Latest>);

    impl ISampleGrabberCB_Impl for Catcher_Impl {
        unsafe fn sample_cb(&self, _time: f64, _sample: *mut c_void) -> HRESULT {
            HRESULT(0)
        }

        unsafe fn buffer_cb(&self, _time: f64, data: *const u8, len: i32) -> HRESULT {
            if let Ok(len) = usize::try_from(len)
                && len > 0
                && !data.is_null()
            {
                // SAFETY: the grabber says the frame is `len` bytes, valid during this call.
                self.0.put(unsafe { std::slice::from_raw_parts(data, len) });
            }
            HRESULT(0)
        }
    }

    /// Limits what `filter` may be connected with.
    pub(super) fn ask(filter: &IBaseFilter, kind: &AM_MEDIA_TYPE) -> Result<()> {
        // SAFETY: the grabber copies the type during the call.
        unsafe { filter.cast::<ISampleGrabber>()?.set_media_type(kind) }.ok()
    }

    /// Sends every frame to `latest`, and gives the type the filter was connected with, whose
    /// format block the caller then owns.
    pub(super) fn catch(filter: &IBaseFilter, latest: Arc<Latest>) -> Result<AM_MEDIA_TYPE> {
        let grabber: ISampleGrabber = filter.cast()?;
        let catcher: ISampleGrabberCB = Catcher(latest).into();
        let mut kind = AM_MEDIA_TYPE::default();
        // SAFETY: `kind` is a live out slot, and the grabber takes its own reference to the
        // callback.
        unsafe {
            grabber.set_buffer_samples(false.into()).ok()?;
            grabber.set_callback(catcher.as_raw(), 1).ok()?;
            grabber.get_connected_media_type(&raw mut kind).ok()?;
        }
        Ok(kind)
    }
}

/// The newest frame, handed from the graph's thread to the camera thread.
#[derive(Debug, Default)]
struct Latest {
    /// The frame, and whether it's been read yet.
    frame: Mutex<(Vec<u8>, bool)>,
    came: Condvar,
}

impl Latest {
    fn put(&self, data: &[u8]) {
        let mut frame = self.frame.lock().unwrap_or_else(PoisonError::into_inner);
        frame.0.clear();
        frame.0.extend_from_slice(data);
        frame.1 = true;
        drop(frame);
        self.came.notify_one();
    }

    fn take(&self, out: &mut Vec<u8>) -> bool {
        let (mut frame, _) = self
            .came
            .wait_timeout_while(
                self.frame.lock().unwrap_or_else(PoisonError::into_inner),
                STEP,
                |f| !f.1,
            )
            .unwrap_or_else(PoisonError::into_inner);
        let fresh = std::mem::take(&mut frame.1);
        if fresh {
            std::mem::swap(&mut frame.0, out);
        }
        drop(frame);
        fresh
    }
}

fn failed(what: &str) -> impl Fn(windows_core::Error) -> Error + '_ {
    move |e| {
        if e.code() == E_ACCESSDENIED {
            Error::Unsupported(NO_ACCESS.into())
        } else if [ERROR_BUSY, ERROR_NO_SYSTEM_RESOURCES]
            .iter()
            .any(|b| b.to_hresult() == e.code())
        {
            Error::Unsupported(TAKEN.into())
        } else {
            Error::Failed(format!("{what} ({e})"))
        }
    }
}

#[expect(unsafe_code, reason = "making a COM object is a Win32 call")]
fn make<T: Interface>(class: &GUID) -> Result<T> {
    // SAFETY: the class id is a static, and the caller holds the MTA.
    unsafe { CoCreateInstance(class, None, CLSCTX_INPROC_SERVER) }
        .map_err(failed("DirectShow didn't start"))
}

struct Device {
    moniker: IMoniker,
    context: IBindCtx,
    /// The moniker's text, which starts with `@device`.
    id: String,
    name: String,
    /// The device interface path, empty for a software camera.
    path: String,
}

#[expect(unsafe_code, reason = "monikers and property bags are COM objects")]
fn device(moniker: IMoniker) -> Option<Device> {
    // SAFETY: the strings are statics, every out slot is a live local, and the display name is
    // freed once after it's copied.
    unsafe {
        let context = CreateBindCtx(0).ok()?;
        let text = moniker.GetDisplayName(&context, None).ok()?;
        let id = text.to_string();
        CoTaskMemFree(Some(text.0.cast()));
        let bag: IPropertyBag = moniker.BindToStorage(&context, None).ok()?;
        let read = |key: PCWSTR| {
            let mut value = VARIANT::default();
            bag.Read(key, &raw mut value, None).ok()?;
            BSTR::try_from(&value).ok().map(|s| s.to_string())
        };
        Some(Device {
            id: id.ok()?,
            name: read(w!("FriendlyName"))?,
            path: read(w!("DevicePath")).unwrap_or_default(),
            moniker,
            context,
        })
    }
}

/// Reads names only, so no camera's own code is loaded until it's opened.
#[expect(unsafe_code, reason = "device enumeration is COM")]
fn devices() -> Result<Vec<Device>> {
    let list: ICreateDevEnum = make(&DEVICE_ENUM)?;
    let mut all = None;
    // SAFETY: the GUID is a static and `all` a live out slot, left empty when there are none.
    unsafe { list.CreateClassEnumerator(&VIDEO_INPUTS, &raw mut all, 0) }
        .map_err(failed("can't list DirectShow cameras"))?;
    let Some(all) = all else {
        return Ok(Vec::new());
    };
    Ok(std::iter::from_fn(|| {
        let mut slot = [None];
        // SAFETY: `slot` is a live array of one.
        unsafe { all.Next(&mut slot, None) }.ok().ok()?;
        let [moniker] = slot;
        moniker
    })
    .filter_map(device)
    .collect())
}

/// Whether Media Foundation, whose devices are `known` by name and link, has this camera too.
/// The two list the same device path under a different interface class. A name alone only counts
/// for a camera with no path, since a capture card can share one with a webcam.
fn listed(name: &str, path: &str, known: &[(String, String)]) -> bool {
    let device = |link: &str| {
        link.rsplit_once('#')
            .map(|(device, _)| device.to_ascii_lowercase())
    };
    known
        .iter()
        .any(|(n, link)| device(path).map_or_else(|| n == name, |path| Some(path) == device(link)))
}

fn wanted() -> Result<Vec<Device>> {
    let known = crate::mf::everything()?;
    let mut all = devices()?;
    all.retain(|d| {
        // Viewfinder's own would feed back, and Canon's wants the same camera.
        !d.name.starts_with("Viewfinder")
            && !d.name.starts_with("EOS Webcam Utility")
            && !listed(&d.name, &d.path, &known)
    });
    Ok(all)
}

fn choice(d: &Device) -> Choice {
    Choice::Video {
        link: d.id.clone(),
        name: d.name.clone(),
    }
}

/// The cameras `DirectShow` has that Media Foundation doesn't.
/// # Errors
/// Fails when either won't start or list devices.
pub fn choices() -> Result<Vec<Choice>> {
    let _mta = Mta::enter()?;
    Ok(wanted()?.iter().map(choice).collect())
}

/// Opens the `DirectShow` camera `choice` names.
/// # Errors
/// Fails when there's no such camera, or it won't load or has no video.
pub fn open_choice(choice: &Choice) -> Result<Camera> {
    let mta = Mta::enter()?;
    let mf = Mf::start()?;
    let mut found = wanted()?;
    let choices: Vec<Choice> = found.iter().map(self::choice).collect();
    let at = choice.find(&choices).ok_or(Error::NotFound)?;
    let device = found.swap_remove(at);
    let rig = Rig::new(&device)?;
    let modes = rig.modes();
    Ok(Camera {
        rig: Some(rig),
        device,
        modes,
        size: 0,
        tries: Tries::default(),
        running: None,
        flowing: false,
        patience: FIRST_FRAME,
        heard: Instant::now(),
        raw: Vec::new(),
        _mf: mf,
        _mta: mta,
    })
}

/// A media type whose format block this owns.
struct Kind(AM_MEDIA_TYPE);

impl Drop for Kind {
    #[expect(unsafe_code, reason = "the format block is COM task memory")]
    fn drop(&mut self) {
        // SAFETY: both belong to this type, and nothing reads them after it.
        unsafe {
            std::mem::ManuallyDrop::drop(&mut self.0.pUnk);
            CoTaskMemFree(Some(self.0.pbFormat.cast_const().cast()));
        }
    }
}

impl Kind {
    #[expect(
        unsafe_code,
        reason = "converting a media type is a Media Foundation call"
    )]
    fn to_mf(&self) -> Option<IMFMediaType> {
        // SAFETY: the type and its format block are live.
        unsafe {
            let t = MFCreateMediaType().ok()?;
            MFInitMediaTypeFromAMMediaType(&t, &raw const self.0).ok()?;
            Some(t)
        }
    }
}

/// How the graph's frames are laid out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Layout {
    Ready(Format),
    /// Blue, green, and red bytes with rows padded to 4, and the bottom row first unless `down`.
    Bgr {
        width: u32,
        height: u32,
        down: bool,
    },
}

/// One camera's filter in a graph of its own.
struct Rig {
    camera: IBaseFilter,
    config: Option<IAMStreamConfig>,
    graph: IGraphBuilder,
    builder: ICaptureGraphBuilder2,
    grabber: IBaseFilter,
    end: IBaseFilter,
    latest: Arc<Latest>,
}

impl Drop for Rig {
    #[expect(unsafe_code, reason = "stopping a graph is COM")]
    fn drop(&mut self) {
        // SAFETY: the graph is live. Stop returns once no frame is on its way to the grabber.
        unsafe { self.graph.cast::<IMediaControl>().and_then(|c| c.Stop()) }.ok();
    }
}

impl Rig {
    #[expect(unsafe_code, reason = "DirectShow is COM")]
    fn new(device: &Device) -> Result<Self> {
        let refused = failed("the camera's driver didn't load");
        // SAFETY: the moniker and its context are live.
        let camera: IBaseFilter =
            unsafe { device.moniker.BindToObject(&device.context, None) }.map_err(&refused)?;
        let graph: IGraphBuilder = make(&FILTER_GRAPH)?;
        let builder: ICaptureGraphBuilder2 = make(&GRAPH_BUILDER)?;
        let grabber: IBaseFilter = make(&SAMPLE_GRABBER)?;
        let end: IBaseFilter = make(&NULL_RENDERER)?;
        let mut config = null_mut();
        // SAFETY: every object is live, the names are statics, and `config` is an out slot that
        // holds an owned IAMStreamConfig when the call succeeds.
        let config = unsafe {
            let filters: IFilterGraph = graph.cast().map_err(&refused)?;
            filters
                .AddFilter(&camera, w!("Camera"))
                .and_then(|()| filters.AddFilter(&grabber, w!("Grabber")))
                .and_then(|()| filters.AddFilter(&end, w!("End")))
                .and_then(|()| builder.SetFiltergraph(&graph))
                .map_err(&refused)?;
            builder
                .FindInterface(
                    Some(&CAPTURE_PIN),
                    Some(&MEDIATYPE_Video),
                    &camera,
                    &IAMStreamConfig::IID,
                    &raw mut config,
                )
                .ok()
                .filter(|()| !config.is_null())
                .map(|()| IAMStreamConfig::from_raw(config))
        };
        Ok(Self {
            camera,
            config,
            graph,
            builder,
            grabber,
            end,
            latest: Arc::default(),
        })
    }

    /// Whether the camera's stream finished, failed, or was unplugged.
    #[expect(unsafe_code, reason = "reading graph events is COM")]
    fn ended(&self) -> bool {
        let Ok(events) = self.graph.cast::<IMediaEvent>() else {
            return false;
        };
        let (mut code, mut first, mut second) = (0, 0, 0);
        let mut over = false;
        // SAFETY: the out slots are live locals.
        while unsafe { events.GetEvent(&raw mut code, &raw mut first, &raw mut second, 0) }.is_ok()
        {
            over |= ENDINGS.contains(&code);
            // SAFETY: the values came from GetEvent just above and aren't read again.
            unsafe { events.FreeEventParams(code, first, second) }.ok();
        }
        over
    }

    /// The camera's `i`th mode as it describes it.
    #[expect(unsafe_code, reason = "reading a mode is a COM call")]
    fn kind(&self, i: usize) -> Option<Kind> {
        let config = self.config.as_ref()?;
        let (mut count, mut size) = (0, 0);
        // SAFETY: the out slots are live locals, `caps` is as big as the camera asked for, and
        // the struct's own memory is freed after its contents move into `Kind`.
        unsafe {
            config
                .GetNumberOfCapabilities(&raw mut count, &raw mut size)
                .ok()?;
            let i = i32::try_from(i).ok().filter(|&i| i < count)?;
            // In 8 byte steps, which is how the struct drivers write here is aligned.
            let mut caps = vec![0u64; usize::try_from(size).ok()?.div_ceil(8).max(16)];
            let mut kind = null_mut();
            config
                .GetStreamCaps(i, &raw mut kind, caps.as_mut_ptr().cast())
                .ok()?;
            if kind.is_null() {
                return None;
            }
            let owned = Kind(kind.read());
            CoTaskMemFree(Some(kind.cast_const().cast()));
            Some(owned)
        }
    }

    /// Every usable mode with its place in the camera's own list.
    fn modes(&self) -> Vec<(usize, Mode)> {
        (0..)
            .map_while(|i| self.kind(i).map(|k| (i, k)))
            .filter_map(|(i, k)| Some((i, mode(&k.to_mf()?)?)))
            .collect()
    }

    /// Starts the camera in one of its modes, or in whichever it picks itself.
    #[expect(unsafe_code, reason = "DirectShow is COM")]
    fn run(&self, picked: Option<(usize, Mode)>) -> Result<Layout> {
        let refused = failed("the camera refused its own mode");
        let kind = picked.and_then(|(i, _)| self.kind(i));
        // Windows converts to RGB from anything the pipeline can't read itself.
        let subtype = match (&kind, picked) {
            // The grabber turns the other kinds of header down, where a converter may not.
            (Some(k), Some((_, m)))
                if m.coding != Coding::Other && k.0.formattype == FORMAT_VideoInfo =>
            {
                k.0.subtype
            }
            _ => MEDIASUBTYPE_RGB24,
        };
        let asked = AM_MEDIA_TYPE {
            majortype: MEDIATYPE_Video,
            subtype,
            ..AM_MEDIA_TYPE::default()
        };
        // SAFETY: every object and type is live. No clock means frames arrive as they're made
        // instead of being held back.
        unsafe {
            if let (Some(config), Some(k)) = (&self.config, &kind) {
                config.SetFormat(&raw const k.0).map_err(&refused)?;
            }
            grabber::ask(&self.grabber, &asked)
                .and_then(|()| {
                    self.builder.RenderStream(
                        Some(&CAPTURE_PIN),
                        &MEDIATYPE_Video,
                        &self.camera,
                        &self.grabber,
                        &self.end,
                    )
                })
                .and_then(|()| self.graph.cast::<IMediaFilter>()?.SetSyncSource(None))
                .map_err(&refused)?;
        }
        let got = Kind(grabber::catch(&self.grabber, self.latest.clone()).map_err(&refused)?);
        let layout = got
            .to_mf()
            .and_then(|t| layout(&t))
            .ok_or_else(|| Error::Failed("DirectShow gave an odd format".into()))?;
        // SAFETY: the graph is live.
        unsafe { self.graph.cast::<IMediaControl>().and_then(|c| c.Run()) }.map_err(&refused)?;
        Ok(layout)
    }
}

#[expect(unsafe_code, reason = "reading a media type is a COM call")]
fn layout(t: &IMFMediaType) -> Option<Layout> {
    if let Some(format) = format_of(t) {
        return Some(Layout::Ready(format));
    }
    let m = mode(t)?;
    // SAFETY: the key is a static.
    let stride = unsafe { t.GetUINT32(&MF_MT_DEFAULT_STRIDE) };
    Some(Layout::Bgr {
        width: m.width,
        height: m.height,
        down: stride.is_ok_and(|s| s.cast_signed() > 0),
    })
}

/// Replaces `out` with the picture in `raw` as packed RGB, top row first.
fn upright(raw: &[u8], (width, height): (u32, u32), down: bool, out: &mut Vec<u8>) {
    let row = width as usize * 3;
    let rows = raw
        .chunks(row.next_multiple_of(4))
        .take(height as usize)
        .filter_map(|r| r.get(..row));
    out.clear();
    let mut add = |r: &[u8]| {
        out.extend(r.as_chunks::<3>().0.iter().flat_map(|&[b, g, r]| [r, g, b]));
    };
    if down {
        rows.for_each(&mut add);
    } else {
        rows.rev().for_each(&mut add);
    }
}

/// A `DirectShow` camera streaming one of its modes.
pub struct Camera {
    /// Empty only while the camera is being opened again in another mode.
    rig: Option<Rig>,
    device: Device,
    modes: Vec<(usize, Mode)>,
    /// The size picked in the window, or 0.
    size: i64,
    /// `None` leaves the mode to the camera.
    tries: Tries<Option<(usize, Mode)>>,
    running: Option<(Option<Mode>, Layout)>,
    flowing: bool,
    /// How long the first frame gets.
    patience: Duration,
    heard: Instant,
    /// RGB as the graph gives it.
    raw: Vec<u8>,
    _mf: Mf,
    _mta: Mta,
}

impl std::fmt::Debug for Camera {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Camera")
            .field("name", &self.device.name)
            .field("running", &self.running)
            .finish_non_exhaustive()
    }
}

#[expect(
    unsafe_code,
    reason = "the DirectShow interface pointers aren't Send on their own"
)]
#[expect(
    clippy::non_send_fields_in_send_ty,
    reason = "filter graphs are free-threaded inside the MTA"
)]
// SAFETY: filters and graphs made in the MTA may be called from any thread in it, and `Mta`
// keeps it up.
unsafe impl Send for Camera {}

impl Camera {
    fn plain_modes(&self) -> Vec<Mode> {
        self.modes.iter().map(|m| m.1).collect()
    }

    /// Runs the best mode not tried yet, going on to the next if the camera refuses it.
    fn next_mode(&mut self) -> Result<()> {
        let mut refused = Error::Unsupported(format!(
            "The {} turned down every picture size it offers.",
            self.device.name
        ));
        while let Some(picked) = self.tries.next() {
            // Most drivers allow one instance, so the last one goes before the next loads.
            let rig = match self.rig.take().filter(|_| self.running.is_none()) {
                Some(rig) => rig,
                None => Rig::new(&self.device)?,
            };
            match rig.run(picked) {
                Ok(layout) => {
                    self.running = Some((picked.map(|p| p.1), layout));
                    self.heard = Instant::now();
                    self.rig = Some(rig);
                    return Ok(());
                }
                Err(e) => refused = e,
            }
            // A camera that's busy or blocked says so for every mode.
            let whole = matches!(refused, Error::Unsupported(_));
            if whole && !self.tries.failed() {
                break;
            }
        }
        Err(refused)
    }
}

impl Source for Camera {
    fn model(&self) -> &str {
        &self.device.name
    }

    fn start(&mut self) -> Result<()> {
        if self.running.is_some() {
            return Ok(());
        }
        let modes = self.plain_modes();
        let best = order(&self.device.id, &modes, self.size, crate::changes());
        let lightest = lightest(&modes, &best).and_then(|i| self.modes.get(i));
        let mut all: Vec<_> = best.iter().map(|&i| self.modes.get(i).copied()).collect();
        all.push(None);
        self.tries = Tries::new(all, lightest.map(|&m| Some(m)));
        self.next_mode()
    }

    fn controls(&mut self) -> Vec<Control> {
        let running = self.running.and_then(|r| r.0);
        let mut all = Vec::new();
        if !self.modes.is_empty() {
            all.push(Control {
                id: PICTURE_SIZE,
                name: "Picture Size",
                value: self.size,
                default: Some(0),
                range: Range::List(sizes(&self.plain_modes(), self.size, running.as_ref())),
                auto: None,
            });
        }
        if let Some(device) = self.rig.as_ref().and_then(|r| r.camera.cast().ok()) {
            all.extend(uvc::controls(&device));
        }
        all
    }

    fn set(&mut self, id: u32, value: i64, auto: bool) -> Result<()> {
        if id == PICTURE_SIZE {
            self.size = value;
            return Ok(());
        }
        self.rig
            .as_ref()
            .and_then(|r| r.camera.cast().ok())
            .map_or(Ok(()), |device| uvc::set(&device, id, value, auto))
    }

    fn frame(&mut self, out: &mut Vec<u8>) -> Result<Option<Format>> {
        let (Some(rig), Some((mode, layout))) = (&self.rig, self.running) else {
            return Err(Error::Failed("the camera hasn't started".into()));
        };
        let raw = match layout {
            Layout::Ready(_) => &mut *out,
            Layout::Bgr { .. } => &mut self.raw,
        };
        if !rig.latest.take(raw) {
            if rig.ended() {
                if self.flowing {
                    return Err(Error::Disconnected);
                }
                forget(&self.device.id, self.size);
                if self.tries.failed() && self.next_mode().is_ok() {
                    return Ok(None);
                }
                return Err(Error::Failed(format!("{} stopped", self.device.name)));
            }
            let limit = if self.flowing { STALL } else { self.patience };
            if self.heard.elapsed() < limit {
                return Ok(None);
            }
            self.patience = NEXT_FRAME;
            if !self.flowing {
                forget(&self.device.id, self.size);
            }
            if !self.flowing && self.tries.failed() && self.next_mode().is_ok() {
                return Ok(None);
            }
            let what = if self.flowing {
                "stopped sending frames"
            } else {
                "hasn't sent a frame"
            };
            return Err(Error::Failed(format!("{} {what}", self.device.name)));
        }
        if !self.flowing && self.tries.streamed() {
            return self.next_mode().map(|()| None);
        }
        if let Some(mode) = mode.filter(|_| !self.flowing && self.tries.settled()) {
            remember(&self.device.id, self.size, crate::changes(), mode);
        }
        (self.flowing, self.heard) = (true, Instant::now());
        let format = match layout {
            Layout::Ready(format) => format,
            Layout::Bgr {
                width,
                height,
                down,
            } => {
                upright(&self.raw, (width, height), down, out);
                Format::Raw {
                    pixels: Pixels::Rgb,
                    width,
                    height,
                    bt709: false,
                    full: true,
                }
            }
        };
        Ok((!out.is_empty()).then_some(format))
    }

    fn close(self: Box<Self>) -> Result<()> {
        drop(self);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_camera_media_foundation_has_is_listed_once() {
        let known = [(
            "HD Webcam".to_owned(),
            r"\\?\usb#vid_1&pid_2#6&1#{e5323777-f976-4f5b-9b55-b94699c46e44}\global".to_owned(),
        )];
        let path = r"\\?\USB#VID_1&PID_2#6&1#{65e8773d-8f56-11d0-a3b9-00a0c9223196}\global";
        assert!(listed("USB Video Device", path, &known));
        assert!(listed("HD Webcam", "", &known));
        let card = r"\\?\PCI#VEN_1#4&2#{65e8773d-8f56-11d0-a3b9-00a0c9223196}\global";
        assert!(
            !listed("HD Webcam", card, &known),
            "a card of the same name"
        );
        assert!(!listed("OBS Virtual Camera", "", &known));
    }

    #[test]
    fn rgb_comes_out_upright_and_unpadded() {
        // One red pixel over one blue one, each row padded to 4 bytes.
        let (red, blue) = ([0, 0, 255, 9], [255, 0, 0, 9]);
        let mut out = Vec::new();
        upright(&[blue, red].concat(), (1, 2), false, &mut out);
        assert_eq!(out, [255, 0, 0, 0, 0, 255]);
        upright(&[red, blue].concat(), (1, 2), true, &mut out);
        assert_eq!(out, [255, 0, 0, 0, 0, 255]);
    }

    /// Streams the camera named in `VIEWFINDER_DSHOW`, in every mode it offers.
    #[test]
    #[ignore = "needs a DirectShow camera named in VIEWFINDER_DSHOW"]
    fn streams_a_real_directshow_camera() {
        let name = std::env::var("VIEWFINDER_DSHOW").unwrap();
        let all = choices().unwrap();
        println!("{all:?}");
        let choice = Choice::Video {
            link: String::new(),
            name,
        };
        assert!(choice.find(&all).is_some());
        let mut camera = crate::open(&choice).unwrap();
        camera.start().unwrap();
        let mut out = Vec::new();
        assert!((0..500).any(|_| camera.frame(&mut out).unwrap().is_some()));
        camera.close().unwrap();
        let mut sizes = vec![0];
        let mut n = 0;
        while let Some(&size) = sizes.get(n) {
            let mut camera = open_choice(&choice).unwrap();
            camera.set(PICTURE_SIZE, size, false).unwrap();
            camera.start().unwrap();
            if n == 0 {
                sizes.extend(camera.modes.iter().map(|m| m.1.code()));
                sizes.dedup();
            }
            let mut out = Vec::new();
            let format = (0..20).find_map(|_| camera.frame(&mut out).unwrap());
            println!("{:?} gave {format:?}, {} bytes", camera.running, out.len());
            if let Some(Format::Raw {
                pixels,
                width,
                height,
                bt709,
                full,
            }) = format
            {
                let mut rgb = Vec::new();
                crate::convert::to_rgb(pixels, (width, height), (bt709, full), &out, &mut rgb)
                    .unwrap();
            } else {
                assert_eq!(format, Some(Format::Jpeg));
            }
            Box::new(camera).close().unwrap();
            n += 1;
        }
        // Closing and opening again is what a size change does.
        for _ in 0..10 {
            converts(&choice);
        }
    }

    /// Reads each mode Viewfinder can't read itself, and YUY2, through Windows' RGB conversion.
    fn converts(choice: &Choice) {
        let _mta = Mta::enter().unwrap();
        let _mf = Mf::start().unwrap();
        let found = wanted().unwrap();
        let device = found.iter().find(|d| choice.label() == d.name).unwrap();
        let mut modes = Rig::new(device).unwrap().modes();
        modes.retain(|(_, m)| matches!(m.coding, Coding::Other | Coding::Yuy2));
        for (i, m) in modes {
            let rig = Rig::new(device).unwrap();
            let coding = Coding::Other;
            let layout = rig.run(Some((i, Mode { coding, ..m }))).unwrap();
            let mut raw = Vec::new();
            assert!((0..20).any(|_| rig.latest.take(&mut raw)), "{m:?}");
            println!("{m:?} as RGB: {layout:?}, {} bytes", raw.len());
        }
    }
}

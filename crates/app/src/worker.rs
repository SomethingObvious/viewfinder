//! The camera and pipeline threads. Live view only runs while an app or the window watches,
//! which keeps the mirror down, the sensor cool and the battery full the rest of the time.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use canon::{Camera, Frame, Prop};
use shared::{Format, Shared};

use crate::cover::Cover;
use crate::exposure::{self, Steady};
use crate::face;
use crate::focus::{self, Search, Watch};
use crate::pipeline::{GPU, Look, OUTPUT, Pipeline, crop_size, preview_output};
use crate::{autoframe, general, selection, white};
use windows::Win32::Media::MediaFoundation::MFGetSystemTime;

/// So switching apps doesn't flap the mirror.
const LINGER: Duration = Duration::from_secs(10);
const CONSUMER_IDLE_MS: u64 = 2000;
/// gphoto waits up to 3 s for the mirror and a focus pass, so a live view that has sent nothing
/// for longer has stopped. On the T3 that usually means the sensor got warm.
const STALL: Duration = Duration::from_secs(6);
const NO_ANSWER: Duration = Duration::from_secs(3);
const REST: Duration = Duration::from_secs(60);
/// Just after power on the T3 can answer busy for a second or two while it cleans its sensor.
const FAILING: Duration = Duration::from_secs(10);
const ERROR_REST: Duration = Duration::from_secs(20);
const ABSENT_CHECK: Duration = Duration::from_secs(10);
const REOPEN: Duration = Duration::from_secs(2);
const ARRIVAL_SETTLE: Duration = Duration::from_millis(500);
/// How soon a camera that didn't take the close is opened and closed again.
const RECLOSE: Duration = Duration::from_secs(5);
const EASE: f32 = 0.04;
/// How much cooler than skin's target the middle of Warmth sits, where it looked right live.
const COOLER: f32 = 0.05;
const SAVE_SHOWN: Duration = Duration::from_secs(10);
/// The face finder takes a moment to start.
const FACE_WAIT: Duration = Duration::from_millis(1500);
/// How long live view runs before Frozen takes hold.
const FREEZE_AFTER: Duration = Duration::from_secs(1);
const SHOW_AFTER: Duration = Duration::from_secs(2);
/// How long a webcam's controls stay still before they're read back and saved, which holds up
/// the picture.
const CONTROLS_SETTLE: Duration = Duration::from_millis(400);
/// How many times in a row a search can lose the face before it waits to be asked.
const FACELESS: u32 = 3;
const ASLEEP: &str = "Can't find the camera. Turn it on, or half-press the shutter if it's asleep.";
pub(crate) const REFUSED: &str = "The camera is there but won't connect. Trying again.";

fn plain(e: &canon::Error) -> String {
    match e {
        canon::Error::NotFound | canon::Error::Disconnected => ASLEEP,
        canon::Error::Ptp {
            code: 0x2019 | 0xA102,
            ..
        } => "The camera is busy. Trying again.",
        canon::Error::Ptp { code: 0xA101, .. } => "The camera's battery is too low.",
        canon::Error::Ptp { code: 0xA005, .. } => {
            "The camera said no. Check that it isn't showing a menu."
        }
        canon::Error::NotAllowed { .. } | canon::Error::Unannounced(_) => {
            "The camera won't take that setting in this mode."
        }
        _ => "The camera didn't answer properly. Trying again.",
    }
    .to_owned()
}

/// Only this kind of error is worded for the window.
fn sentence(e: &capture::Error) -> Option<String> {
    match e {
        capture::Error::Unsupported(why) | capture::Error::Login(why) => Some(why.clone()),
        _ => None,
    }
}

const MODE_M: u32 = 3;
const FOCUS_MF: u32 = 3;
const PREVIEW: Format = Format {
    width: 1280,
    height: 720,
    fourcc: shared::NV12,
};

pub(crate) enum Command {
    Set(Prop, u32),
    Autofocus,
    Focus(i8),
    /// One of the camera's own controls, its value, and whether the camera picks it. No value
    /// keeps the one it's at, which a click on Manual does.
    Control(u32, Option<i64>, bool),
    /// Puts all of those back as the camera starts with them. One that isn't open gets this from
    /// its mark in `selection`.
    ResetControls,
    Retry,
}

#[derive(Clone, Default)]
pub(crate) struct Setting {
    pub prop: Option<Prop>,
    pub value: Option<u32>,
    pub allowed: Vec<u32>,
}

#[derive(Clone, Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent facts the window shows, not states of one machine"
)]
pub(crate) struct Status {
    pub camera: Option<String>,
    /// `camera` is plugged in or picked, but hasn't been opened since.
    pub listed: bool,
    pub problem: Option<String>,
    pub live: bool,
    pub fps: f32,
    pub consumer: Option<Format>,
    /// It takes none of the EOS controls, which goes for some Canons too.
    pub not_eos: bool,
    pub battery: Option<u32>,
    pub mode: Option<u32>,
    pub settings: Vec<Setting>,
    pub vcam: Option<String>,
    pub vsr_available: bool,
    pub vsr_problem: Option<String>,
    pub resting: bool,
    /// The camera turned its login down, and isn't asked again until someone says so.
    pub refused: bool,
    pub paused: bool,
    pub frame_ms: f32,
    /// Decode, pixel repair, the GPU and output.
    pub stage_ms: [f32; 4],
    pub stuck: usize,
    pub smoothing: bool,
    pub focus_mode: Option<u32>,
    pub off_target: Option<f32>,
    pub focus: focus::Report,
    pub white_held: Option<u32>,
    pub light: Option<u32>,
    pub white_unseen: bool,
    pub hidden: bool,
    pub frozen: bool,
    /// How the last photo went, with the reason if it wasn't saved.
    pub photo: Option<Result<(), String>>,
    /// Why the picture picked for Hidden wasn't used or saved.
    pub cover_problem: Option<String>,
    /// The hotkeys another app got to first.
    pub keys_taken: [bool; 4],
    /// What a webcam lets apps change.
    pub controls: Vec<capture::Control>,
}

impl Status {
    fn summary(&self) -> String {
        format!(
            "camera {:?}, live {}, consumer {:?}, problem {:?}, super resolution {} {:?}, virtual camera {:?}",
            self.camera,
            self.live,
            self.consumer,
            self.problem,
            self.vsr_available,
            self.vsr_problem,
            self.vcam
        )
    }
}

/// Appends to `%LOCALAPPDATA%\Viewfinder\viewfinder.log`, starting over past 1 MB.
pub(crate) fn log(line: &str) {
    use std::io::Write;
    if cfg!(test) {
        return;
    }
    let Some(dir) =
        std::env::var_os("LOCALAPPDATA").map(|d| std::path::PathBuf::from(d).join("Viewfinder"))
    else {
        return;
    };
    std::fs::create_dir_all(&dir).ok();
    let path = dir.join("viewfinder.log");
    let fresh = std::fs::metadata(&path).is_ok_and(|m| m.len() > 1 << 20);
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(!fresh)
        .write(true)
        .truncate(fresh)
        .open(path);
    if let Ok(mut file) = file {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        writeln!(file, "{secs} {line}").ok();
    }
}

#[derive(Default)]
pub(crate) struct Preview {
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<u8>,
    pub fresh: bool,
    pub histogram: Vec<u32>,
    /// The camera's own picture for Compare, kept apart so the processed picture never skips.
    pub still: Vec<u8>,
    pub still_size: (usize, usize),
    pub still_fresh: bool,
}

#[derive(Clone, Copy, Debug, Default)]
struct Measure {
    frame: u64,
    level: f32,
    sharpness: Option<f32>,
    face_width: Option<f32>,
    cast: Option<white::Cast>,
}

type Repaint = Box<dyn Fn() + Send>;

pub(crate) struct Hub {
    pub(crate) status: Mutex<Status>,
    pub(crate) look: Mutex<Look>,
    pub(crate) preview: Mutex<Preview>,
    pub(crate) preview_wanted: AtomicBool,
    pub(crate) compare: AtomicBool,
    /// Each costs about 0.2 ms a frame.
    want_sharpness: AtomicBool,
    want_cast: AtomicBool,
    pub(crate) want_original: AtomicBool,
    pub(crate) exposure: Mutex<exposure::Prefs>,
    pub(crate) chosen: Mutex<capture::Choice>,
    pub(crate) general: Mutex<general::Prefs>,
    pub(crate) adjust: Mutex<crate::adjust::Adjust>,
    /// When Auto was pressed, until it sets the sliders. Taken with `adjust` locked, so it can't
    /// land on sliders that were loaded after the press.
    auto_asked: Mutex<Option<Instant>>,
    /// Never saved, so each start shows the camera.
    hidden: AtomicBool,
    /// Shown to apps while hidden, instead of the plain card.
    pub(crate) cover: Mutex<Option<Arc<Cover>>>,
    /// Held while `cover` and its saved copy change together.
    pub(crate) cover_turn: Mutex<crate::cover::Turn>,
    /// Never saved either.
    frozen: AtomicBool,
    want_photo: AtomicBool,
    pub(crate) keys: Mutex<crate::hotkeys::Keys>,
    measure: Mutex<Measure>,
    post_white: Mutex<Option<white::Cast>>,
    consumer_active: AtomicBool,
    /// An app is reading, or only stopped for a moment.
    in_call: AtomicBool,
    paused: AtomicBool,
    quit: AtomicBool,
    released: AtomicBool,
    /// The newest frame, whether it's new, its number and its format.
    mailbox: Mutex<(Vec<u8>, bool, u64, capture::Format)>,
    /// Frozen has a picture to hold on to.
    held: AtomicBool,
    /// Frozen is on but has none yet, so apps get nothing.
    waiting: AtomicBool,
    /// The number of the last frame from an earlier call or camera.
    stale: AtomicU64,
    /// When the first picture came since live view last started.
    started: Mutex<Option<Instant>>,
    mail: Condvar,
    repaint: Mutex<Option<Repaint>>,
}

impl Hub {
    pub(crate) fn new(look: Look) -> Arc<Self> {
        Arc::new(Self {
            status: Mutex::default(),
            look: Mutex::new(look),
            preview: Mutex::default(),
            preview_wanted: AtomicBool::new(false),
            compare: AtomicBool::new(false),
            want_sharpness: AtomicBool::new(false),
            want_cast: AtomicBool::new(false),
            want_original: AtomicBool::new(false),
            exposure: Mutex::default(),
            chosen: Mutex::default(),
            general: Mutex::default(),
            adjust: Mutex::default(),
            auto_asked: Mutex::new(None),
            hidden: AtomicBool::new(false),
            cover: Mutex::new(None),
            cover_turn: Mutex::default(),
            frozen: AtomicBool::new(false),
            held: AtomicBool::new(false),
            waiting: AtomicBool::new(false),
            want_photo: AtomicBool::new(false),
            keys: Mutex::new(crate::hotkeys::defaults()),
            measure: Mutex::default(),
            post_white: Mutex::new(None),
            consumer_active: AtomicBool::new(false),
            in_call: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            quit: AtomicBool::new(false),
            released: AtomicBool::new(false),
            mailbox: Mutex::new((Vec::new(), false, 0, capture::Format::Jpeg)),
            stale: AtomicU64::new(0),
            started: Mutex::new(None),
            mail: Condvar::new(),
            repaint: Mutex::new(None),
        })
    }

    pub(crate) fn on_repaint(&self, f: impl Fn() + Send + 'static) {
        *lock(&self.repaint) = Some(Box::new(f));
    }

    pub(crate) fn repaint(&self) {
        if let Some(f) = lock(&self.repaint).as_ref() {
            f();
        }
    }

    fn watched(&self) -> bool {
        !self.hidden()
            && (self.consumer_active.load(Ordering::Relaxed)
                || (self.preview_wanted.load(Ordering::Relaxed)
                    && !self.paused.load(Ordering::Relaxed)))
    }

    pub(crate) fn hidden(&self) -> bool {
        self.hidden.load(Ordering::Relaxed)
    }

    /// Asks for a photo, if there's a picture to take one of.
    pub(crate) fn ask_photo(&self) {
        self.update(|s| s.photo = None);
        self.want_photo.store(self.pictured(), Ordering::Relaxed);
    }

    /// Whether apps get a picture, from the camera or one that's frozen.
    pub(crate) fn pictured(&self) -> bool {
        let live = || lock(&self.status).live && !self.waiting.load(Ordering::Relaxed);
        !self.hidden() && (self.held.load(Ordering::Relaxed) || live())
    }

    pub(crate) fn frozen(&self) -> bool {
        self.frozen.load(Ordering::Relaxed)
    }

    pub(crate) fn ask_auto(&self) {
        *lock(&self.auto_asked) = Some(Instant::now());
    }

    pub(crate) fn drop_auto(&self) {
        *lock(&self.auto_asked) = None;
    }

    pub(crate) fn set_frozen(&self, frozen: bool) {
        self.drop_auto();
        if self.frozen.swap(frozen, Ordering::Relaxed) != frozen {
            self.update(|s| s.frozen = frozen);
            if !frozen && !self.consumer_active.load(Ordering::Relaxed) {
                // Or a call could start with the frozen picture while a slow camera takes its next.
                self.drop_frames();
            }
        }
    }

    pub(crate) fn set_hidden(&self, hidden: bool) {
        self.drop_auto();
        if self.hidden.swap(hidden, Ordering::Relaxed) != hidden {
            log(if hidden {
                "camera hidden"
            } else {
                "camera shown"
            });
            self.update(|s| s.hidden = hidden);
        }
    }

    fn post(&self, frame: &mut Vec<u8>, pulled: u64, format: capture::Format) {
        lock(&self.started).get_or_insert_with(Instant::now);
        let mut mailbox = lock(&self.mailbox);
        std::mem::swap(&mut mailbox.0, frame);
        (mailbox.1, mailbox.2, mailbox.3) = (true, pulled, format);
        drop(mailbox);
        self.mail.notify_one();
    }

    /// Whether apps get the frozen picture. Picked before the first one of this call, Frozen
    /// waits for it, as the last one decoded could be from an earlier call. A camera's first
    /// pictures are often dark, so it waits those out too. Once held, a picture outlasts its
    /// camera until the call ends.
    fn hold(&self, newest: u64) -> bool {
        let current = self.is_current(newest);
        let settled = || lock(&self.started).is_none_or(|t| t.elapsed() >= FREEZE_AFTER);
        let held = if self.held.load(Ordering::Relaxed) {
            current || self.in_call.load(Ordering::Relaxed)
        } else {
            current && settled()
        };
        let frozen = self.frozen();
        let held = frozen && held;
        self.held.store(held, Ordering::Relaxed);
        self.waiting.store(frozen && !held, Ordering::Relaxed);
        held
    }

    /// Whether a frame came since this call began.
    fn is_current(&self, frame: u64) -> bool {
        frame > self.stale.load(Ordering::Relaxed)
    }

    /// Marks every frame so far as old, so apps don't get them from now on.
    fn drop_frames(&self) {
        let last = lock(&self.mailbox).2;
        self.stale.store(last, Ordering::Relaxed);
    }

    /// A call starts with its own picture when Frozen was left on, even if the window kept the
    /// camera running in between. A live camera's newest is still good, and a slow one can take
    /// seconds to send the next.
    fn new_call(&self) {
        if self.frozen() || !lock(&self.status).live {
            self.drop_frames();
        }
        self.held.store(false, Ordering::Relaxed);
    }

    pub(crate) fn update(&self, f: impl FnOnce(&mut Status)) {
        let mut status = lock(&self.status);
        let (before, was_live) = (status.summary(), status.live);
        f(&mut status);
        let (after, stopped) = (status.summary(), was_live && !status.live);
        drop(status);
        if stopped {
            *lock(&self.started) = None;
            // Or the next camera's first frame, often a dark one, would set the sliders.
            self.drop_auto();
        }
        if after != before {
            log(&after);
        }
        self.repaint();
    }
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(crate) fn spawn(hub: Arc<Hub>, commands: Receiver<Command>) {
    let h = hub.clone();
    thread::Builder::new()
        .name("camera".into())
        .spawn(move || camera_loop(&h, &commands))
        .ok();
    thread::Builder::new()
        .name("pipeline".into())
        .spawn(move || pipeline_loop(&hub))
        .ok();
    thread::Builder::new()
        .name("camera watch".into())
        .spawn(watch_camera)
        .ok();
}

/// A camera that drains its battery or slows down before it locks up shows here first.
fn tally(asked: &mut (Instant, u32, u32, Duration), cam: &Camera) {
    asked.2 += 1;
    if asked.0.elapsed() >= Duration::from_secs(60) {
        log(&format!(
            "camera, last minute: {} frames from {} requests taking {:.1} ms each, battery {:?}",
            asked.1,
            asked.2,
            asked.3.as_secs_f64() * 1e3 / f64::from(asked.2.max(1)),
            cam.battery().map(canon::values::battery_label)
        ));
        *asked = (Instant::now(), 0, 0, Duration::ZERO);
    }
}

/// A request the camera sits on is the last thing it does before it locks up.
#[expect(
    clippy::disallowed_methods,
    reason = "a thread of its own that only checks once a second"
)]
fn watch_camera() {
    let mut told = false;
    loop {
        thread::sleep(Duration::from_secs(1));
        match canon::wpd::waiting() {
            Some((op, waited)) if waited >= NO_ANSWER => {
                if !told {
                    log(&format!(
                        "the camera hasn't answered {op:#06x} in {:.0} s",
                        waited.as_secs_f32()
                    ));
                    told = true;
                }
            }
            _ if told => {
                log("the camera answered again");
                told = false;
            }
            _ => {}
        }
    }
}

fn camera_loop(hub: &Hub, commands: &Receiver<Command>) {
    crate::mta();
    let watching = canon::watch_arrivals();
    if !watching {
        log("can't register for device arrivals, so the camera is looked for every few seconds");
    }
    let mut camera = CameraThread::new(hub, commands, watching);
    while !hub.quit.load(Ordering::Relaxed) {
        camera.step();
    }
    match camera.release() {
        Ok(()) => log("handed the camera back on the way out"),
        Err(e) => log(&format!(
            "couldn't hand the camera back on the way out ({e})"
        )),
    }
    // One stopped halfway would leave its body in remote mode.
    for closing in camera.unclosed.iter_mut().filter_map(|u| u.closing.take()) {
        closing.join().ok();
    }
    hub.released.store(true, Ordering::Relaxed);
}

/// Without it the T3 kept streaming with its sensor on, and with the lighting optimizer and
/// white balance as live view set them.
#[expect(
    clippy::disallowed_methods,
    reason = "runs once on the way out, after the window has closed"
)]
pub(crate) fn let_go(hub: &Hub) {
    hub.quit.store(true, Ordering::Relaxed);
    let started = Instant::now();
    let olympus = matches!(
        *lock(&hub.chosen),
        capture::Choice::Ptp {
            vendor: capture::Vendor::Olympus,
            ..
        }
    );
    // Those can take 5 s to change mode, and won't be asked anything else until they have.
    let patience = Duration::from_secs(if olympus { 8 } else { 3 });
    while !hub.released.load(Ordering::Relaxed) && started.elapsed() < patience {
        thread::sleep(Duration::from_millis(20));
    }
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "independent facts about the camera, not states of one machine"
)]
struct CameraThread<'a> {
    hub: &'a Hub,
    commands: &'a Receiver<Command>,
    watching: bool,
    chosen: capture::Choice,
    camera: Option<Camera>,
    other: Option<Box<dyn capture::Source>>,
    jpeg: Vec<u8>,
    last_watched: Option<Instant>,
    /// [`Hub::watched`] at the step before.
    watched: bool,
    arrivals: u64,
    window_alone: Option<Instant>,
    counted: (Instant, u32),
    /// When the minute started, its frames, the requests for one and their time.
    asked: (Instant, u32, u32, Duration),
    last_frame: Instant,
    rest_until: Option<Instant>,
    failing_since: Option<Instant>,
    /// The camera turned its login down. Cameras lock an account after a few of those, so it
    /// isn't tried again until someone asks.
    login_refused: bool,
    /// A picture has come since the last refusal, so the login is right and the next refusal is
    /// worth one more try.
    signed_in: bool,
    /// `other` has been told to start.
    started: bool,
    /// The last camera opened but then failed, so its reason stays up until a picture comes.
    broke: bool,
    /// Since when the camera has answered without a picture.
    quiet: Option<Instant>,
    unclosed: Vec<Unclosed>,
    /// Webcam controls changed but not saved yet, and when the last one was.
    unsaved: Vec<(u32, i64, bool)>,
    changed: Option<Instant>,
    /// [`capture::changes`] when the camera was last looked for.
    looked: u64,
    /// The same for what's plugged in beside it.
    looked_beside: u64,
    exposure: SteadyState,
    pulled: u64,
    focus: FocusState,
    white: WhiteState,
}

/// A Canon that refused its close, which may have left its live view and sensor running.
struct Unclosed {
    id: String,
    tried: Instant,
    /// Another try, on a thread of its own so a slow or hung body can't hold up the camera in use.
    closing: Option<thread::JoinHandle<bool>>,
}

/// Whether the body is closed now, or gone.
fn close_again(id: &str) -> bool {
    log("opening a camera again to finish closing it");
    match Camera::open_at(id).map(Camera::close) {
        Ok(Ok(()) | Err(canon::Error::Disconnected)) => true,
        Ok(Err(e)) => {
            log(&format!("the camera didn't take the close: {e}"));
            false
        }
        // One that was busy for the close can still be busy now. Off or unplugged closes it too.
        Err(_) => canon::wpd::device_ids().is_ok_and(|ids| ids.iter().all(|i| i != id)),
    }
}

struct SteadyState {
    started: Instant,
    steady: Steady,
    on: bool,
    brightness: f32,
    seen: u64,
}

impl<'a> CameraThread<'a> {
    fn new(hub: &'a Hub, commands: &'a Receiver<Command>, watching: bool) -> Self {
        Self {
            hub,
            commands,
            watching,
            chosen: capture::Choice::default(),
            camera: None,
            other: None,
            jpeg: Vec::new(),
            last_watched: None,
            watched: false,
            arrivals: 0,
            window_alone: None,
            counted: (Instant::now(), 0),
            asked: (Instant::now(), 0, 0, Duration::ZERO),
            last_frame: Instant::now(),
            rest_until: None,
            failing_since: None,
            login_refused: false,
            signed_in: false,
            started: false,
            broke: false,
            quiet: None,
            unclosed: Vec::new(),
            unsaved: Vec::new(),
            changed: None,
            looked: 0,
            looked_beside: 0,
            exposure: SteadyState {
                started: Instant::now(),
                steady: Steady::default(),
                on: false,
                brightness: f32::NAN,
                seen: 0,
            },
            pulled: 0,
            focus: FocusState::default(),
            white: WhiteState::default(),
        }
    }

    fn step(&mut self) {
        if canon::arrivals() != self.arrivals {
            self.arrivals = canon::arrivals();
            log("the camera turned on or was plugged in");
        }
        self.follow_choice();
        self.finish_closing();
        self.pause_if_alone();
        let watched = self.hub.watched();
        // Counted from the step that sees it end, as time the laptop spent asleep doesn't count.
        if std::mem::replace(&mut self.watched, watched) || watched {
            self.last_watched = Some(Instant::now());
        }
        let wanted = !self.hub.hidden() && self.last_watched.is_some_and(|t| t.elapsed() < LINGER);
        if !wanted {
            self.save_changed();
            if let Some(other) = self.other.take() {
                if let Err(e) = other.close() {
                    log(&format!("the camera didn't take the close: {e}"));
                }
                self.hub.update(|s| {
                    s.live = false;
                    s.fps = 0.0;
                    s.controls.clear();
                    s.problem = None;
                });
            }
            self.idle();
            if !self.hub.in_call.load(Ordering::Relaxed) {
                self.hub.drop_frames();
            }
            self.notice_unplugged();
            if resume_asked(self.commands, Duration::from_millis(250)) {
                self.window_alone = Some(Instant::now());
                self.pause_if_alone();
                self.sign_in_again();
            }
            return;
        }
        if self.resting() {
            return;
        }
        if self.login_refused {
            if resume_asked(self.commands, Duration::from_millis(250)) {
                self.sign_in_again();
            }
            return;
        }
        if self.camera.is_none() && self.other.is_none() {
            self.open();
            return;
        }
        if self.other.is_some() {
            self.look_beside();
            self.pass_other();
            return;
        }
        let mut stalled = false;
        let result = self.pass(&mut stalled);
        self.settle(result, stalled);
    }

    fn finish_closing(&mut self) {
        self.unclosed.retain_mut(|u| {
            if let Some(done) = u.closing.take_if(|t| t.is_finished()) {
                u.tried = Instant::now();
                if done.join().unwrap_or(false) {
                    return false;
                }
            }
            if u.closing.is_none() && u.tried.elapsed() >= RECLOSE {
                u.tried = Instant::now();
                let id = u.id.clone();
                let closing = thread::Builder::new().name("camera close".into());
                u.closing = closing
                    .spawn(move || {
                        crate::mta();
                        close_again(&id)
                    })
                    .ok();
            }
            true
        });
    }

    /// Whether the chosen Canon is being closed on another thread right now.
    fn is_closing(&self) -> bool {
        let mut closing = self
            .unclosed
            .iter()
            .filter(|u| u.closing.is_some())
            .peekable();
        closing.peek().is_some()
            && canon_id(&self.chosen)
                .and_then(Result::ok)
                .is_some_and(|id| closing.any(|u| u.id == id))
    }

    /// Between calls nothing asks the camera anything, so a plug pulled then only shows here, and
    /// so does putting it back.
    fn notice_unplugged(&mut self) {
        let changes = capture::changes();
        let shut = self.camera.is_none() && self.other.is_none();
        if changes == self.looked || !shut || matches!(self.chosen, capture::Choice::Network(_)) {
            return;
        }
        self.looked = changes;
        let found = capture::list();
        capture::look_beside(&capture::opened(), &found);
        let there = self.chosen.find(&found).and_then(|i| found.get(i));
        let there = there.map(|c| c.label().to_owned());
        if there.is_some() == lock(&self.hub.status).camera.is_some() {
            return;
        }
        let missing = there.is_none().then(|| self.missing());
        self.hub
            .update(|s| (s.camera, s.listed, s.problem) = (there, true, missing));
    }

    /// A webcam plugged in during the call isn't this one, even with the same name.
    fn look_beside(&mut self) {
        let changes = capture::changes();
        if changes == self.looked_beside || !matches!(self.chosen, capture::Choice::Video { .. }) {
            return;
        }
        self.looked_beside = changes;
        let opened = capture::opened();
        // Listing them can take a while, and this thread has frames to read.
        let spawned = thread::Builder::new().spawn(move || {
            crate::mta();
            capture::look_beside(&opened, &capture::list());
        });
        if let Err(e) = spawned {
            log(&format!("can't look for other webcams: {e}"));
        }
    }

    /// Notes where a webcam is now when it was opened in another port than the last time. `last`
    /// is what was open before, as only a webcam seen in this run is known not to be a twin.
    fn follow_move(&mut self, last: &str) {
        let capture::Choice::Video { link, name } = &self.chosen else {
            return;
        };
        let now = capture::opened();
        if !last.eq_ignore_ascii_case(link)
            || now.eq_ignore_ascii_case(link)
            || !capture::moved_alone()
        {
            return;
        }
        let moved = capture::Choice::Video {
            link: now,
            name: name.clone(),
        };
        let mut chosen = lock(&self.hub.chosen);
        if *chosen == self.chosen {
            log("the webcam is in another port");
            selection::follow(&self.chosen, &moved);
            chosen.clone_from(&moved);
            self.chosen = moved;
        }
        drop(chosen);
    }

    fn sign_in_again(&mut self) {
        if std::mem::take(&mut self.login_refused) {
            self.hub.update(|s| (s.refused, s.problem) = (false, None));
        }
    }

    /// Between calls the body stays open and awake with live view off. A T3 that puts itself
    /// to sleep while Windows holds its session sometimes locks up until the battery comes out.
    fn idle(&mut self) {
        let Some(cam) = self.camera.as_mut() else {
            return;
        };
        let was_live = lock(&self.hub.status).live;
        let mut result = cam.stay_awake();
        if result.is_ok() && cam.evf_on() {
            result = cam.stop_live_view();
        }
        let gone = match &result {
            Err(canon::Error::Disconnected) => true,
            Err(_) => !cam.present(),
            Ok(()) => false,
        };
        if gone {
            self.lose_camera();
        } else if was_live || result.is_err() {
            if let Err(e) = &result
                && was_live
            {
                log(&format!("the camera didn't leave live view: {e}"));
            }
            self.hub.update(|s| {
                s.live = false;
                s.fps = 0.0;
                s.problem = None;
            });
        }
    }

    fn lose_camera(&mut self) {
        self.camera = None;
        // Arrivals tell when it was really off. Without them, any drop could have been that.
        if !self.watching {
            self.focus.lens = None;
        }
        self.hub.update(|s| {
            s.camera = None;
            s.live = false;
            s.fps = 0.0;
            s.problem = Some(ASLEEP.into());
        });
    }

    fn close(&mut self, cam: Camera) -> Result<(), canon::Error> {
        let id = cam.id();
        let closed = cam.close();
        if let Err(e) = &closed
            && *e != canon::Error::Disconnected
        {
            log(&format!("the camera didn't take the close: {e}"));
            self.unclosed.push(Unclosed {
                id,
                tried: Instant::now(),
                closing: None,
            });
        }
        closed
    }

    fn release(&mut self) -> Result<(), String> {
        self.save_changed();
        match (self.camera.take(), self.other.take()) {
            (Some(cam), _) => self.close(cam).map_err(|e| e.to_string()),
            (_, Some(other)) => other.close().map_err(|e| e.to_string()),
            (None, None) => Ok(()),
        }
    }

    fn follow_choice(&mut self) {
        let chosen = lock(&self.hub.chosen).clone();
        if chosen == self.chosen {
            return;
        }
        log(&format!("switching to {}", chosen.label()));
        if let Err(e) = self.release() {
            log(&format!("the last camera didn't take the close: {e}"));
        }
        self.chosen = chosen;
        self.rest_until = None;
        self.failing_since = None;
        (self.login_refused, self.signed_in, self.broke) = (false, false, false);
        // Hidden can keep the new one from being opened, so look whether it's there.
        self.looked = u64::MAX;
        let network = matches!(self.chosen, capture::Choice::Network(_));
        let named = network.then(|| self.chosen.label().to_owned());
        self.hub.update(|s| {
            (s.camera, s.listed) = (named, network);
            s.live = false;
            s.fps = 0.0;
            (s.resting, s.refused, s.not_eos) = (false, false, false);
            s.controls.clear();
            s.problem = None;
        });
        self.forget_eos();
        self.hub.drop_frames();
        // Anything still waiting was meant for the last camera.
        while self.commands.try_recv().is_ok() {}
        // The new one gets the whole time before Pause After.
        self.window_alone = None;
    }

    /// Drops what was worked out for the last EOS body, so none of it lands on the next camera.
    fn forget_eos(&mut self) {
        *lock(&self.hub.post_white) = None;
        self.focus = FocusState::default();
        self.white = WhiteState::default();
        self.hub.want_sharpness.store(false, Ordering::Relaxed);
        self.hub.want_cast.store(false, Ordering::Relaxed);
        self.hub.update(|s| {
            s.settings.clear();
            (s.battery, s.mode, s.focus_mode, s.off_target) = (None, None, None, None);
            (s.white_held, s.light, s.white_unseen) = (None, None, false);
            s.focus = focus::Report::default();
        });
    }

    /// Live view warms the T3 and runs its battery down.
    fn pause_if_alone(&mut self) {
        let alone = !self.hub.consumer_active.load(Ordering::Relaxed)
            && self.hub.preview_wanted.load(Ordering::Relaxed);
        self.window_alone = alone.then(|| self.window_alone.unwrap_or_else(Instant::now));
        let after = lock(&self.hub.general).pause();
        let paused = self
            .window_alone
            .zip(after)
            .is_some_and(|(t, after)| t.elapsed() >= after);
        if self.hub.paused.swap(paused, Ordering::Relaxed) != paused {
            self.hub.update(|s| s.paused = paused);
        }
    }

    fn resting(&mut self) -> bool {
        if self.rest_until.is_some_and(|t| Instant::now() < t) {
            // Turning the camera off and on again is the usual cure, so that ends the rest too.
            let retry = matches!(
                self.commands.recv_timeout(Duration::from_millis(500)),
                Ok(Command::Retry)
            );
            if retry || canon::arrived() {
                self.rest_until = None;
                self.hub.update(|s| {
                    s.resting = false;
                    s.problem = None;
                });
            }
            return true;
        }
        if self.rest_until.take().is_some() {
            self.hub.update(|s| s.resting = false);
        }
        false
    }

    fn open(&mut self) {
        if self.is_closing() {
            wait_for_camera(self.commands, Duration::from_millis(250), self.looked);
            return;
        }
        canon::arrived();
        self.looked = capture::changes();
        self.looked_beside = self.looked;
        let Some(id) = canon_id(&self.chosen) else {
            return self.open_other();
        };
        match id.and_then(|id| Camera::open_at(&id)) {
            Ok(c) => {
                self.unclosed.retain(|u| u.id != c.id());
                crate::vcam::remember_model(c.model());
                self.hub.update(|s| {
                    (s.camera, s.listed) = (Some(c.model().to_owned()), false);
                    s.not_eos = false;
                    s.problem = None;
                });
                self.camera = Some(c);
                self.failing_since = None;
            }
            Err(e) if e.no_live_view() => {
                self.forget_eos();
                self.open_other();
            }
            Err(e) => {
                self.unreachable(&e.to_string(), e == canon::Error::NotFound, None);
            }
        }
    }

    fn open_other(&mut self) {
        let last = capture::opened();
        match capture::open(&self.chosen) {
            Ok(mut other) => {
                self.follow_move(&last);
                crate::vcam::remember_model(other.model());
                let mut saved = selection::controls(&self.chosen);
                if selection::needs_reset(&self.chosen) {
                    saved = other.controls().iter().filter_map(as_started).collect();
                    selection::save_controls(&self.chosen, &saved);
                }
                send_saved(other.as_mut(), &saved);
                self.hub.update(|s| {
                    (s.not_eos, s.listed) = (true, false);
                    if !self.broke || s.problem.is_none() {
                        s.camera = Some(other.model().to_owned());
                        s.problem = None;
                    }
                });
                self.other = Some(other);
                (self.started, self.quiet) = (false, None);
                self.failing_since = None;
            }
            Err(e) => {
                self.unreachable(&e.to_string(), e == capture::Error::NotFound, sentence(&e));
            }
        }
    }

    /// `said` is the camera's own reason, when it's worded for the window.
    fn unreachable(&mut self, why: &str, absent: bool, said: Option<String>) {
        let said = if absent {
            self.missing()
        } else {
            said.unwrap_or_else(|| REFUSED.to_owned())
        };
        self.broke = false;
        if lock(&self.hub.status).problem.as_ref() != Some(&said) {
            log(&format!("can't open the camera: {why}"));
        }
        self.hub.update(|s| {
            s.camera = None;
            s.controls.clear();
            s.problem = Some(said);
        });
        let wait = if absent && self.watching {
            ABSENT_CHECK
        } else {
            REOPEN
        };
        wait_for_camera(self.commands, wait, self.looked);
    }

    fn missing(&self) -> String {
        match &self.chosen {
            capture::Choice::Video { name, .. } => {
                format!("Can't find the {name}. Plug it in, or pick another camera.")
            }
            capture::Choice::Network(address) => format!(
                "Can't find a camera at {}. Check that it's on, and that its address is right.",
                address.host()
            ),
            capture::Choice::Ptp { .. } => ASLEEP.to_owned(),
        }
    }

    fn run_commands(&mut self) -> Result<(), canon::Error> {
        let hub = self.hub;
        let Some(cam) = self.camera.as_mut() else {
            return Ok(());
        };
        while let Ok(cmd) = self.commands.try_recv() {
            // Someone at the window counts as watching, so the pause waits for them.
            self.window_alone = self.window_alone.map(|_| Instant::now());
            let manual = cam.get(Prop::FocusMode) == Some(FOCUS_MF);
            match cmd {
                Command::Set(prop, value) => cam.set(prop, value)?,
                Command::Autofocus if manual || !lock(&hub.exposure).autofocus => {}
                Command::Autofocus if lock(&hub.exposure).camera_af => {
                    cam.autofocus()?;
                    self.focus.forget();
                }
                Command::Autofocus => {
                    self.focus.faceless = 0;
                    self.focus
                        .start(hub, focus::SEARCH, self.pulled, Why::Press);
                }
                Command::Focus(step) => {
                    self.focus.pending = None;
                    self.focus.why = Why::Hold;
                    self.focus
                        .stop(hub, self.exposure.started.elapsed().as_secs_f64());
                    self.focus.drive(cam, step)?;
                    self.focus.keep();
                }
                Command::Control(..) | Command::Retry | Command::ResetControls => {}
            }
        }
        Ok(())
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "runs on the camera thread, where waiting for the body is fine"
    )]
    fn pass(&mut self, stalled: &mut bool) -> Result<(), canon::Error> {
        let hub = self.hub;
        self.run_commands()?;
        let Some(cam) = self.camera.as_mut() else {
            return Ok(());
        };
        if !lock(&hub.status).live {
            cam.start_live_view()?;
            self.focus.faceless = 0;
            let prefs = *lock(&hub.exposure);
            let settle = self.pulled + STARTUP_SETTLE;
            if self.focus.lost(&prefs, cam) {
                self.focus.restore(hub, cam, settle)?;
            } else if prefs.autofocus
                && prefs.hold_focus
                && !prefs.camera_af
                && cam.get(Prop::FocusMode) != Some(FOCUS_MF)
            {
                // Live view starts again whenever an app opens the camera.
                self.focus.start(hub, focus::NUDGE, settle, Why::Hold);
            }
            self.last_frame = Instant::now();
            log(&format!(
                "live view: dial {:?}, mode {:?}, ISO {:?}, shutter {:?}, lighting optimizer {:?}, exposure simulation {:?}, auto power off {:?}",
                cam.get(Prop::AeModeDial),
                cam.get(Prop::AeMode),
                cam.get(Prop::Iso).map(canon::values::iso_label),
                cam.get(Prop::Shutter).map(canon::values::shutter_label),
                cam.get(Prop::Alo).map(|v| format!("{v:#x}")),
                cam.get(Prop::ExposureSim),
                cam.get(Prop::AutoPowerOff),
            ));
            log(&format!(
                "white balance {:?}, colour temperature {:?}, allowed {:?} and {:?}, unnamed {:?}",
                cam.get(Prop::WhiteBalance),
                cam.get(Prop::ColorTemp),
                cam.allowed(Prop::WhiteBalance),
                cam.allowed(Prop::ColorTemp),
                cam.unnamed(),
            ));
            hub.update(|s| s.live = true);
            publish_settings(hub, cam);
            self.exposure.on = false;
            self.white.on = false;
        }
        tally(&mut self.asked, cam);
        let asked_at = Instant::now();
        let pulled = cam.frame(&mut self.jpeg);
        self.asked.3 += asked_at.elapsed();
        match pulled? {
            Frame::Jpeg => {
                self.asked.1 += 1;
                self.pulled += 1;
                hub.post(&mut self.jpeg, self.pulled, capture::Format::Jpeg);
                self.counted.1 += 1;
                self.last_frame = Instant::now();
            }
            Frame::NotReady if self.last_frame.elapsed() > STALL => *stalled = true,
            Frame::NotReady => thread::sleep(Duration::from_millis(5)),
        }

        let measure = *lock(&hub.measure);
        let (seq, level, prefs, exposed) = self.exposure.update(hub, cam, &measure)?;
        if exposed {
            self.focus.exposure_changed(self.pulled);
        }
        let t = self.exposure.started.elapsed().as_secs_f64();
        self.focus.update(hub, cam, &measure, self.pulled, t)?;
        self.white.update(hub, cam, &measure, t)?;

        if self.counted.0.elapsed() >= Duration::from_secs(1) {
            let fps = self.counted.1 as f32 / self.counted.0.elapsed().as_secs_f32();
            self.counted = (Instant::now(), 0);
            let off_target = (seq > 0).then_some(level - exposure::TARGET - prefs.brightness);
            hub.update(|s| {
                s.fps = fps;
                s.off_target = off_target.map(|l| (l * 10.0).round() / 10.0);
            });
            publish_settings(hub, cam);
        }
        Ok(())
    }

    /// True when the camera was closed to open again at a new picture size. Canon's commands
    /// are dropped here, so they can't pile up and reach a Canon picked later.
    fn change_controls(&mut self) -> bool {
        let mut asked: Vec<(u32, Option<i64>, bool)> = Vec::new();
        while let Ok(cmd) = self.commands.try_recv() {
            self.window_alone = self.window_alone.map(|_| Instant::now());
            match cmd {
                Command::Control(id, value, auto) => {
                    // A dragged slider sends dozens, and only the last one matters.
                    asked.retain(|a| a.0 != id);
                    asked.push((id, value, auto));
                }
                Command::ResetControls => {
                    let all = self.other.as_mut().map(|o| o.controls());
                    let back: Vec<_> = all.iter().flatten().filter_map(as_started).collect();
                    // One the camera won't take right now is sent again at each later open.
                    self.unsaved.clear();
                    selection::save_controls(&self.chosen, &back);
                    asked = back.iter().map(|b| (b.0, Some(b.1), b.2)).collect();
                }
                _ => {}
            }
        }
        let Some(other) = self.other.as_mut() else {
            return false;
        };
        if asked.is_empty() {
            if self.changed.is_some_and(|t| t.elapsed() >= CONTROLS_SETTLE) {
                let controls = other.controls();
                self.hub.update(|s| s.controls = controls);
                self.save_changed();
            }
            return false;
        }
        // Turning Automatic off keeps what the camera had settled on, which the window can't know.
        let manual = asked.iter().any(|a| a.1.is_none() && !a.2);
        let settled = if manual { other.controls() } else { Vec::new() };
        for (id, value, auto) in asked {
            let now = || settled.iter().find(|c| c.id == id).map(|c| c.value);
            let value = value.or_else(now).unwrap_or_default();
            if let Err(e) = other.set(id, value, auto) {
                log(&format!("the camera kept its setting: {e}"));
                continue;
            }
            self.unsaved.retain(|u| u.0 != id);
            self.unsaved.push((id, value, auto));
        }
        self.changed = Some(Instant::now());
        if self.unsaved.iter().any(|u| u.0 == capture::PICTURE_SIZE) {
            self.save_changed();
            if let Some(other) = self.other.take() {
                other.close().ok();
            }
            self.hub.update(|s| s.live = false);
            return true;
        }
        false
    }

    fn save_changed(&mut self) {
        self.changed = None;
        let changed = std::mem::take(&mut self.unsaved);
        if !changed.is_empty() {
            selection::save_controls(&self.chosen, &changed);
        }
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "runs on the camera thread, where waiting for the body is fine"
    )]
    fn pass_other(&mut self) {
        let hub = self.hub;
        if self.change_controls() {
            return;
        }
        let Some(src) = self.other.as_mut() else {
            return;
        };
        let starting = !std::mem::replace(&mut self.started, true);
        let frame =
            if starting { src.start() } else { Ok(()) }.and_then(|()| src.frame(&mut self.jpeg));
        let quiet = match frame {
            Ok(None) => *self.quiet.get_or_insert_with(Instant::now),
            _ => Instant::now(),
        };
        // The others time their own frames, but a body can answer busy for good.
        let stuck = matches!(self.chosen, capture::Choice::Ptp { .. }) && quiet.elapsed() > STALL;
        let frame = if stuck {
            Err(capture::Error::Unsupported(format!(
                "The {} answers but sends no picture. Close any menu open on it, or turn it off and on.",
                src.model()
            )))
        } else {
            frame
        };
        let first = matches!(frame, Ok(Some(_))) && !lock(&hub.status).live;
        match frame {
            Ok(Some(format)) => {
                (self.quiet, self.signed_in, self.broke) = (None, true, false);
                if first {
                    // Before the picture goes on, since one that can't be read gives a new reason.
                    hub.update(|s| s.problem = None);
                }
                self.pulled += 1;
                hub.post(&mut self.jpeg, self.pulled, format);
                self.counted.1 += 1;
            }
            Ok(None) => thread::sleep(Duration::from_millis(5)),
            Err(e) => {
                self.stopped(&e);
                return;
            }
        }
        // Some bodies only take settings once live view has handed them over, and a webcam can
        // have been opened again in another size on the way to its first picture.
        let again = match self.chosen {
            capture::Choice::Ptp { .. } => starting,
            capture::Choice::Video { .. } => first,
            capture::Choice::Network(_) => false,
        };
        if again {
            // One changed a moment ago isn't in the file yet.
            self.save_changed();
        }
        if again && let Some(other) = self.other.as_mut() {
            send_saved(other.as_mut(), &selection::controls(&self.chosen));
        }
        if starting || first {
            let model = self.other.as_ref().map(|o| o.model().to_owned());
            // Read again with the first picture, since the size that works can be a smaller one.
            let controls = self.other.as_mut().map(|o| o.controls());
            hub.update(|s| {
                s.controls = controls.unwrap_or_default();
                if first {
                    (s.live, s.camera) = (true, model);
                }
            });
        }
        if self.counted.0.elapsed() >= Duration::from_secs(1) {
            let fps = self.counted.1 as f32 / self.counted.0.elapsed().as_secs_f32();
            self.counted = (Instant::now(), 0);
            hub.update(|s| s.fps = fps);
        }
    }

    fn stopped(&mut self, e: &capture::Error) {
        self.save_changed();
        // Leaves the body out of live view and remote control, which a plain drop doesn't.
        if let Some(src) = self.other.take() {
            src.close().ok();
        }
        self.broke = true;
        let refused = matches!(e, capture::Error::Login(_));
        self.login_refused = refused && !std::mem::take(&mut self.signed_in);
        let again = refused && !self.login_refused;
        self.hub.update(|s| {
            s.camera = None;
            (s.live, s.refused) = (false, self.login_refused);
            s.fps = 0.0;
            s.controls.clear();
            s.problem =
                Some(sentence(e).filter(|_| !again).unwrap_or_else(|| {
                    "The camera stopped sending pictures. Trying again.".into()
                }));
        });
        log(&format!("the camera stopped: {e}"));
        if !self.login_refused {
            wait_for_camera(self.commands, REOPEN, capture::changes());
        }
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "runs on the camera thread, where waiting for the body is fine"
    )]
    fn settle(&mut self, result: Result<(), canon::Error>, stalled: bool) {
        // Any error with the camera missing from WPD's list is a disconnect, not a reason to rest.
        let gone = match &result {
            Err(canon::Error::Disconnected) => true,
            Err(_) => !self.camera.as_ref().is_some_and(Camera::present),
            Ok(()) => false,
        };
        if gone {
            self.failing_since = None;
            self.lose_camera();
            return;
        }
        if let Err(e) = &result {
            if self.failing_since.is_none() {
                log(&format!("camera error: {e}"));
            }
            self.failing_since.get_or_insert_with(Instant::now);
        } else if self.failing_since.take().is_some() {
            self.hub.update(|s| s.problem = None);
        }
        let failing = self.failing_since.is_some_and(|t| t.elapsed() >= FAILING);
        if stalled || failing {
            if let Some(cam) = self.camera.take() {
                self.close(cam).ok();
            }
            self.rest_until = Some(Instant::now() + if stalled { REST } else { ERROR_REST });
            self.failing_since = None;
            let why = match &result {
                _ if stalled => "The camera stopped sending live view, probably from heat. Trying again in a minute.".to_owned(),
                Err(e) => {
                    let why = plain(e);
                    let why = why.strip_suffix(" Trying again.").unwrap_or(&why);
                    format!("{why} Trying again in 20 seconds.")
                }
                Ok(()) => "The camera keeps failing. Trying again in 20 seconds.".to_owned(),
            };
            self.hub.update(|s| {
                s.problem = Some(why);
                s.live = false;
                s.fps = 0.0;
                s.resting = true;
            });
            return;
        }

        if let Err(e) = result {
            if self
                .failing_since
                .is_some_and(|t| t.elapsed() >= SHOW_AFTER)
            {
                self.hub.update(|s| s.problem = Some(plain(&e)));
            }
            thread::sleep(Duration::from_millis(250));
        }
    }
}

impl SteadyState {
    #[expect(
        clippy::float_cmp,
        reason = "any change to the brightness setting at all starts metering again"
    )]
    fn update(
        &mut self,
        hub: &Hub,
        cam: &mut Camera,
        measure: &Measure,
    ) -> Result<(u64, f32, exposure::Prefs, bool), canon::Error> {
        let prefs = *lock(&hub.exposure);
        let t = self.started.elapsed().as_secs_f64();
        let active = prefs.steady && cam.mode() == Some(MODE_M);
        if active != self.on || prefs.brightness != self.brightness {
            (self.on, self.brightness) = (active, prefs.brightness);
            self.steady.remeter(t);
            self.seen = measure.frame;
        }
        let (seq, level) = (measure.frame, measure.level);
        let mut changed = false;
        if active
            && seq != self.seen
            && let (Some(iso), Some(shutter)) = (cam.get(Prop::Iso), cam.get(Prop::Shutter))
        {
            self.seen = seq;
            let settings = exposure::Settings {
                iso,
                shutter,
                isos: cam.allowed(Prop::Iso),
                shutters: cam.allowed(Prop::Shutter),
            };
            if let Some(c) =
                self.steady
                    .update(t, level, &settings, exposure::TARGET + prefs.brightness)
            {
                log(&format!(
                    "steady exposure: level {level:.2}, target {:.2}, setting ISO {} and {}",
                    exposure::TARGET + prefs.brightness,
                    canon::values::iso_label(c.iso),
                    canon::values::shutter_label(c.shutter)
                ));
                let set = cam
                    .set(Prop::Shutter, c.shutter)
                    .and_then(|()| cam.set(Prop::Iso, c.iso));
                if let Err(e) = set {
                    // Or the next reading looks as if live view didn't react to the change.
                    self.steady.remeter(t);
                    return Err(e);
                }
                publish_settings(hub, cam);
                changed = true;
            }
        }
        Ok((seq, level, prefs, changed))
    }
}

/// Frames to let live view exposure and face detection settle after the mirror flips up.
const STARTUP_SETTLE: u64 = 15;
/// Frames to wait after steady exposure changes ISO or shutter before comparing sharpness.
const EXPOSURE_SETTLE: u64 = 8;

/// What a search is for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Why {
    /// Always Focus, whose small moves add up to a drift that isn't worth remembering.
    #[default]
    Hold,
    /// Someone pressed Autofocus.
    Press,
    /// The lens was just put back, so whoever sits down next is who it's for.
    Restore,
}

#[derive(Default)]
struct FocusState {
    search: Option<Search>,
    watch: Watch,
    seen: u64,
    manual: bool,
    lens: Option<(Lens, u64)>,
    nudging: bool,
    why: Why,
    /// Set when a search gave up with `NoFace`, so the next face focuses instead of becoming a
    /// blurry `Watch` baseline.
    pending: Option<(&'static [i8], u32)>,
    /// How many searches in a row lost the face. Without a limit, someone who only glances at the
    /// camera would set one off each time.
    faceless: u32,
}

/// Where the lens is, in small steps nearer than its far end.
type Lens = f32;

const SWEEP: u32 = 25;
/// The whole travel in small steps, since the sweep from the near end takes `SWEEP` big ones.
const TRAVEL: Lens = SWEEP as f32 * 19.0;
/// Each `DriveLens` size, how far it moves the T3's kit lens in small steps (measured by
/// focusing the same face from the far end), and the wait after it, since a step sent while the
/// lens still moves can be lost. The body never says when the lens hits an end.
const SIZES: [(i8, f32, Duration); 3] = [
    (3, 19.0, Duration::from_millis(250)),
    (2, 2.1, Duration::from_millis(120)),
    (1, 1.0, Duration::from_millis(100)),
];

fn lens_step(step: i8) -> Option<(f32, Duration)> {
    SIZES
        .iter()
        .find(|s| s.0 == step.saturating_abs())
        .map(|s| (s.1, s.2))
}

/// Positive steps go farther, and a step past the far end goes nowhere.
fn record(lens: &mut Lens, step: i8) {
    if let Some((unit, _)) = lens_step(step) {
        *lens = f32::from(step.signum())
            .mul_add(-unit, *lens)
            .clamp(0.0, TRAVEL);
    }
}

/// The steps that take the lens from its far end to `at`, biggest first, as size and count.
fn steps_to(at: Lens) -> [(i8, u32); 3] {
    let mut left = if at.is_finite() {
        at.clamp(0.0, TRAVEL)
    } else {
        0.0
    };
    SIZES.map(|(size, unit, _)| {
        let n = if size == 1 {
            left.round()
        } else {
            (left / unit).floor()
        };
        left -= n * unit;
        (size, n as u32)
    })
}

fn lens_path() -> Option<std::path::PathBuf> {
    if cfg!(test) {
        return Some(std::env::temp_dir().join("viewfinder-focus-test.txt"));
    }
    crate::store::path("focus.txt")
}

fn load_lens() -> Option<Lens> {
    let text = std::fs::read_to_string(lens_path()?).ok()?;
    let mut words = text.split_whitespace();
    let at: Lens = words.next()?.parse().ok()?;
    (words.next().is_none() && at.is_finite()).then(|| at.clamp(0.0, TRAVEL))
}

fn save_lens(lens: Option<Lens>) {
    let Some(path) = lens_path() else { return };
    match lens {
        Some(at) => drop(crate::store::write_at(&path, format!("{at:.1}\n"))),
        None => drop(std::fs::remove_file(path)),
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "runs on the camera thread, where waiting for the mirror and lens is fine"
)]
fn wait_live_view(hub: &Hub, cam: &mut Camera) -> Result<(), canon::Error> {
    let mut scratch = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && !hub.quit.load(Ordering::Relaxed) {
        match cam.frame(&mut scratch) {
            Ok(Frame::Jpeg) => return Ok(()),
            Ok(Frame::NotReady) => thread::sleep(Duration::from_millis(30)),
            Err(e @ canon::Error::Disconnected) => return Err(e),
            Err(_) => thread::sleep(Duration::from_millis(50)),
        }
    }
    Ok(())
}

#[expect(
    clippy::disallowed_methods,
    reason = "runs on the camera thread, where waiting for the lens is fine"
)]
fn drive_settled(cam: &mut Camera, step: i8) -> Result<(), canon::Error> {
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        match cam.drive_lens(step) {
            Ok(()) => {
                thread::sleep(lens_step(step).map_or(Duration::ZERO, |s| s.1));
                return Ok(());
            }
            Err(canon::Error::Ptp {
                code: 0x2019 | 0xA102,
                ..
            }) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return Err(e),
        }
    }
}

impl FocusState {
    fn drive(&mut self, cam: &mut Camera, step: i8) -> Result<(), canon::Error> {
        cam.drive_lens(step)?;
        if let Some((lens, _)) = self.lens.as_mut() {
            record(lens, step);
        }
        Ok(())
    }

    fn lost(&self, prefs: &exposure::Prefs, cam: &Camera) -> bool {
        prefs.remember_focus
            // Its own autofocus left the lens somewhere this never saw.
            && !(prefs.autofocus && prefs.camera_af)
            && cam.get(Prop::FocusMode) != Some(FOCUS_MF)
            && self
                .lens
                .is_none_or(|(_, since)| since != canon::arrivals())
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "runs on the camera thread, where waiting for the lens is fine"
    )]
    fn restore(
        &mut self,
        hub: &Hub,
        cam: &mut Camera,
        wait_until: u64,
    ) -> Result<(), canon::Error> {
        // Quitting waits only a few seconds, and the camera still has to be handed back.
        let quit = || hub.quit.load(Ordering::Relaxed);
        let saved = load_lens().filter(|&at| at > 0.0);
        log(&format!(
            "remember focus: putting the lens back at {saved:?}"
        ));
        // Live view needs a moment for the mirror to flip up before DriveLens stops answering busy.
        wait_live_view(hub, cam)?;
        let mut sweep_err = false;
        for _ in 0..SWEEP {
            if quit() {
                return Ok(());
            }
            if let Err(e) = cam.drive_lens(3) {
                if e == canon::Error::Disconnected {
                    return Err(e);
                }
                if !sweep_err {
                    log(&format!("remember focus: sweep step skipped ({e})"));
                    sweep_err = true;
                }
            }
            thread::sleep(lens_step(3).map_or(Duration::ZERO, |s| s.1));
        }
        let mut lens = 0.0;
        let back = steps_to(saved.unwrap_or_default());
        for size in back
            .iter()
            .flat_map(|&(size, n)| std::iter::repeat_n(size, n as usize))
        {
            if quit() {
                return Ok(());
            }
            match drive_settled(cam, -size) {
                Ok(()) => record(&mut lens, -size),
                Err(e @ canon::Error::Disconnected) => return Err(e),
                // A body that won't drive its lens still has a picture to give.
                Err(e) => {
                    log(&format!("remember focus: stopped on the way back ({e})"));
                    break;
                }
            }
        }
        self.lens = Some((lens, canon::arrivals()));
        // The lens doesn't step the same way twice, so the face finishes the job.
        if lock(&hub.exposure).autofocus {
            let kind = if saved.is_some() {
                focus::NUDGE
            } else {
                focus::SEARCH
            };
            self.start(hub, kind, wait_until, Why::Restore);
        }
        Ok(())
    }

    fn keep(&self) {
        if let Some((lens, _)) = self.lens {
            save_lens(Some(lens));
        }
    }

    fn forget(&mut self) {
        self.lens = None;
        save_lens(None);
    }

    fn exposure_changed(&mut self, pulled: u64) {
        if let Some(search) = self.search.as_mut() {
            search.pause(pulled, EXPOSURE_SETTLE);
        }
    }

    fn start(&mut self, hub: &Hub, kind: (&'static [i8], u32), wait_until: u64, why: Why) {
        self.search = Some(Search::new(kind).after(wait_until));
        self.nudging = kind == focus::NUDGE;
        self.why = why;
        hub.want_sharpness.store(true, Ordering::Relaxed);
        hub.update(|s| s.focus = focus::Report::Searching);
    }

    fn stop(&mut self, hub: &Hub, t: f64) {
        self.watch.rebase(t);
        if self.search.take().is_some() {
            hub.update(|s| s.focus = focus::Report::Idle);
        }
    }

    fn update(
        &mut self,
        hub: &Hub,
        cam: &mut Camera,
        measure: &Measure,
        pulled: u64,
        t: f64,
    ) -> Result<(), canon::Error> {
        let manual = cam.get(Prop::FocusMode) == Some(FOCUS_MF);
        if manual != self.manual {
            self.manual = manual;
            self.stop(hub, t);
        }
        let prefs = *lock(&hub.exposure);
        let holding = prefs.autofocus && prefs.hold_focus && !prefs.camera_af && !manual;
        if !prefs.autofocus || prefs.camera_af {
            self.pending = None;
        }
        let waiting_face = !manual && self.waits(holding);
        hub.want_sharpness.store(
            holding || self.search.is_some() || waiting_face,
            Ordering::Relaxed,
        );
        if manual || measure.frame == self.seen {
            return Ok(());
        }
        self.seen = measure.frame;
        let Some(search) = self.search.as_mut() else {
            if waiting_face
                && measure.sharpness.is_some()
                && let Some(kind) = self.pending.take()
            {
                self.start(hub, kind, pulled, self.why);
            } else if holding
                && self
                    .watch
                    .update(t, measure.sharpness.zip(measure.face_width))
            {
                log(
                    "always focus: the face blurred or moved nearer or farther, so nudging the lens",
                );
                self.start(hub, focus::NUDGE, pulled, Why::Hold);
            }
            return Ok(());
        };
        let step = search.update(measure.frame, measure.sharpness, pulled);
        let done = search.done().then(|| search.report());
        let capped = search.capped();
        if let Some(step) = step
            && let Err(e) = self.drive(cam, step)
        {
            self.stop(hub, t);
            return Err(e);
        }
        if let Some(report) = done {
            log(&format!("focus: {report:?}"));
            let why = self.why;
            let escalate = self.nudging && (report == focus::Report::Flat || capped);
            self.end(report, t, escalate);
            // Medium and fine steps can't reach a face that's far out of focus, so try the whole
            // range.
            if escalate {
                self.start(hub, focus::SEARCH, pulled, why);
            } else {
                hub.update(|s| s.focus = report);
            }
        }
        Ok(())
    }

    /// Whether the next face to show up sets off the search that found none.
    fn waits(&self, holding: bool) -> bool {
        self.pending.is_some() && (holding || self.why == Why::Restore)
    }

    fn end(&mut self, report: focus::Report, t: f64, escalating: bool) {
        if !escalating {
            if report == focus::Report::Focused && self.why != Why::Hold {
                self.keep();
            }
            self.faceless = if report == focus::Report::NoFace {
                self.faceless + 1
            } else {
                0
            };
            if (1..FACELESS).contains(&self.faceless) {
                self.pending = Some(if self.nudging {
                    focus::NUDGE
                } else {
                    focus::SEARCH
                });
            } else {
                self.pending = None;
                self.why = Why::Hold;
            }
        }
        self.search = None;
        self.watch.rebase(t);
    }
}

#[derive(Default)]
struct WhiteState {
    steady: white::Steady,
    on: bool,
    seen: u64,
    told: f64,
    left: Option<white::Cast>,
}

impl WhiteState {
    fn update(
        &mut self,
        hub: &Hub,
        cam: &mut Camera,
        measure: &Measure,
        t: f64,
    ) -> Result<(), canon::Error> {
        let prefs = *lock(&hub.exposure);
        let active = prefs.white && cam.mode().is_some_and(canon::values::is_creative_mode);
        hub.want_cast.store(active, Ordering::Relaxed);
        // While it measures again the last correction stays, rather than flashing off.
        let left = self.steady.residual().or(self.left).filter(|_| active);
        if left != self.left {
            self.left = left;
            *lock(&hub.post_white) = left;
            if let Some(c) = left {
                log(&format!(
                    "steady white balance: taking out what the camera left, warm {:.2} and tint {:.2}",
                    c.warm, c.tint
                ));
            }
        }
        if active != self.on {
            self.on = active;
            self.steady.remeter(t);
            if active
                && let Some((wb, kelvin)) = last_white()
                && cam.get(Prop::WhiteBalance) != Some(wb)
                && cam.allowed(Prop::WhiteBalance).contains(&wb)
            {
                cam.hold_white_balance(wb, kelvin)?;
                publish_settings(hub, cam);
            }
            if !active {
                cam.restore_white_balance()?;
                hub.update(|s| (s.white_held, s.light, s.white_unseen) = (None, None, false));
                publish_settings(hub, cam);
            }
        }
        if !active || measure.frame == self.seen {
            return Ok(());
        }
        self.seen = measure.frame;
        let Some(wb) = cam.get(Prop::WhiteBalance) else {
            return Ok(());
        };
        let settings = white::Settings {
            wb,
            kelvin: cam.get(Prop::ColorTemp),
            wbs: cam.allowed(Prop::WhiteBalance),
            kelvins: cam.allowed(Prop::ColorTemp),
        };
        if let Some(c) = self.steady.update(t, measure.cast, &settings) {
            log(&format!(
                "steady white balance: light {:?} K, tint {:?}, setting {} {:?}",
                self.steady.light().map(f32::round),
                self.steady.tint().map(|v| (v * 100.0).round() / 100.0),
                canon::values::white_balance_label(c.wb),
                c.kelvin
            ));
            cam.hold_white_balance(c.wb, c.kelvin)?;
            save_white(c.wb, c.kelvin);
            publish_settings(hub, cam);
        }
        if t - self.told >= 1.0 {
            self.told = t;
            let held = white::held(cam.get(Prop::WhiteBalance), cam.get(Prop::ColorTemp));
            let light = self
                .steady
                .light()
                .map(|k| ((k / 50.0).round() * 50.0) as u32);
            let unseen = self.steady.unseen();
            hub.update(|s| (s.white_held, s.light, s.white_unseen) = (held, light, unseen));
        }
        Ok(())
    }
}

fn last_white() -> Option<(u32, Option<u32>)> {
    let text = crate::store::read("white-setting.txt")?;
    let mut v = text.split_whitespace().map(|n| n.parse::<u32>().ok());
    let wb = v.next()??;
    Some((wb, v.next().flatten().filter(|&k| k > 0)))
}

fn save_white(wb: u32, kelvin: Option<u32>) {
    crate::store::write(
        "white-setting.txt",
        &format!("{wb} {}\n", kelvin.unwrap_or(0)),
    );
}

#[expect(
    clippy::disallowed_methods,
    reason = "runs on the camera thread, where waiting for the body is fine"
)]
fn wait_for_camera(commands: &Receiver<Command>, wait: Duration, seen: u64) {
    let until = Instant::now() + wait;
    while Instant::now() < until {
        if canon::arrived() || capture::changes() != seen {
            // WPD lists the camera a moment before its PTP session will open.
            thread::sleep(ARRIVAL_SETTLE);
            return;
        }
        match commands.recv_timeout(Duration::from_millis(250)) {
            Ok(Command::Retry) => return,
            Ok(_) | Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => thread::sleep(Duration::from_millis(250)),
        }
    }
}

/// The id of the body `choice` means, or `None` for a camera that isn't a Canon.
fn canon_id(choice: &capture::Choice) -> Option<Result<String, canon::Error>> {
    let capture::Choice::Ptp {
        vendor: capture::Vendor::Canon,
        model,
    } = choice
    else {
        return None;
    };
    Some(if model.is_empty() {
        Camera::first()
    } else {
        capture::ptp_id(choice).ok_or(canon::Error::NotFound)
    })
}

fn send_saved(camera: &mut dyn capture::Source, saved: &[(u32, i64, bool)]) {
    for &(id, value, auto) in saved {
        if let Err(e) = camera.set(id, value, auto) {
            log(&format!("a saved camera setting didn't take: {e}"));
        }
    }
}

/// What puts a control back, or `None` if it's there already or the camera doesn't say.
fn as_started(c: &capture::Control) -> Option<(u32, i64, bool)> {
    let (value, auto) = match c.auto {
        Some(_) => (c.value, true),
        None => (c.default?, false),
    };
    (value != c.value || auto != c.auto.unwrap_or(false)).then_some((c.id, value, auto))
}

fn resume_asked(commands: &Receiver<Command>, wait: Duration) -> bool {
    let mut resume = match commands.recv_timeout(wait) {
        Ok(cmd) => matches!(cmd, Command::Retry),
        Err(RecvTimeoutError::Timeout) => false,
        Err(RecvTimeoutError::Disconnected) => {
            drain(commands, wait);
            return false;
        }
    };
    while let Ok(cmd) = commands.try_recv() {
        resume |= matches!(cmd, Command::Retry);
    }
    resume
}

#[expect(
    clippy::disallowed_methods,
    reason = "runs on the camera thread, where waiting for the body is fine"
)]
fn drain(commands: &Receiver<Command>, wait: Duration) {
    match commands.recv_timeout(wait) {
        Ok(_) | Err(RecvTimeoutError::Timeout) => while commands.try_recv().is_ok() {},
        Err(RecvTimeoutError::Disconnected) => thread::sleep(wait),
    }
}

const SHOWN: [Prop; 8] = [
    Prop::Iso,
    Prop::Shutter,
    Prop::Aperture,
    Prop::ExposureComp,
    Prop::WhiteBalance,
    Prop::ColorTemp,
    Prop::PictureStyle,
    Prop::AfMethod,
];

fn publish_settings(hub: &Hub, cam: &Camera) {
    let settings = SHOWN
        .iter()
        .map(|&p| Setting {
            prop: Some(p),
            value: cam.get(p),
            allowed: cam.allowed(p).to_vec(),
        })
        .collect();
    hub.update(|s| {
        s.settings = settings;
        s.battery = cam.battery();
        s.mode = cam.mode();
        s.focus_mode = cam.get(Prop::FocusMode);
    });
}

fn pipeline_loop(hub: &Arc<Hub>) {
    let vfx = crate::setup::vfx_dir();
    hub.update(|s| s.vsr_available = vfx.is_some());
    let mut pipeline = PipelineThread::new(hub, vfx);
    loop {
        pipeline.step();
    }
}

/// What Hidden sends, with the size and picture it was made for.
struct Card {
    format: Format,
    cover: Option<Arc<Cover>>,
    frame: Vec<u8>,
}

struct PipelineThread<'a> {
    hub: &'a Arc<Hub>,
    pipeline: Pipeline,
    /// Decodes the frames that come while the picture is frozen.
    behind: Option<Pipeline>,
    /// Whose frames these are.
    chosen: capture::Choice,
    /// When the newest camera frame was decoded.
    decoded: Option<Instant>,
    newest: u64,
    jpeg: Vec<u8>,
    format: capture::Format,
    shared: Option<Shared>,
    last_open: Option<Instant>,
    open_failed: bool,
    out: Output,
    pacer: Pacer,
    tally: Tally,
    seq: u64,
    pacing: bool,
    watching: bool,
    last_watched: Instant,
    builds: u32,
    trim_at: Option<Instant>,
    greys: white::Greys,
    faces: face::Finder,
    steer: Option<(Instant, autoframe::Steer)>,
    skin: white::Skin,
    room: Option<white::Cast>,
    shown: Option<white::Cast>,
    shown_saved: Instant,
    card: Option<Card>,
    /// When an app was last seen reading, or to have stopped.
    last_app: Option<Instant>,
}

/// Reads a decoded frame for focus, exposure, and white balance, and returns the skin's cast.
fn measure(
    hub: &Hub,
    pipeline: &Pipeline,
    faces: &mut face::Finder,
    greys: &mut white::Greys,
    look: Look,
    frame: u64,
) -> Option<white::Cast> {
    let (pixels, width) = pipeline.frame();
    let want_cast = hub.want_cast.load(Ordering::Relaxed);
    let want_sharpness = hub.want_sharpness.load(Ordering::Relaxed);
    if want_cast || want_sharpness || look.auto_frame || look.fix_pixels {
        faces.look(pixels, width);
    }
    let face = faces.face().filter(|_| want_sharpness);
    let measure = Measure {
        frame,
        level: exposure::brightness(pixels, width),
        sharpness: focus::sharpness(pixels, width, face),
        face_width: faces
            .face_now()
            .filter(|_| want_sharpness)
            .map(|f| f.w as f32),
        // The room's greys alone, so a face moving around can't look like the light changing.
        cast: if want_cast {
            greys.cast(pixels, width)
        } else {
            None
        },
    };
    *lock(&hub.measure) = measure;
    // In mixed light the face is what has to look right, so its skin goes before the room.
    faces
        .face_now()
        .filter(|_| want_cast)
        .and_then(|f| greys.skin(pixels, width, f))
}

impl<'a> PipelineThread<'a> {
    fn new(hub: &'a Arc<Hub>, vfx: Option<std::path::PathBuf>) -> Self {
        Self {
            hub,
            pipeline: Pipeline::with_gpu(vfx),
            behind: None,
            chosen: capture::Choice::default(),
            decoded: None,
            newest: 0,
            jpeg: Vec::new(),
            format: capture::Format::Jpeg,
            shared: None,
            last_open: None,
            open_failed: false,
            out: Output::default(),
            pacer: Pacer::default(),
            tally: Tally::new(),
            seq: 0,
            pacing: false,
            watching: false,
            last_watched: Instant::now(),
            builds: 0,
            trim_at: None,
            greys: white::Greys::default(),
            faces: face::Finder::default(),
            steer: None,
            skin: white::Skin::new(white::load_shown()),
            room: None,
            shown: white::load_shown(),
            shown_saved: Instant::now(),
            card: None,
            last_app: None,
        }
    }

    fn step(&mut self) {
        self.open_shared();
        let wanted = self
            .shared
            .as_ref()
            .and_then(|s| s.wanted(CONSUMER_IDLE_MS));
        self.follow_apps(wanted.is_some());
        if lock(&self.hub.status).consumer != wanted {
            self.hub.update(|s| s.consumer = wanted);
        }
        let mut look = *lock(&self.hub.look);
        let chosen = lock(&self.hub.chosen).clone();
        look.fix_pixels = *look.repair(matches!(chosen, capture::Choice::Ptp { .. }));
        if chosen != self.chosen {
            self.chosen = chosen;
            self.pipeline.new_camera();
        }
        let look = self.auto_frame(look);
        let live = lock(&self.hub.status).live;
        self.manage_gpu(wanted, look);
        let held = self.hub.hold(self.newest);
        if !held {
            self.behind = None;
        }
        if !self.hub.pictured() {
            self.hub.want_photo.store(false, Ordering::Relaxed);
        }
        if self.hub.hidden() {
            self.hide(wanted);
            return;
        }
        if held {
            self.freeze(look, wanted);
            return;
        }
        // Until Frozen has a picture to hold, apps get none, or they'd get live video.
        let wanted = wanted.filter(|_| !self.hub.frozen());
        let active = wanted.is_some();
        // A camera that stops for its own autofocus comes back within this. One that hangs doesn't,
        // and repeating its last picture for longer would hide that.
        let current = self.hub.is_current(self.newest);
        let recent = self.decoded.is_some_and(|t| t.elapsed() < STALL);
        let pace = active && look.smooth && current && recent;
        if pace != self.pacing {
            self.pacing = pace;
            self.pipeline.forget();
            self.pacer = Pacer::default();
            self.tally = Tally::new();
            self.hub.update(|s| s.smoothing = pace);
        }

        // Condvar waits wake on the 15.6 ms system tick, which made 4 in 10 frames miss the
        // DLL's read, so the last stretch is slept on the high-resolution timer instead.
        let until = if self.pacing {
            self.pacer
                .until_tick(self.shared.as_ref(), self.out.frame_ms)
        } else if active && (live || current && recent) {
            HIDDEN_EVERY
        } else {
            Duration::from_millis(200)
        };
        let close = self.pacing && until <= COARSE_WAKE;
        let wait = if close {
            Duration::ZERO
        } else if self.pacing {
            until.saturating_sub(COARSE_WAKE)
        } else {
            until
        };
        if let Some(frame) = take_mail(self.hub, wait, &mut self.jpeg, &mut self.format) {
            if !self.decode(look, wanted, frame) {
                return;
            }
        } else if active && !self.pacing && current && (recent || live && self.slow()) {
            self.repeat(wanted);
        }
        if close {
            self.serve(wanted);
        }
    }

    /// Tells a new call from an app that stopped reading for a moment. That's counted from the
    /// step that sees it stop, as a laptop that sleeps through a call wakes up in the same one.
    fn follow_apps(&mut self, active: bool) {
        let was = self.hub.consumer_active.swap(active, Ordering::Relaxed);
        if active && !was && self.last_app.is_none_or(|t| t.elapsed() >= LINGER) {
            self.hub.new_call();
        }
        if active || was {
            self.last_app = Some(Instant::now());
        }
        let in_call = self.last_app.is_some_and(|t| t.elapsed() < LINGER);
        self.hub.in_call.store(in_call, Ordering::Relaxed);
    }

    fn auto_frame(&mut self, mut look: Look) -> Look {
        if !look.auto_frame {
            self.steer = None;
            return look;
        }
        look.zoom = look.zoom.max(autoframe::MIN_ZOOM);
        let (pixels, width) = self.pipeline.frame();
        let size = (
            width,
            pixels.len().checked_div(width * 3).unwrap_or_default(),
        );
        let own = (look.pan, look.framing);
        let (then, steer) = self
            .steer
            .unwrap_or_else(|| (Instant::now(), autoframe::Steer::new(own)));
        let crop = crop_size(size, look);
        let dt = then.elapsed().as_secs_f32();
        let steer = steer.next(self.faces.face(), size, crop, own, dt);
        self.steer = Some((Instant::now(), steer));
        (look.pan, look.framing) = steer.at();
        look
    }

    fn stop_pacing(&mut self) {
        if self.pacing {
            self.pacing = false;
            self.hub.update(|s| s.smoothing = false);
        }
    }

    /// Sends the last picture again, often enough that apps never think the camera stopped.
    fn freeze(&mut self, look: Look, wanted: Option<Format>) {
        self.stop_pacing();
        if let Some(frame) = take_mail(self.hub, HIDDEN_EVERY, &mut self.jpeg, &mut self.format) {
            // Focus and exposure finish out of sight, or they'd hunt once the picture is live.
            let behind = self.behind.get_or_insert_with(Pipeline::default);
            if behind.decode_frame(&self.jpeg, self.format, look).is_ok() {
                measure(
                    self.hub,
                    behind,
                    &mut self.faces,
                    &mut self.greys,
                    look,
                    frame,
                );
                self.out.show_original(self.hub, behind);
            }
        }
        // Drawing for nobody would build the GPU passes again each time `manage_gpu` frees them.
        if self.hub.watched() {
            self.repeat(wanted);
        }
        self.photo(wanted);
    }

    /// A snapshot camera can take seconds over each picture, and says itself when it's gone.
    fn slow(&self) -> bool {
        matches!(*lock(&self.hub.chosen), capture::Choice::Network(_))
    }

    /// Apps show a grey card once a feed goes quiet.
    fn repeat(&mut self, wanted: Option<Format>) {
        if self.pipeline.frame().0.is_empty() {
            return;
        }
        self.out.emit(
            self.hub,
            &mut self.pipeline,
            self.shared.as_ref(),
            wanted,
            Instant::now(),
        );
    }

    /// Saves what apps get, or full HD when no app is asking for a size.
    fn photo(&mut self, wanted: Option<Format>) {
        if !self.hub.want_photo.swap(false, Ordering::Relaxed) {
            return;
        }
        let f = wanted.unwrap_or(Format {
            width: 1920,
            height: 1080,
            fourcc: shared::NV12,
        });
        let mut frame = vec![0; f.bytes()];
        if let Err(e) = self.pipeline.render(f, &mut frame) {
            self.hub.update(|s| s.photo = Some(Err(e)));
            return;
        }
        // PNG takes longer than a frame lasts.
        let hub = Arc::clone(self.hub);
        let spawned = thread::Builder::new().name("photo".into()).spawn(move || {
            crate::mta();
            let saved = crate::photo::save(f, &frame);
            hub.update(|s| s.photo = Some(saved));
        });
        if let Err(e) = spawned {
            self.hub.update(|s| s.photo = Some(Err(e.to_string())));
        }
    }

    fn hide(&mut self, wanted: Option<Format>) {
        self.stop_pacing();
        // The last picture isn't sent again when the camera is shown, only a new one.
        self.decoded = None;
        take_mail(self.hub, HIDDEN_EVERY, &mut self.jpeg, &mut self.format);
        let (Some(shared), Some(f)) = (self.shared.as_ref(), wanted) else {
            return;
        };
        let cover = lock(&self.hub.cover).clone();
        let same = |c: &Card| {
            c.format == f && c.cover.as_ref().map(Arc::as_ptr) == cover.as_ref().map(Arc::as_ptr)
        };
        if !self.card.as_ref().is_some_and(same) {
            let own = cover.as_ref().map(|c| c.frame(f));
            if let Some(Err(e)) = &own {
                log(&format!("can't show the hidden picture: {e}"));
            }
            let frame = own
                .and_then(Result::ok)
                .unwrap_or_else(|| crate::ui::hidden_card(f));
            self.card = Some(Card {
                format: f,
                cover,
                frame,
            });
        }
        if let Some(card) = &self.card {
            self.out.frame_no += 1;
            shared.write(f, self.out.frame_no, |buf| {
                buf.copy_from_slice(&card.frame);
                true
            });
        }
    }

    fn open_shared(&mut self) {
        // The installed app's buffer is the same one, and a call could be reading it.
        if cfg!(test)
            || self.shared.is_some()
            || self
                .last_open
                .is_some_and(|t| t.elapsed() < Duration::from_millis(500))
        {
            return;
        }
        self.last_open = Some(Instant::now());
        self.shared = match Shared::open() {
            Ok(s) => {
                log("opened the shared frame buffer");
                Some(s)
            }
            Err(e) => {
                if !self.open_failed {
                    log(&format!("can't open the shared frame buffer yet ({e})"));
                }
                self.open_failed = true;
                None
            }
        };
    }

    fn manage_gpu(&mut self, wanted: Option<Format>, look: Look) {
        let watched = self.hub.watched();
        if watched {
            if !self.watching {
                self.pipeline.prepare(wanted.unwrap_or(PREVIEW), look);
            }
            self.last_watched = Instant::now();
        } else if self.pipeline.holding() && self.last_watched.elapsed() >= RELEASE_AFTER {
            self.pipeline.release();
            trim();
            log("let go of the GPU and the held frames after a quiet spell");
        }
        self.watching = watched;
        // A photo can break it too, not only what goes to apps, and another picture size can put
        // it right.
        let why = self.pipeline.gpu_problem();
        if lock(&self.hub.status).vsr_problem.as_deref() != why {
            let why = why.map(str::to_owned);
            self.hub.update(|s| s.vsr_problem = why);
        }
        if self.pipeline.builds() != self.builds {
            self.builds = self.pipeline.builds();
            self.trim_at = Some(Instant::now() + TRIM_AFTER_BUILD);
        }
        if self.trim_at.is_some_and(|t| Instant::now() >= t) {
            self.trim_at = None;
            trim();
        }
    }

    /// False if the frame was broken.
    fn decode(&mut self, look: Look, wanted: Option<Format>, frame: u64) -> bool {
        let started = Instant::now();
        self.pipeline.avoid_eyes(self.faces.face());
        if let Err(e) = self.pipeline.decode_frame(&self.jpeg, self.format, look) {
            self.out.raise(self.hub, DECODING, e);
            return false;
        }
        self.out.settle(self.hub, DECODING);
        (self.decoded, self.newest) = (Some(started), frame);
        let (faces, greys) = (&mut self.faces, &mut self.greys);
        let skin = measure(self.hub, &self.pipeline, faces, greys, look, frame);
        let want_cast = self.hub.want_cast.load(Ordering::Relaxed);
        let balance = self.white(want_cast, skin);
        self.auto(balance);
        let adjust = *lock(&self.hub.adjust);
        let keep = self.hub.compare.load(Ordering::Relaxed)
            || self.hub.want_original.load(Ordering::Relaxed);
        self.pipeline.finish(balance, &adjust, keep);
        self.photo(wanted);
        // Sent as each camera frame is decoded, since paced output repeats some.
        self.out.show_original(self.hub, &self.pipeline);
        if self.pacing {
            self.pipeline.hold(self.seq);
            self.pacer.arrived(self.seq, started);
            self.seq += 1;
        } else {
            self.out.emit(
                self.hub,
                &mut self.pipeline,
                self.shared.as_ref(),
                wanted,
                started,
            );
        }
        true
    }

    fn white(&mut self, want_cast: bool, skin: Option<white::Cast>) -> Option<white::Cast> {
        let held = *lock(&self.hub.post_white);
        let post_white = held.or_else(|| self.shown.filter(|_| want_cast));
        if held != self.room {
            self.skin.reset(self.room, held);
            self.room = held;
        }
        let room = post_white?;
        let deciding = self.skin.deciding();
        let face = self.skin.correction(skin);
        if deciding && let Some(c) = face {
            log(&format!(
                "white balance: set by the face, taking out warm {:.2} and tint {:.2}",
                c.warm, c.tint
            ));
        }
        let target = face
            .or_else(|| self.shown.filter(|_| self.skin.deciding()))
            .unwrap_or(room);
        let shown = self.shown.map_or(target, |s| s.toward(target, EASE));
        self.shown = Some(shown);
        if self.shown_saved.elapsed() >= SAVE_SHOWN {
            self.shown_saved = Instant::now();
            white::save_shown(shown);
        }
        let mut cast = shown;
        cast.warm -= lock(&self.hub.exposure).warmth - COOLER;
        Some(cast)
    }

    fn auto(&mut self, cast: Option<white::Cast>) {
        let Some(asked) = *lock(&self.hub.auto_asked) else {
            return;
        };
        let (pixels, width) = self.pipeline.frame();
        self.faces.look(pixels, width);
        let face = self.faces.face();
        if face.is_none() && asked.elapsed() < FACE_WAIT {
            return;
        }
        let Some(picked) = self.pipeline.auto(cast, face) else {
            self.hub.drop_auto();
            return;
        };
        let mut adjust = lock(&self.hub.adjust);
        if lock(&self.hub.auto_asked).take().is_none() {
            return;
        }
        *adjust = crate::adjust::Adjust {
            clarity: adjust.clarity,
            fade: adjust.fade,
            vignette: adjust.vignette,
            ..picked
        };
        log(&format!(
            "auto adjust, face {}: {:?}",
            face.is_some(),
            *adjust
        ));
        drop(adjust);
        self.hub.repaint();
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "the pipeline thread sleeps on the high-resolution timer to land before the read"
    )]
    fn serve(&mut self, wanted: Option<Format>) {
        thread::sleep(self.pacer.remaining());
        let started = Instant::now();
        if let Some(at) = self.pacer.advance() {
            self.pipeline.show_at(at);
            self.out.emit(
                self.hub,
                &mut self.pipeline,
                self.shared.as_ref(),
                wanted,
                started,
            );
            self.tally
                .count(at, self.pacer.newest, self.pacer.missed(), started);
        } else {
            self.repeat(wanted);
        }
        self.pacer.served = self.pacer.target;
    }
}

fn take_mail(
    hub: &Hub,
    wait: Duration,
    jpeg: &mut Vec<u8>,
    format: &mut capture::Format,
) -> Option<u64> {
    let (mut mailbox, _) = hub
        .mail
        .wait_timeout_while(lock(&hub.mailbox), wait, |m| !m.1)
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let got = mailbox.1.then_some(mailbox.2);
    if got.is_some() {
        std::mem::swap(&mut mailbox.0, jpeg);
        mailbox.1 = false;
        *format = mailbox.3;
    }
    drop(mailbox);
    got
}

/// The DLL counts a feed quiet for 250 ms as stopped.
const HIDDEN_EVERY: Duration = Duration::from_millis(100);

/// The GPU passes hold 460 MB of video memory and take 1.1 s to build again.
const RELEASE_AFTER: Duration = Duration::from_secs(60);

/// Building the GPU passes touches about 210 MB that frames never touch again. Trimmed after the
/// first frames, a call's working set settled at 52 MB rather than 268 at the same frame times.
const TRIM_AFTER_BUILD: Duration = Duration::from_secs(3);

#[expect(unsafe_code, reason = "trimming the working set is a Win32 call")]
fn trim() {
    use windows::Win32::System::Threading::{GetCurrentProcess, SetProcessWorkingSetSize};
    // SAFETY: the pseudo handle for this process, and MAX for both sizes means trim what can be.
    unsafe { SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX).ok() };
}

#[derive(Default)]
struct Output {
    frame_no: u64,
    rgba: Vec<u8>,
    local: Vec<u8>,
    frame_ms: f32,
    stage_ms: [f32; 4],
    still: Vec<u8>,
    published: Option<Instant>,
    /// The problem a broken frame put up while decoding or rendering, taken down by the next
    /// frame that gets through that same step.
    raised: [Option<String>; 2],
}

const DECODING: usize = 0;
const RENDERING: usize = 1;

impl Output {
    fn raise(&mut self, hub: &Hub, step: usize, problem: String) {
        if let Some(slot) = self.raised.get_mut(step) {
            *slot = Some(problem.clone());
        }
        hub.update(|s| s.problem = Some(problem));
    }

    fn settle(&mut self, hub: &Hub, step: usize) {
        if let Some(old) = self.raised.get_mut(step).and_then(Option::take) {
            hub.update(|s| {
                if s.problem.as_ref() == Some(&old) {
                    s.problem = None;
                }
            });
        }
    }

    /// Hands the window the camera's own picture, if it asked for one.
    fn show_original(&mut self, hub: &Hub, pipeline: &Pipeline) {
        if !hub.preview_wanted.load(Ordering::Relaxed)
            || !(hub.compare.load(Ordering::Relaxed)
                || hub.want_original.swap(false, Ordering::Relaxed))
        {
            return;
        }
        let mut still = std::mem::take(&mut self.still);
        let size = pipeline.preview(&mut still);
        let mut p = lock(&hub.preview);
        std::mem::swap(&mut p.still, &mut still);
        (p.still_size, p.still_fresh) = (size, true);
        drop(p);
        self.still = still;
    }

    #[expect(
        clippy::suboptimal_flops,
        reason = "mul_add would change rounding and is a software call without FMA"
    )]
    fn time_stages(&mut self, pipeline: &mut Pipeline, begun: Instant, gpu_before: f32) {
        pipeline.times[OUTPUT] +=
            (begun.elapsed().as_secs_f32() * 1000.0 - (pipeline.times[GPU] - gpu_before)).max(0.0);
        let times = std::mem::take(&mut pipeline.times);
        for (avg, t) in self.stage_ms.iter_mut().zip(times) {
            *avg = if *avg == 0.0 { t } else { *avg * 0.9 + t * 0.1 };
        }
    }

    #[expect(
        clippy::suboptimal_flops,
        reason = "mul_add would change rounding and is a software call without FMA"
    )]
    fn emit(
        &mut self,
        hub: &Hub,
        pipeline: &mut Pipeline,
        shared: Option<&Shared>,
        wanted: Option<Format>,
        started: Instant,
    ) {
        let preview = hub.preview_wanted.load(Ordering::Relaxed);
        let begun = Instant::now();
        let gpu_before = pipeline.times[GPU];
        let mut previewed = None;
        let gpu_was_fine = pipeline.gpu_problem().is_none();
        if let (Some(s), Some(f)) = (shared, wanted) {
            self.frame_no += 1;
            let mut failed = None;
            let rgba = &mut self.rgba;
            s.write(f, self.frame_no, |buf| match pipeline.render(f, buf) {
                Ok(()) => {
                    if preview {
                        previewed = Some(preview_output(f, buf, rgba));
                    }
                    true
                }
                Err(e) => {
                    failed = Some(e);
                    false
                }
            });
            // A render that broke the GPU just now is the GPU's fault, reported below.
            match failed {
                Some(_) if gpu_was_fine && pipeline.gpu_problem().is_some() => {}
                Some(e) => self.raise(hub, RENDERING, e),
                None => self.settle(hub, RENDERING),
            }
        } else {
            // Nothing is going to apps, so a problem sending to them is over.
            self.settle(hub, RENDERING);
        }
        if preview && previewed.is_none() {
            self.local.resize(PREVIEW.bytes(), 0);
            if pipeline.render(PREVIEW, &mut self.local).is_ok() {
                previewed = Some(preview_output(PREVIEW, &self.local, &mut self.rgba));
            }
        }
        // Either render can break the GPU, the preview's too when zoomed.
        if gpu_was_fine && let Some(g) = pipeline.gpu_problem().map(str::to_owned) {
            hub.update(|s| s.vsr_problem = Some(g));
        }
        if !preview {
            self.local = Vec::new();
        }
        let ms = started.elapsed().as_secs_f32() * 1000.0;
        self.frame_ms = if self.frame_ms == 0.0 {
            ms
        } else {
            self.frame_ms * 0.9 + ms * 0.1
        };
        self.time_stages(pipeline, begun, gpu_before);
        if self
            .published
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(1))
        {
            self.published = Some(Instant::now());
            let stuck = pipeline.stuck_pixels();
            let frame_ms = (self.frame_ms * 10.0).round() / 10.0;
            let stage_ms = self.stage_ms.map(|t| (t * 10.0).round() / 10.0);
            hub.update(|s| {
                s.frame_ms = frame_ms;
                s.stage_ms = stage_ms;
                s.stuck = stuck;
            });
        }
        if preview {
            let (w, h) = previewed.unwrap_or_else(|| pipeline.preview(&mut self.rgba));
            let histogram = histogram(&self.rgba);
            let mut p = lock(&hub.preview);
            std::mem::swap(&mut p.rgba, &mut self.rgba);
            (p.width, p.height, p.fresh, p.histogram) = (w, h, true, histogram);
            drop(p);
            hub.repaint();
        }
    }
}

/// Plays camera frames out at an even 30 fps. The T3's frames land 16 to 70 ms apart, so
/// reading the newest every 33 ms showed apps only 21 to 24 different frames a second. The
/// pacer runs about two frames behind and moves through them at the camera's average rate.
#[derive(Default)]
struct Pacer {
    arrivals: VecDeque<Instant>,
    newest: Option<u64>,
    /// In frame numbers, 4.25 being a quarter of the way from frame 4 to 5.
    at: f64,
    target: i64,
    served: i64,
    lead: i64,
}

/// Frames the pacer stays behind the newest. In a replay of recorded arrival times, 2 behind
/// repeated 1.5% of frames and 2.5 none, for about 60 and 70 ms of delay.
const BUFFER: f64 = 2.2;
/// In a model of the T3's polling, 0.2 with the rate over 8 arrivals spaced the moments shown
/// 3.8 to 4.4 ms apart in standard deviation, and 0.1 over 32 arrivals 1.6 to 1.7 ms, with the
/// same delay and no repeats.
const GAIN: f64 = 0.1;
/// The pipeline holds 8 frames, and the pacer starts over past that.
const MOST_BEHIND: f64 = 6.0;
const RATE_OVER: usize = 32;
const INTERVAL_100NS: i64 = 333_333;
const COARSE_WAKE: Duration = Duration::from_millis(20);

/// Longer than this between two frames, and the camera was away.
const DROPOUT: Duration = Duration::from_secs(1);

impl Pacer {
    fn arrived(&mut self, seq: u64, at: Instant) {
        // A camera that dropped out and came back isn't a slower one.
        if self
            .arrivals
            .back()
            .is_some_and(|&b| at.saturating_duration_since(b) > DROPOUT)
        {
            self.arrivals.clear();
        }
        self.arrivals.push_back(at);
        if self.arrivals.len() > RATE_OVER {
            self.arrivals.pop_front();
        }
        let first = self.newest.is_none();
        self.newest = Some(seq);
        if first || seq as f64 - self.at > 8.0 {
            self.at = seq as f64 - BUFFER;
        }
    }

    #[expect(unsafe_code, reason = "MFGetSystemTime is a Media Foundation call")]
    fn until_tick(&mut self, shared: Option<&Shared>, frame_ms: f32) -> Duration {
        // SAFETY: takes nothing.
        let now = unsafe { MFGetSystemTime() };
        let next = shared.map_or(0, Shared::next_read);
        self.target = if next > now && next > self.served {
            next
        } else {
            (self.served + INTERVAL_100NS).max(now)
        };
        // The render plus room for a camera frame decoding just before it. With 3 ms of room,
        // 1 frame in 7 still missed the read.
        self.lead = ((frame_ms + 9.0) * 10_000.0) as i64;
        let wait = (self.target - self.lead - now).max(0) as u64;
        Duration::from_nanos(wait * 100).min(Duration::from_millis(200))
    }

    #[expect(unsafe_code, reason = "MFGetSystemTime is a Media Foundation call")]
    fn remaining(&self) -> Duration {
        // SAFETY: takes nothing.
        let now = unsafe { MFGetSystemTime() };
        Duration::from_nanos((self.target - self.lead - now).max(0) as u64 * 100)
    }

    #[expect(unsafe_code, reason = "MFGetSystemTime is a Media Foundation call")]
    fn missed(&self) -> bool {
        // SAFETY: takes nothing.
        unsafe { MFGetSystemTime() > self.target }
    }

    #[expect(
        clippy::suboptimal_flops,
        reason = "mul_add would change rounding and is a software call without FMA"
    )]
    fn advance(&mut self) -> Option<f64> {
        let newest = self.newest? as f64;
        let rate = match (self.arrivals.front(), self.arrivals.back()) {
            (Some(a), Some(b)) if self.arrivals.len() >= 4 => {
                (self.arrivals.len() - 1) as f64 / (*b - *a).as_secs_f64().max(1e-3)
            }
            _ => 28.0,
        };
        let level = newest - self.at;
        let speed = rate.clamp(5.0, 120.0) / 30.0;
        // A fast camera's frames go by several at a time, so the same delay takes more of them.
        let buffer = (BUFFER * speed.max(1.0)).min(MOST_BEHIND);
        let step = speed * (1.0 + GAIN * (level - buffer)).clamp(0.5, 1.5);
        self.at = (self.at + step).min(newest);
        Some(self.at)
    }
}

struct Tally {
    since: Instant,
    served: u32,
    /// Finished after the DLL's read, which then sent the previous frame again.
    late: u32,
    /// Shown at the same moment as the frame before, having caught up with the camera.
    caught_up: u32,
    last_at: f64,
    render: [u32; 80],
}

impl Tally {
    fn new() -> Self {
        Self {
            since: Instant::now(),
            served: 0,
            late: 0,
            caught_up: 0,
            last_at: -1.0,
            render: [0; 80],
        }
    }

    fn count(&mut self, at: f64, newest: Option<u64>, late: bool, started: Instant) {
        let slowest = self.render.len() - 1;
        let bin = ((started.elapsed().as_secs_f64() * 2000.0) as usize).min(slowest);
        if let Some(n) = self.render.get_mut(bin) {
            *n += 1;
        }
        self.served += 1;
        if late {
            self.late += 1;
        } else if (at - self.last_at).abs() < 1e-9 && newest.is_some_and(|n| at >= n as f64) {
            self.caught_up += 1;
        }
        self.last_at = at;
        if self.since.elapsed() >= Duration::from_secs(60) {
            log(&format!(
                "last minute: {} frames, {} distinct, {} late for their read, {} caught up with the camera, render p99 {:.1} ms",
                self.served,
                self.served - self.late - self.caught_up,
                self.late,
                self.caught_up,
                self.p99_ms()
            ));
            *self = Self::new();
        }
    }

    fn p99_ms(&self) -> f32 {
        let want = u64::from(self.served) * 99;
        let mut seen = 0u64;
        for (i, n) in self.render.iter().enumerate() {
            seen += u64::from(*n) * 100;
            if seen >= want {
                return (i + 1) as f32 * 0.5;
            }
        }
        self.render.len() as f32 * 0.5
    }
}

fn histogram(rgba: &[u8]) -> Vec<u32> {
    let mut bins = vec![0u32; 64];
    for px in rgba.as_chunks::<4>().0.iter().step_by(2) {
        let y = (u32::from(px[0]) * 54 + u32::from(px[1]) * 183 + u32::from(px[2]) * 19) >> 8;
        if let Some(bin) = bins.get_mut((y >> 2) as usize) {
            *bin += 1;
        }
    }
    bins
}

#[cfg(test)]
#[path = "bench.rs"]
mod bench;

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;
    use std::time::Instant;

    use super::{
        CameraThread, Command, FocusState, Hub, Pacer, PipelineThread, Tally, Why, as_started,
        load_lens, lock, record, save_lens, steps_to,
    };
    use crate::focus::{self, Search};
    use crate::pipeline::Look;

    #[test]
    fn the_pacer_keeps_up_with_any_camera() {
        for fps in [15.0, 28.0, 30.0, 50.0, 60.0, 90.0, 120.0] {
            let begun = Instant::now();
            let mut pacer = Pacer::default();
            let (mut seq, mut last) = (0_u64, 0.0);
            for tick in 1..600_u32 {
                let now = f64::from(tick) / 30.0;
                let due = (now * fps) as u64;
                while seq <= due {
                    let at = begun + std::time::Duration::from_secs_f64(seq as f64 / fps);
                    pacer.arrived(seq, at);
                    seq += 1;
                }
                let at = pacer.advance().unwrap();
                if tick > 100 {
                    let step: f64 = at - last;
                    assert!(
                        (step * 30.0 / fps - 1.0).abs() < 0.15,
                        "{fps} fps moved {step}"
                    );
                    let behind = seq as f64 - 1.0 - at;
                    assert!((0.0..7.0).contains(&behind), "{fps} fps is {behind} behind");
                }
                last = at;
            }
        }
    }

    #[test]
    fn the_pacer_starts_over_after_a_dropout() {
        let begun = Instant::now();
        let mut pacer = Pacer::default();
        let secs = std::time::Duration::from_secs_f64;
        for seq in 0..60 {
            pacer.arrived(seq, begun + secs(seq as f64 / 30.0));
            pacer.advance();
        }
        for seq in 60..80 {
            let before = pacer.at;
            pacer.arrived(seq, begun + secs(4.0 + seq as f64 / 30.0));
            let step = pacer.advance().unwrap() - before;
            assert!((step - 1.0).abs() < 0.3, "moved {step} at {seq}");
        }
    }

    #[test]
    fn a_picture_from_an_earlier_call_is_not_current() {
        let hub = Hub::new(Look::default());
        let post = |n| hub.post(&mut vec![1], n, capture::Format::Jpeg);
        assert!(!hub.is_current(0), "nothing has come yet");
        hub.update(|s| s.live = true);
        post(1);
        assert!(hub.is_current(1));
        hub.update(|s| s.fps = 30.0);
        assert!(hub.is_current(1));
        hub.update(|s| s.live = false);
        assert!(hub.is_current(1), "an error in a call doesn't end it");
        hub.new_call();
        hub.update(|s| s.live = true);
        assert!(!hub.is_current(1));
        post(2);
        assert!(hub.is_current(2));
    }

    /// Makes live view a second old.
    fn settle(hub: &Hub) {
        *lock(&hub.started) = Instant::now().checked_sub(super::FREEZE_AFTER);
    }

    #[test]
    fn a_call_after_the_window_keeps_a_live_picture() {
        let hub = Hub::new(Look::default());
        hub.update(|s| s.live = true);
        hub.post(&mut vec![1], 1, capture::Format::Jpeg);
        hub.new_call();
        assert!(hub.is_current(1), "a slow camera's next can take seconds");
        hub.set_frozen(true);
        hub.new_call();
        assert!(!hub.is_current(1));
    }

    #[test]
    fn a_call_goes_on_after_sleep() {
        let hub = Hub::new(Look::default());
        let mut p = PipelineThread::new(&hub, None);
        let long_ago = || Instant::now().checked_sub(super::LINGER * 2);
        let same_call = || hub.held.swap(true, Ordering::Relaxed);
        same_call();
        p.follow_apps(true);
        assert!(!same_call(), "the first one");
        p.last_app = long_ago();
        p.follow_apps(true);
        assert!(same_call(), "asleep between two reads");
        p.last_app = long_ago();
        p.follow_apps(false);
        p.follow_apps(true);
        assert!(same_call(), "asleep, then slow to read again");
        p.follow_apps(false);
        assert!(hub.in_call.load(Ordering::Relaxed), "only for a moment");
        p.last_app = long_ago();
        p.follow_apps(false);
        assert!(!hub.in_call.load(Ordering::Relaxed));
        p.follow_apps(true);
        assert!(!same_call(), "really gone for a while");
    }

    #[test]
    fn frozen_still_decodes_while_it_waits() {
        let hub = Hub::new(Look::default());
        let mut p = PipelineThread::new(&hub, None);
        hub.set_frozen(true);
        hub.update(|s| s.live = true);
        let format = capture::Format::Raw {
            pixels: capture::Pixels::Grey,
            width: 64,
            height: 32,
            bt709: true,
            full: true,
        };
        hub.post(&mut vec![90; 64 * 32], 1, format);
        p.step();
        assert_eq!(p.newest, 1, "still decoded, so there's one to hold");
        assert!(!hub.held.load(Ordering::Relaxed));
        assert!(!hub.pictured(), "apps get nothing yet");
        settle(&hub);
        p.step();
        assert!(hub.held.load(Ordering::Relaxed) && hub.pictured());
    }

    #[test]
    fn freezing_after_the_camera_dropped_out_keeps_its_picture() {
        let hub = Hub::new(Look::default());
        hub.update(|s| s.live = true);
        hub.post(&mut vec![1], 1, capture::Format::Jpeg);
        hub.update(|s| s.live = false);
        hub.set_frozen(true);
        assert!(hub.hold(1));
        hub.consumer_active.store(true, Ordering::Relaxed);
        hub.set_frozen(false);
        assert!(hub.is_current(1), "a call goes on");
        hub.set_frozen(true);
        hub.consumer_active.store(false, Ordering::Relaxed);
        hub.set_frozen(false);
        assert!(!hub.is_current(1), "too old for the next call");
    }

    #[test]
    fn frozen_waits_for_a_picture_from_this_call() {
        let hub = Hub::new(Look::default());
        let post = |n| hub.post(&mut vec![1], n, capture::Format::Jpeg);
        hub.update(|s| s.live = true);
        post(1);
        hub.update(|s| s.live = false);
        hub.new_call();
        hub.set_frozen(true);
        assert!(!hub.hold(1), "the last call's picture");
        hub.ask_photo();
        assert!(!hub.want_photo.load(Ordering::Relaxed));
        hub.update(|s| s.live = true);
        assert!(!hub.hold(1));
        post(2);
        assert!(!hub.hold(2), "the first pictures can be dark");
        settle(&hub);
        assert!(hub.hold(2));
        hub.in_call.store(true, Ordering::Relaxed);
        hub.update(|s| s.live = false);
        hub.drop_frames();
        assert!(hub.hold(2), "it stays once it has one");
        hub.in_call.store(false, Ordering::Relaxed);
        assert!(!hub.hold(2), "but not for nobody");
        hub.update(|s| s.live = true);
        post(3);
        settle(&hub);
        assert!(hub.hold(3));
        hub.new_call();
        assert!(!hub.hold(3), "and not into the next call");
    }

    #[test]
    fn a_frozen_picture_stays_while_focus_goes_on() {
        let hub = Hub::new(Look::default());
        let mut p = PipelineThread::new(&hub, None);
        let raw = |grey: u8| {
            let format = capture::Format::Raw {
                pixels: capture::Pixels::Nv12,
                width: 64,
                height: 32,
                bt709: true,
                full: true,
            };
            let mut frame = vec![grey; 64 * 32];
            frame.extend([128; 64 * 16]);
            (frame, format)
        };
        hub.update(|s| s.live = true);
        let (mut frame, format) = raw(200);
        hub.post(&mut frame, 1, format);
        settle(&hub);
        p.step();
        hub.set_frozen(true);
        let held = p.pipeline.frame().0.to_vec();
        let (mut frame, format) = raw(50);
        hub.post(&mut frame, 2, format);
        hub.preview_wanted.store(true, Ordering::Relaxed);
        hub.want_original.store(true, Ordering::Relaxed);
        p.step();
        let still = lock(&hub.preview).still.first().copied();
        assert!(still.is_some_and(|v| v < 60), "the live picture, {still:?}");
        assert_eq!(p.pipeline.frame().0, held);
        assert_eq!(lock(&hub.measure).frame, 2);
    }

    /// A webcam that takes three tries to give a picture, at a smaller size than it said.
    struct Slow(u32);

    impl capture::Source for Slow {
        fn model(&self) -> &'static str {
            "Slow"
        }

        fn start(&mut self) -> capture::Result<()> {
            Ok(())
        }

        fn frame(&mut self, out: &mut Vec<u8>) -> capture::Result<Option<capture::Format>> {
            self.0 += 1;
            *out = vec![1];
            Ok((self.0 > 2).then_some(capture::Format::Jpeg))
        }

        fn controls(&mut self) -> Vec<capture::Control> {
            vec![capture::Control {
                id: 1,
                name: "",
                value: self.0.into(),
                default: None,
                range: capture::Range::List(Vec::new()),
                auto: None,
            }]
        }

        fn close(self: Box<Self>) -> capture::Result<()> {
            Ok(())
        }
    }

    /// How many times its controls were read, and what it was told.
    type Seen = std::sync::Arc<std::sync::Mutex<(u32, Vec<(u32, i64, bool)>)>>;

    struct Told(Seen);

    impl capture::Source for Told {
        fn model(&self) -> &'static str {
            "Told"
        }

        fn start(&mut self) -> capture::Result<()> {
            Ok(())
        }

        fn frame(&mut self, _: &mut Vec<u8>) -> capture::Result<Option<capture::Format>> {
            Ok(None)
        }

        fn controls(&mut self) -> Vec<capture::Control> {
            lock(&self.0).0 += 1;
            vec![capture::Control {
                id: 2,
                name: "",
                value: 42,
                default: None,
                range: capture::Range::List(Vec::new()),
                auto: Some(true),
            }]
        }

        fn set(&mut self, id: u32, value: i64, auto: bool) -> capture::Result<()> {
            lock(&self.0).1.push((id, value, auto));
            Ok(())
        }

        fn close(self: Box<Self>) -> capture::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_dragged_control_is_only_read_back_once_it_stops() {
        let hub = Hub::new(Look::default());
        let (send, commands) = std::sync::mpsc::channel();
        let mut camera = CameraThread::new(&hub, &commands, true);
        let seen = Seen::default();
        camera.other = Some(Box::new(Told(std::sync::Arc::clone(&seen))));
        for value in 1..4 {
            send.send(Command::Control(2, Some(value), false)).unwrap();
            assert!(!camera.change_controls());
        }
        assert_eq!(lock(&seen).0, 0);
        send.send(Command::Control(2, None, false)).unwrap();
        camera.change_controls();
        let dragged = [(2, 1, false), (2, 2, false), (2, 3, false), (2, 42, false)];
        assert_eq!(*lock(&seen), (1, dragged.to_vec()));
        assert_eq!(camera.unsaved, [(2, 42, false)]);
        camera.unsaved.clear();
        camera.changed = Instant::now().checked_sub(super::CONTROLS_SETTLE);
        camera.change_controls();
        assert_eq!((lock(&seen).0, camera.changed), (2, None));
        assert_eq!(lock(&hub.status).controls.len(), 1);
    }

    #[test]
    fn a_camera_is_live_from_its_first_picture() {
        let hub = Hub::new(Look::default());
        let (_send, commands) = std::sync::mpsc::channel();
        let mut camera = CameraThread::new(&hub, &commands, true);
        hub.update(|s| s.problem = Some("Close any menu open on it.".into()));
        camera.other = Some(Box::new(Slow(0)));
        camera.broke = true;
        let now = || {
            let s = lock(&hub.status).clone();
            (
                s.live,
                s.problem.is_some(),
                s.controls.first().map(|c| c.value),
            )
        };
        camera.pass_other();
        assert_eq!(now(), (false, true, Some(1)));
        camera.pass_other();
        assert_eq!(now(), (false, true, Some(1)));
        camera.pass_other();
        assert_eq!(now(), (true, false, Some(3)));
    }

    #[test]
    fn resetting_puts_each_control_back() {
        let control = |value, default, auto| capture::Control {
            id: 9,
            name: "",
            value,
            default,
            range: capture::Range::List(Vec::new()),
            auto,
        };
        for (c, back) in [
            (control(0, Some(5), None), Some((9, 5, false))),
            (control(5, Some(5), None), None),
            (control(2, Some(5), Some(false)), Some((9, 2, true))),
            (control(2, Some(5), Some(true)), None),
            (control(7, None, None), None),
        ] {
            assert_eq!(as_started(&c), back);
        }
    }

    #[test]
    fn focusing_on_a_face_saves_the_spot() {
        let mut state = FocusState {
            lens: Some((42.0, 0)),
            search: Some(Search::new(focus::NUDGE)),
            why: Why::Press,
            ..FocusState::default()
        };
        state.end(focus::Report::Focused, 0.0, false);
        assert_eq!(load_lens(), Some(42.0));
        // Routine Always Focus nudges track live without accumulating drift into focus.txt.
        state.lens = Some((12.0, 0));
        state.search = Some(Search::new(focus::NUDGE));
        state.why = Why::Hold;
        state.end(focus::Report::Focused, 0.0, false);
        assert_eq!(load_lens(), Some(42.0));

        state.lens = Some((5.0, 0));
        for report in [focus::Report::NoFace, focus::Report::Flat] {
            state.search = Some(Search::new(focus::SEARCH));
            state.why = Why::Press;
            state.end(report, 0.0, false);
            assert_eq!(load_lens(), Some(42.0));
            assert_eq!(
                state.pending,
                (report == focus::Report::NoFace).then_some(focus::SEARCH)
            );
        }
        save_lens(None);

        for (why, holding, waits) in [
            (Why::Press, false, false),
            (Why::Press, true, true),
            (Why::Restore, false, true),
        ] {
            (state.why, state.faceless) = (why, 0);
            state.end(focus::Report::NoFace, 0.0, false);
            assert_eq!(state.waits(holding), waits, "{why:?}");
        }
        state.end(focus::Report::NoFace, 0.0, false);
        assert!(state.waits(true));
        state.end(focus::Report::NoFace, 0.0, false);
        assert!(!state.waits(true), "the third lost face in a row ends it");
    }

    #[test]
    fn steps_past_the_far_end_are_not_counted() {
        let mut lens = 0.0;
        record(&mut lens, 3);
        assert!(lens.abs() < 1e-6, "from the far end, farther goes nowhere");
        record(&mut lens, -3);
        record(&mut lens, 2);
        record(&mut lens, -1);
        assert!((lens - 17.9).abs() < 1e-4, "{lens}");
    }

    #[test]
    fn the_way_back_adds_up_to_the_spot() {
        assert_eq!(steps_to(58.0), [(3, 3), (2, 0), (1, 1)]);
        assert_eq!(steps_to(0.0), [(3, 0), (2, 0), (1, 0)]);
        let mut lens = 0.0;
        for (size, n) in steps_to(73.4) {
            for _ in 0..n {
                record(&mut lens, -size);
            }
        }
        assert!((lens - 73.4).abs() <= 0.5, "{lens}");
    }

    #[test]
    fn tally_counts_repeats_by_cause_and_the_render_tail() {
        let mut tally = Tally::new();
        let started = Instant::now();
        tally.count(2.0, Some(2), false, started);
        tally.count(2.0, Some(2), false, started);
        tally.count(2.9, Some(4), true, started);
        tally.count(3.8, Some(4), false, started);
        assert_eq!((tally.served, tally.late, tally.caught_up), (4, 1, 1));

        let mut tally = Tally::new();
        tally.served = 100;
        tally.render[26] = 99;
        tally.render[40] = 1;
        assert!((tally.p99_ms() - 13.5).abs() < 1e-6);
        tally.render[26] = 98;
        tally.render[40] = 2;
        assert!((tally.p99_ms() - 20.5).abs() < 1e-6);
    }
}

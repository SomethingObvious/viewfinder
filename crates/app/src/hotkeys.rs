//! Keys that work while another app is in front, and the file that remembers them.

use std::fmt::Write as _;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, mpsc};

use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyboardLayout, HOT_KEY_MODIFIERS, MAPVK_VK_TO_VSC, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT,
    MOD_SHIFT, MapVirtualKeyExW, RegisterHotKey, ToUnicodeEx, UnregisterHotKey, VK_CONTROL,
    VK_MENU, VK_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetMessageW, MSG, PostThreadMessageW, WM_APP, WM_HOTKEY,
};

use crate::worker::{Command, Hub, lock, log};

const FILE: &str = "hotkeys.txt";
/// The virtual key for F1, with the other function keys after it.
const F1: u32 = 0x70;
/// The virtual key for 0 on the number pad, with the other digits after it.
const PAD_0: u32 = 0x60;
/// Added to a hotkey's id for the same digit on the number pad.
const PAD: i32 = 10;
/// Sent to the hotkey thread to take the keys again, or with a 1 to let go of them all.
const CHANGED: u32 = WM_APP;

static THREAD: AtomicU32 = AtomicU32::new(0);

/// What a key can do: its name in the file, its name in the window, and the key it starts with.
pub(crate) const ACTIONS: [(&str, &str, &str); 4] = [
    ("hide", "Hide Camera Key", "Ctrl+Alt+H"),
    ("autofocus", "Autofocus Key", "Ctrl+Alt+F"),
    ("freeze", "Freeze Key", ""),
    ("photo", "Take Photo Key", ""),
];

/// A key held with Ctrl, Alt, or Shift.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Chord {
    ctrl: bool,
    alt: bool,
    shift: bool,
    /// A letter, a digit, or a function key, as Windows numbers them.
    key: u32,
}

impl Chord {
    /// `key` as the window names it, such as "H", "7", or "F9". A letter or digit needs Ctrl or
    /// Alt, because taking a bare one would stop it typing in every app.
    pub(crate) fn new(key: &str, ctrl: bool, alt: bool, shift: bool) -> Option<Self> {
        let function = key
            .strip_prefix('F')
            .and_then(|n| n.parse::<u32>().ok())
            .filter(|n| (1..=24).contains(n));
        let key = match (function, key.as_bytes()) {
            (Some(n), _) => F1 + n - 1,
            (None, [k]) if k.is_ascii_alphanumeric() && (ctrl || alt) => {
                k.to_ascii_uppercase().into()
            }
            _ => return None,
        };
        Some(Self {
            ctrl,
            alt,
            shift,
            key,
        })
    }

    fn parse(text: &str) -> Option<Self> {
        let mut parts: Vec<&str> = text.split('+').map(str::trim).collect();
        let key = parts.pop()?;
        let has = |name: &str| parts.iter().any(|p| p.eq_ignore_ascii_case(name));
        Self::new(key, has("ctrl"), has("alt"), has("shift"))
    }

    pub(crate) fn label(self) -> String {
        let key = if self.key >= F1 {
            format!("F{}", self.key - F1 + 1)
        } else {
            char::from_u32(self.key)
                .map(String::from)
                .unwrap_or_default()
        };
        [
            (self.ctrl, "Ctrl+"),
            (self.alt, "Alt+"),
            (self.shift, "Shift+"),
        ]
        .into_iter()
        .filter(|held| held.0)
        .map(|held| held.1)
        .chain([key.as_str()])
        .collect()
    }

    /// What this types on the current keyboard, where Windows takes `AltGr` for Ctrl+Alt.
    #[expect(unsafe_code, reason = "reading the keyboard layout is a Win32 call")]
    pub(crate) fn types(self) -> Option<char> {
        // Leaves any accent waiting to be typed alone.
        const PEEK: u32 = 4;
        if !(self.ctrl && self.alt) || self.key >= F1 {
            return None;
        }
        let mut held = [0; 256];
        for (key, down) in [(VK_CONTROL, true), (VK_MENU, true), (VK_SHIFT, self.shift)] {
            if down && let Some(k) = held.get_mut(usize::from(key.0)) {
                *k = 0x80;
            }
        }
        let mut typed = [0; 4];
        // SAFETY: takes plain numbers and two live arrays.
        let n = unsafe {
            let layout = Some(GetKeyboardLayout(0));
            let scan = MapVirtualKeyExW(self.key, MAPVK_VK_TO_VSC, layout);
            ToUnicodeEx(self.key, scan, &held, &mut typed, PEEK, layout)
        };
        char::decode_utf16(typed)
            .next()?
            .ok()
            .filter(|c| n != 0 && !c.is_control())
    }

    /// The same digit on the number pad. With Alt alone, that's how people type Alt codes.
    fn on_pad(self) -> Option<u32> {
        if self.alt && !self.ctrl {
            return None;
        }
        let digit = char::from_u32(self.key)?.to_digit(10)?;
        Some(PAD_0 + digit)
    }

    fn modifiers(self) -> HOT_KEY_MODIFIERS {
        [
            (self.ctrl, MOD_CONTROL),
            (self.alt, MOD_ALT),
            (self.shift, MOD_SHIFT),
        ]
        .into_iter()
        .filter(|held| held.0)
        .fold(MOD_NOREPEAT, |all, held| all | held.1)
    }
}

/// The key for each of [`ACTIONS`].
pub(crate) type Keys = [Option<Chord>; 4];

pub(crate) fn defaults() -> Keys {
    ACTIONS.map(|a| Chord::parse(a.2))
}

fn parse(text: &str) -> Keys {
    let mut keys = defaults();
    for (name, value) in text.lines().filter_map(|l| l.split_once('=')) {
        for (action, key) in ACTIONS.iter().zip(&mut keys) {
            if action.0 == name.trim() {
                *key = Chord::parse(value);
            }
        }
    }
    keys
}

fn text(keys: &Keys) -> String {
    let mut text = String::new();
    for (action, key) in ACTIONS.iter().zip(keys) {
        let key = key.map(Chord::label).unwrap_or_default();
        writeln!(text, "{}={key}", action.0).ok();
    }
    text
}

pub(crate) fn load() -> Keys {
    crate::store::read(FILE).map_or_else(defaults, |t| parse(&t))
}

pub(crate) fn save(keys: &Keys) {
    crate::store::write(FILE, &text(keys));
}

/// Takes the keys again after they change, or lets go of them all while a new one is picked, so
/// pressing one of them then doesn't run it.
#[expect(unsafe_code, reason = "posting to a thread is a Win32 call")]
pub(crate) fn changed(let_go: bool) {
    let thread = THREAD.load(Ordering::Relaxed);
    if thread != 0 {
        // SAFETY: takes plain numbers, and a thread that has gone is an error.
        unsafe { PostThreadMessageW(thread, CHANGED, WPARAM(let_go.into()), LPARAM(0)) }.ok();
    }
}

#[expect(unsafe_code, reason = "global hotkeys are Win32")]
fn take(hub: &Hub, let_go: bool) {
    let keys = *lock(&hub.keys);
    let mut taken = [false; 4];
    // All of them first, since an action's new key can be another's old one.
    for (id, _) in (1..).zip(&keys) {
        // SAFETY: takes plain numbers, and letting go of a key never taken is only an error.
        unsafe { UnregisterHotKey(None, id) }.ok();
        // SAFETY: as above.
        unsafe { UnregisterHotKey(None, id + PAD) }.ok();
    }
    for (id, (key, taken)) in (1..).zip(keys.iter().zip(&mut taken)) {
        let Some(chord) = key.filter(|_| !let_go) else {
            continue;
        };
        // SAFETY: with no window the hotkey posts to this thread's queue.
        if let Err(e) = unsafe { RegisterHotKey(None, id, chord.modifiers(), chord.key) } {
            log(&format!("{} is already in use ({e})", chord.label()));
            *taken = true;
        }
        // The window can't tell the two apart when a key is picked.
        if let Some(pad) = chord.on_pad() {
            // SAFETY: as above.
            if let Err(e) = unsafe { RegisterHotKey(None, id + PAD, chord.modifiers(), pad) } {
                let label = chord.label();
                log(&format!(
                    "{label} is already in use on the number pad ({e})"
                ));
            }
        }
    }
    // Picking a new key says nothing about the old ones, and a note that comes and goes moves the
    // row that has the focus.
    if !let_go {
        hub.update(|s| s.keys_taken = taken);
    }
}

#[expect(unsafe_code, reason = "global hotkeys are Win32")]
pub(crate) fn spawn(hub: Arc<Hub>, commands: mpsc::Sender<Command>) {
    let spawned = std::thread::Builder::new()
        .name("hotkeys".into())
        .spawn(move || {
            // SAFETY: takes nothing.
            THREAD.store(unsafe { GetCurrentThreadId() }, Ordering::Relaxed);
            take(&hub, false);
            let mut msg = MSG::default();
            // SAFETY: `msg` is a live MSG for GetMessageW to fill.
            while unsafe { GetMessageW(&raw mut msg, None, 0, 0) }.0 > 0 {
                match (msg.message, msg.wParam.0 % PAD as usize) {
                    (CHANGED, let_go) => take(&hub, let_go == 1),
                    (WM_HOTKEY, 1) => hub.set_hidden(!hub.hidden()),
                    (WM_HOTKEY, 2) => {
                        commands.send(Command::Autofocus).ok();
                    }
                    (WM_HOTKEY, 3) => hub.set_frozen(!hub.frozen()),
                    (WM_HOTKEY, 4) => hub.ask_photo(),
                    _ => {}
                }
            }
        });
    if let Err(e) = spawned {
        log(&format!("no hotkeys ({e})"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_read_back_what_they_write() {
        assert_eq!(parse(""), defaults());
        let mut keys = defaults();
        keys[0] = None;
        keys[2] = Chord::new("F9", false, false, false);
        keys[3] = Chord::new("7", true, false, true);
        let saved = text(&keys);
        assert_eq!(
            saved,
            "hide=\nautofocus=Ctrl+Alt+F\nfreeze=F9\nphoto=Ctrl+Shift+7\n"
        );
        assert_eq!(parse(&saved), keys);
    }

    #[test]
    fn a_key_people_type_with_is_never_taken() {
        assert_eq!(Chord::new("H", false, false, true), None);
        assert_eq!(Chord::new("Space", true, true, false), None);
        assert_eq!(Chord::new("F25", true, false, false), None);
        assert_eq!(Chord::new("F", true, false, false).map(|c| c.key), Some(70));
        let seven = Chord::new("7", true, false, false).unwrap();
        assert_eq!((seven.on_pad(), seven.types()), (Some(0x67), None));
        let alt = Chord::new("7", false, true, false);
        assert_eq!(alt.map(Chord::on_pad), Some(None));
        assert_eq!(Chord::parse("Ctrl+F").unwrap().on_pad(), None);
        assert_eq!(
            Chord::new("F12", false, false, false).map(|c| c.key),
            Some(0x7B)
        );
    }
}

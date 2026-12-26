//! Choosing a camera, what apps get from it, and the settings a webcam brings with it.

use capture::{Address, Choice, Vendor};
use eframe::egui::{self, Align, Key, Layout, Response, RichText, Ui, Vec2};
use windows::Win32::UI::Input::KeyboardAndMouse::GetActiveWindow;

use super::{
    App, DIM, FAINT, WARN, chevron, choice, edge, key_width, menu, note, push_key, row, section,
    segmented, stepped,
};
use crate::hotkeys::{self, Chord};
use crate::worker::{Command, Status, lock};

const NETWORK: &str = "Network Camera...";

/// What apps get.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Send {
    Live,
    Frozen,
    Hidden,
}

/// The window that was just clicked, for a dialog to open over.
#[expect(
    unsafe_code,
    reason = "asking for this thread's window is a Win32 call"
)]
fn active_window() -> isize {
    // SAFETY: takes nothing.
    unsafe { GetActiveWindow() }.0 as isize
}

impl App {
    /// Whether the camera is a Canon the EOS controls work on.
    pub(super) fn on_canon(&self, status: &Status) -> bool {
        let canon = matches!(
            &*lock(&self.hub.chosen),
            Choice::Ptp {
                vendor: Vendor::Canon,
                ..
            }
        );
        canon && !status.not_eos
    }

    /// Whether it's a camera body, and not a webcam or something on the network.
    pub(super) fn on_body(&self) -> bool {
        matches!(&*lock(&self.hub.chosen), Choice::Ptp { .. })
    }

    fn choose(&self, camera: &Choice) {
        // Saved second, as the camera thread saves a new link for the last one while it's chosen.
        *lock(&self.hub.chosen) = camera.clone();
        if self.persist {
            crate::selection::save(camera);
        }
        self.send(Command::Retry);
    }

    pub(super) fn camera_row(&mut self, ui: &mut Ui, status: &Status) {
        let chosen = lock(&self.hub.chosen).clone();
        let cameras = self.cameras.as_deref().unwrap_or_default();
        let at = chosen.find(cameras);
        let network = matches!(chosen, Choice::Network(_));
        let shown = at
            .and_then(|i| cameras.get(i))
            .map(|c| c.label().to_owned())
            .or_else(|| status.camera.clone().filter(|_| !network))
            .unwrap_or_else(|| match (&status.camera, network) {
                (Some(_), true) => chosen.label().to_owned(),
                _ => format!("{} (Not Connected)", chosen.label()),
            });
        let (mut picked, mut adding, mut opened) = (None, false, false);
        row(ui, "Camera", |ui| {
            let r = egui::ComboBox::from_id_salt("Camera")
                .width(210.0)
                .truncate()
                .icon(chevron)
                .selected_text(&shown)
                .show_ui(ui, |ui| {
                    menu(ui);
                    if at.is_none() {
                        ui.add(egui::Button::selectable(true, &shown));
                    }
                    for (i, c) in cameras.iter().enumerate() {
                        if ui.selectable_label(at == Some(i), c.label()).clicked() && at != Some(i)
                        {
                            picked = Some(c.clone());
                        }
                    }
                    adding = ui.selectable_label(false, NETWORK).clicked();
                })
                .response;
            opened = r.clicked();
            edge(ui, &r);
            r
        });
        if opened {
            // Windows says nothing when a software camera is installed.
            self.listed = None;
        }
        if let Some(c) = picked {
            self.address = None;
            self.choose(&c);
        }
        if adding {
            self.address = Some(String::new());
        }
        self.address_row(ui, adding);
    }

    fn address_row(&mut self, ui: &mut Ui, opened: bool) {
        let Some(mut text) = self.address.take() else {
            return;
        };
        let mut done = false;
        row(ui, "Address", |ui| {
            let r = ui.add(
                egui::TextEdit::singleline(&mut text)
                    .desired_width(210.0)
                    .align(egui::Align2::LEFT_CENTER)
                    .hint_text("rtsp://192.168.1.20/live"),
            );
            if opened {
                r.request_focus();
            }
            done = r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
            if done && Address::parse(&text).is_none() {
                r.request_focus();
            }
            r
        });
        // After the box has taken this frame's keys, as text can arrive along with Enter.
        let parsed = Address::parse(&text);
        note(
            ui,
            "The camera's RTSP, MJPEG, or snapshot address, which its app or manual gives. If it needs a login, put it before the host, like name:password@192.168.1.20, with any % typed as %25. Windows encrypts the address on this PC.",
            FAINT,
        );
        if parsed.is_none() && !text.trim().is_empty() {
            let why = if text.contains('@') {
                "In a login, write / as %2F and ? as %3F. After the host, write @ as %40."
            } else {
                "That address won't work yet. It starts with rtsp://, http://, or https://, has no spaces, and any port is a number."
            };
            note(ui, why, WARN);
        }
        let mut cancel = false;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 12.0;
            done |= ui
                .add_enabled_ui(parsed.is_some(), |ui| {
                    push_key(ui, "Use Address", "Use Address", false, true, None)
                })
                .inner
                .clicked();
            cancel = push_key(ui, "Cancel", "Cancel", false, false, None).clicked();
        });
        match parsed {
            _ if cancel => {}
            Some(address) if done => self.choose(&Choice::Network(address)),
            _ => self.address = Some(text),
        }
    }

    pub(super) fn send_row(&self, ui: &mut Ui, status: &Status) {
        let before = match (status.hidden, status.frozen) {
            (true, _) => Send::Hidden,
            (false, true) => Send::Frozen,
            (false, false) => Send::Live,
        };
        let mut now = before;
        row(ui, "Apps Get", |ui| {
            segmented(
                ui,
                &mut now,
                &[
                    (Send::Live, "Live"),
                    (Send::Frozen, "Frozen"),
                    (Send::Hidden, "Hidden"),
                ],
            )
        });
        if now != before {
            // Whichever covers the picture goes on before the other comes off.
            if now == Send::Hidden {
                self.hub.set_hidden(true);
            } else {
                self.hub.set_frozen(now == Send::Frozen);
                self.hub.set_hidden(false);
            }
        }
        match now {
            Send::Live => {}
            Send::Frozen => note(
                ui,
                "Apps keep getting the last picture until this goes back to Live. Each new call starts with a new one.",
                FAINT,
            ),
            Send::Hidden => {
                let shown = self.hidden_shows();
                note(
                    ui,
                    format!(
                        "Apps get {shown}, and live view is off so the camera cools. Viewfinder always starts with the camera shown."
                    ),
                    FAINT,
                );
            }
        }
        row(ui, "Photo", |ui| {
            let r = ui
                .add_enabled_ui(self.hub.pictured(), |ui| {
                    push_key(ui, "Take Photo", "Take Photo", false, false, None)
                })
                .inner;
            if r.clicked() {
                self.hub.ask_photo();
            }
            r
        });
        match &status.photo {
            Some(Ok(())) => note(ui, "Saved in Pictures, in the Viewfinder folder.", FAINT),
            Some(Err(why)) => note(ui, format!("The photo wasn't saved. {why}"), WARN),
            None => {}
        }
    }

    /// What apps get while the camera is hidden.
    pub(super) fn hidden_shows(&self) -> &'static str {
        if lock(&self.hub.cover).is_some() {
            "your own picture"
        } else {
            "a dark card saying the camera is hidden"
        }
    }

    pub(super) fn cover_row(&self, ui: &mut Ui, status: &Status) {
        let own = lock(&self.hub.cover).is_some() || status.cover_problem.is_some();
        let (mut choose, mut remove) = (false, false);
        row(ui, "Hidden Picture", |ui| {
            let mut width = key_width(ui, "Choose");
            if own {
                width += ui.spacing().item_spacing.x + key_width(ui, "Remove");
            }
            // A row fills up from the right, and Tab would go that way too.
            let across = Layout::left_to_right(Align::Center);
            ui.allocate_ui_with_layout(Vec2::new(width, 32.0), across, |ui| {
                let r = push_key(ui, "Choose Hidden Picture", "Choose", false, false, None);
                choose = r.clicked();
                if own {
                    let r = push_key(ui, "Remove Hidden Picture", "Remove", false, false, None);
                    remove = r.clicked();
                }
                r
            })
            .inner
        });
        note(
            ui,
            "What apps get while the camera is hidden, in place of a dark card. The whole picture fits, whatever its shape.",
            FAINT,
        );
        if let Some(why) = &status.cover_problem {
            note(
                ui,
                format!("There's a problem with that picture. {why}"),
                WARN,
            );
        }
        if remove {
            crate::cover::clear(&self.hub, self.persist);
        }
        if choose {
            crate::cover::pick(&self.hub, active_window(), self.persist);
        }
    }

    /// A camera's own settings, whichever ones it has.
    pub(super) fn webcam_section(&self, ui: &mut Ui, status: &Status) {
        if status.controls.is_empty() {
            return;
        }
        section(ui, "Camera Controls");
        for c in &status.controls {
            let (mut value, mut auto) = (c.value, c.auto.unwrap_or(false));
            if c.auto.is_some() {
                row(ui, c.name, |ui| {
                    segmented(ui, &mut auto, &[(true, "Automatic"), (false, "Manual")])
                });
            }
            if !auto {
                let name = if c.auto.is_some() { "" } else { c.name };
                row(ui, name, |ui| control(ui, c, &mut value));
            }
            if (value, auto) != (c.value, c.auto.unwrap_or(false)) {
                // Shown at once, so a dragged slider doesn't wait on the camera.
                let mut s = lock(&self.hub.status);
                if let Some(now) = s.controls.iter_mut().find(|n| n.id == c.id) {
                    (now.value, now.auto) = (value, c.auto.map(|_| auto));
                }
                drop(s);
                let value = (value != c.value).then_some(value);
                self.send(Command::Control(c.id, value, auto));
            }
        }
    }

    /// The keys that work while another app is in front, each changed by pressing its new one.
    pub(super) fn key_rows(&mut self, ui: &mut Ui, status: &Status) {
        let mut keys = *lock(&self.hub.keys);
        let before = keys;
        for (i, ((_, name, _), key)) in hotkeys::ACTIONS.iter().zip(&mut keys).enumerate() {
            let picking = self.picking == Some(i);
            let shown = match key {
                _ if picking => "Press Keys".to_owned(),
                Some(k) => k.label(),
                None => "Not Set".to_owned(),
            };
            // Not a `row`, whose label would hide the key from a screen reader.
            let r = ui
                .horizontal(|ui| {
                    ui.set_min_height(38.0);
                    ui.label(RichText::new(*name).color(DIM));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let said = format!("{name}: {shown}");
                        push_key(ui, &said, &shown, picking, false, None)
                    })
                    .inner
                })
                .inner;
            if picking {
                let arrows = egui::EventFilter {
                    horizontal_arrows: true,
                    vertical_arrows: true,
                    ..Default::default()
                };
                ui.memory_mut(|m| m.set_focus_lock_filter(r.id, arrows));
            }
            if r.clicked() {
                self.picking = (!picking).then_some(i);
                hotkeys::changed(!picking);
                r.request_focus();
            } else if picking && !r.has_focus() {
                // The next keys are meant for something else.
                self.picking = None;
                hotkeys::changed(false);
            } else if picking && let Some(new) = ui.input(pressed) {
                match new {
                    Press::Keep => {}
                    Press::Clear => *key = None,
                    Press::Set(chord) => *key = Some(chord),
                }
                self.picking = None;
                hotkeys::changed(false);
            }
            if status.keys_taken.get(i) == Some(&true) {
                note(
                    ui,
                    "That key is already in use, here or in another app.",
                    WARN,
                );
            }
            if let Some((k, typed)) = key.and_then(|k| Some((k, k.types()?))) {
                let label = k.label();
                note(
                    ui,
                    format!(
                        "{label} types {typed} on this keyboard, and won't in any app while it's set here."
                    ),
                    WARN,
                );
            }
        }
        note(
            ui,
            "These work even while another app is in front. Press one to change it, then Backspace to clear it or Escape to keep it. A letter or digit needs Ctrl or Alt, and Ctrl+C, Ctrl+X, and Ctrl+V can't be used. Alt with a digit only works on the top row.",
            FAINT,
        );
        if keys != before {
            *lock(&self.hub.keys) = keys;
            if self.persist {
                hotkeys::save(&keys);
            }
            hotkeys::changed(false);
        }
    }
}

/// What was pressed while picking a key.
enum Press {
    Keep,
    Clear,
    Set(Chord),
}

fn pressed(input: &egui::InputState) -> Option<Press> {
    input.events.iter().find_map(|e| {
        let egui::Event::Key {
            key,
            pressed: true,
            modifiers: m,
            ..
        } = e
        else {
            return None;
        };
        match key {
            Key::Escape => Some(Press::Keep),
            Key::Backspace | Key::Delete => Some(Press::Clear),
            _ => Chord::new(key.name(), m.ctrl, m.alt, m.shift).map(Press::Set),
        }
    })
}

fn control(ui: &mut Ui, c: &capture::Control, value: &mut i64) -> Response {
    let r = match &c.range {
        capture::Range::Span { min, max, step, .. } => {
            let mut at = *value as f32;
            let r = stepped(ui, &mut at, *min as f32..=*max as f32, *step as f64);
            if r.changed() {
                *value = (at.round() as i64).clamp(*min, *max);
            }
            r
        }
        capture::Range::List(options) => {
            let options: Vec<(i64, &str)> = options.iter().map(|o| (o.0, o.1.as_str())).collect();
            choice(ui, c.name, value, &options)
        }
    };
    r.on_hover_text(c.name)
}

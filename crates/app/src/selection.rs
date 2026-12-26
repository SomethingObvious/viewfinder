//! The camera to use and the model the virtual camera is named after.

use std::sync::{Mutex, MutexGuard, PoisonError};

use capture::Choice;

use crate::store;

/// Held from reading a file to writing it back, since the window and the camera thread both do.
static CHANGING: Mutex<()> = Mutex::new(());

fn changing() -> MutexGuard<'static, ()> {
    CHANGING.lock().unwrap_or_else(PoisonError::into_inner)
}

fn read() -> String {
    store::read("camera.txt").unwrap_or_default()
}

/// Older files hold a bare name on the first line.
fn model_in(text: &str) -> &str {
    text.lines()
        .find_map(|l| l.strip_prefix("model="))
        .or_else(|| text.lines().next().filter(|l| !l.contains('=')))
        .unwrap_or("")
        .trim()
}

/// What camera.txt can hold of a model's name. It comes from the camera, so a line break in it
/// can't add lines of its own.
fn clean(model: &str) -> String {
    model
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_owned()
}

fn text(model: &str, choice: &Choice) -> String {
    format!("model={}\n{}", clean(model), choice.lines())
}

fn write(model: &str, choice: &Choice) -> bool {
    store::write("camera.txt", &text(model, choice))
}

const CONTROLS: &str = "controls.txt";
const RESET: &str = "reset";

/// The start of each of `choice`'s lines. The link tells two of the same webcam apart.
fn owner(choice: &Choice) -> String {
    let id = match choice {
        Choice::Video { link, .. } => link,
        Choice::Network(_) | Choice::Ptp { .. } => choice.label(),
    };
    format!("{}\t", clean(id).to_ascii_lowercase())
}

/// The start of the lines to read for `choice`. Another USB port changes a webcam's link, so one
/// with no lines of its own takes the newest from its model. A second webcam of the same model
/// starts out with them too.
fn filed(text: &str, choice: &Choice) -> String {
    let own = owner(choice);
    // The vendor and product, between the first two of these, on USB or PCI. Software cameras only
    // have what kind of device they are there, which says nothing about whose they are.
    let model = |link: &str| {
        let model = link.split('#').nth(1);
        let hardware = |m: &&str| m.starts_with("vid_") || m.starts_with("ven_");
        model.filter(hardware).map(str::to_owned)
    };
    if !matches!(choice, Choice::Video { .. }) || text.lines().any(|l| l.starts_with(&own)) {
        return own;
    }
    let Some(ours) = model(&own) else { return own };
    text.lines()
        .filter_map(|l| Some(l.split_once('\t')?.0))
        .rfind(|o| model(o).as_ref() == Some(&ours))
        .map_or(own, |o| format!("{o}\t"))
}

fn controls_in(text: &str, choice: &Choice) -> Vec<(u32, i64, bool)> {
    let owner = filed(text, choice);
    text.lines()
        .filter_map(|l| {
            let mut parts = l.strip_prefix(&owner)?.split('\t');
            let id = parts.next()?.parse().ok()?;
            let value = parts.next()?.parse().ok()?;
            Some((id, value, parts.next()? == "1"))
        })
        .collect()
}

/// Only `choice`'s own lines change, as the ones it was given can be another webcam's.
fn with_controls(text: &str, choice: &Choice, changed: &[(u32, i64, bool)]) -> String {
    let owner = owner(choice);
    let mut kept = controls_in(text, choice);
    kept.retain(|k| changed.iter().all(|c| c.0 != k.0));
    kept.extend(changed);
    let mut lines: Vec<String> = text
        .lines()
        .filter(|l| !l.starts_with(&owner))
        .map(str::to_owned)
        .collect();
    if kept.is_empty() {
        // So it doesn't go by another webcam's lines the next time.
        lines.push(owner.clone());
    }
    lines.extend(
        kept.iter()
            .map(|&(id, value, auto)| format!("{owner}{id}\t{value}\t{}", u8::from(auto))),
    );
    lines.iter().flat_map(|l| [l, "\n"]).collect()
}

/// The lines of a webcam at `from` moved to `to`, over any from the last time it was there.
fn with_moved(text: &str, from: &Choice, to: &Choice) -> String {
    let (from, to) = (owner(from), owner(to));
    let any = text.lines().any(|l| l.starts_with(&from));
    text.lines()
        .filter(|l| !(any && l.starts_with(&to)))
        .map(|l| {
            let rest = l.strip_prefix(&from);
            rest.map_or_else(|| format!("{l}\n"), |rest| format!("{to}{rest}\n"))
        })
        .collect()
}

/// Saves the link a webcam has in the port it was moved to, so a restart can't take another one
/// with its name for it.
pub(crate) fn follow(from: &Choice, to: &Choice) {
    let _changing = changing();
    write(model_in(&read()), to);
    if let Some(text) = store::read(CONTROLS) {
        store::write(CONTROLS, &with_moved(&text, from, to));
    }
}

/// What was last picked for each of the camera's own controls.
pub(crate) fn controls(choice: &Choice) -> Vec<(u32, i64, bool)> {
    controls_in(&store::read(CONTROLS).unwrap_or_default(), choice)
}

pub(crate) fn save_controls(choice: &Choice, changed: &[(u32, i64, bool)]) {
    let _changing = changing();
    let text = store::read(CONTROLS).unwrap_or_default();
    let text = with_controls(&text, choice, changed);
    store::write(CONTROLS, &text);
}

/// Trades each camera's saved controls for a mark to put them back. A webcam keeps its settings
/// itself, so forgetting them here would leave them on.
fn all_to_reset(text: &str) -> String {
    let mut owners: Vec<&str> = text
        .lines()
        .filter_map(|l| Some(l.split_once('\t')?.0))
        .collect();
    owners.sort_unstable();
    owners.dedup();
    owners.iter().flat_map(|o| [o, "\t", RESET, "\n"]).collect()
}

fn is_to_reset(text: &str, choice: &Choice) -> bool {
    let owner = filed(text, choice);
    text.lines().any(|l| l.strip_prefix(&owner) == Some(RESET))
}

pub(crate) fn reset_controls() {
    let _changing = changing();
    let text = store::read(CONTROLS).unwrap_or_default();
    store::write(CONTROLS, &all_to_reset(&text));
}

/// Whether Reset All Settings hasn't reached this camera yet. Saving its controls ends that.
pub(crate) fn needs_reset(choice: &Choice) -> bool {
    is_to_reset(&store::read(CONTROLS).unwrap_or_default(), choice)
}

pub(crate) fn load() -> Choice {
    Choice::read(&read())
}

pub(crate) fn save(choice: &Choice) {
    let _changing = changing();
    write(model_in(&read()), choice);
}

pub(crate) fn model() -> String {
    model_in(&read()).to_owned()
}

/// True if the file changed.
pub(crate) fn save_model(model: &str) -> bool {
    let _changing = changing();
    let old = read();
    model_in(&old) != clean(model) && store::write("camera.txt", &with_model(&old, model))
}

/// Only the model changes, so an address this Windows account can't read is still there for the
/// one that can.
fn with_model(old: &str, model: &str) -> String {
    let rest = old
        .lines()
        .filter(|l| l.contains('=') && !l.starts_with("model="));
    std::iter::once(format!("model={}\n", clean(model)))
        .chain(rest.map(|l| format!("{l}\n")))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_webcam_keeps_its_own_controls() {
        let cam = |link: &str| Choice::Video {
            link: link.into(),
            name: "USB Camera".into(),
        };
        let (a, b) = (cam("usb#A"), cam("usb#B"));
        let text = with_controls("", &a, &[(1, 5, false), (516, -6, true)]);
        let text = with_controls(&text, &b, &[(1, 9, false)]);
        let text = with_controls(&text, &a, &[(1, 7, false)]);
        assert_eq!(controls_in(&text, &a), [(516, -6, true), (1, 7, false)]);
        assert_eq!(controls_in(&text, &b), [(1, 9, false)]);
        assert_eq!(controls_in("usb#a\tx\t1\t0\nusb#a", &a), []);
        assert!(!is_to_reset(&text, &a));
        let text = all_to_reset(&text);
        assert_eq!(text, "usb#a\treset\nusb#b\treset\n");
        assert_eq!(all_to_reset(&text), text);
        assert_eq!(controls_in(&text, &a), []);
        let text = with_controls(&text, &a, &[]);
        assert!(!is_to_reset(&text, &a) && is_to_reset(&text, &b));
    }

    #[test]
    fn a_webcam_in_another_port_keeps_its_controls() {
        let cam = |link: &str| Choice::Video {
            link: link.into(),
            name: "USB Camera".into(),
        };
        let first = cam("usb#Vid_1#a");
        let text = with_controls("", &first, &[(1, 5, false)]);
        let text = with_controls(&text, &cam("usb#Vid_2#a"), &[(1, 9, false)]);
        let moved = cam("usb#VID_1#b");
        assert_eq!(controls_in(&text, &moved), [(1, 5, false)]);
        let changed = [(1, 6, false), (2, 7, true)];
        let text = with_controls(&text, &moved, &changed);
        assert_eq!(controls_in(&text, &first), [(1, 5, false)], "a twin's");
        let third = cam("usb#vid_1#c");
        assert_eq!(controls_in(&text, &third), [(1, 6, false), (2, 7, true)]);
        assert_eq!(controls_in(&text, &cam("usb#vid_3#a")), []);
        assert!(is_to_reset(&all_to_reset(&text), &third));

        let back = with_moved(&text, &moved, &first);
        assert_eq!(controls_in(&back, &first), changed);
        assert!(!back.contains("vid_1#b"));
        assert_eq!(with_moved(&back, &moved, &first), back, "nothing to move");
        let text = with_controls(&all_to_reset(&text), &first, &[]);
        assert!(!is_to_reset(&text, &first) && is_to_reset(&text, &moved));
    }

    #[test]
    fn software_cameras_do_not_share_controls() {
        let cam = |id: &str| Choice::Video {
            link: format!(r"\\?\swd#vcamdevapi#{id}"),
            name: "Phone".into(),
        };
        let text = with_controls("", &cam("a"), &[(1, 5, false)]);
        assert_eq!(controls_in(&text, &cam("a")), [(1, 5, false)]);
        assert_eq!(controls_in(&text, &cam("b")), []);
        let card = |slot: &str| Choice::Video {
            link: format!(r"\\?\pci#ven_1cd7&dev_0010#{slot}"),
            name: "Capture Card".into(),
        };
        let text = with_controls("", &card("4&1"), &[(1, 5, false)]);
        assert_eq!(controls_in(&text, &card("4&2")), [(1, 5, false)]);
    }

    #[test]
    fn a_new_model_leaves_the_camera_alone() {
        let old = "model=A\ncamera=network\naddress=00ff\n";
        assert_eq!(
            with_model(old, "B"),
            "model=B\ncamera=network\naddress=00ff\n"
        );
        assert_eq!(with_model("Canon EOS REBEL T3\n", "B"), "model=B\n");
    }

    #[test]
    fn keeps_the_model_and_the_choice_apart() {
        assert_eq!(model_in(""), "");
        assert_eq!(model_in("Canon EOS REBEL T3\n"), "Canon EOS REBEL T3");
        assert_eq!(Choice::read("Canon EOS REBEL T3\n"), Choice::default());
        let webcam = Choice::Video {
            link: r"\?\usb#vid_30c9&pid_00ac".into(),
            name: "Integrated Camera".into(),
        };
        let t = text("Canon EOS REBEL T3", &webcam);
        assert_eq!(model_in(&t), "Canon EOS REBEL T3");
        assert_eq!(Choice::read(&t), webcam);
        assert_eq!(model_in("camera=canon\ndevice=\n"), "");
    }
}

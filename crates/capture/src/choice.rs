//! Which camera Viewfinder uses, kept as `key=value` lines.

use std::sync::{Mutex, MutexGuard, PoisonError};

use crate::Address;

/// The webcam last opened, and the ones known to be others.
struct Known {
    opened: String,
    /// The links, in lower case, that were plugged in at the same time as it. They're kept after
    /// one is unplugged, as it can come back once this one is gone.
    others: Vec<String>,
    moved_alone: bool,
}

static KNOWN: Mutex<Known> = Mutex::new(Known {
    opened: String::new(),
    others: Vec::new(),
    moved_alone: false,
});

fn known() -> MutexGuard<'static, Known> {
    KNOWN.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Known {
    fn has(&self, link: &str) -> bool {
        self.others.iter().any(|o| o.eq_ignore_ascii_case(link))
    }

    fn add(&mut self, link: &str) {
        if !link.is_empty() && !link.eq_ignore_ascii_case(&self.opened) && !self.has(link) {
            self.others.push(link.to_ascii_lowercase());
        }
    }
}

/// Notes that `choice` was opened out of `found`.
pub(crate) fn note_opened(choice: &Choice, found: &[Choice]) {
    let mut known = known();
    let link = choice.link();
    let there = |o: &String| found.iter().any(|c| c.link().eq_ignore_ascii_case(o));
    let new = found
        .iter()
        .filter(|c| c.label() == choice.label() && !known.has(c.link()));
    known.moved_alone = new.count() == 1 && known.others.iter().all(there);
    let last = std::mem::replace(&mut known.opened, link.to_owned());
    if known.has(link) {
        // This one was beside the last, so the last is another webcam too.
        known.others.retain(|o| !o.eq_ignore_ascii_case(link));
        known.add(&last);
    }
    for c in found {
        known.add(c.link());
    }
}

/// The link of the webcam last opened, or nothing before the first one.
#[must_use]
pub fn opened() -> String {
    known().opened.clone()
}

/// Whether the webcam last opened was the only new one with its name, while all the others were
/// where they had been. When several move at once, nothing tells which is which.
#[must_use]
pub fn moved_alone() -> bool {
    known().moved_alone
}

/// Notes what in `found` was plugged in since `opened` was opened, if it's still the last one
/// that was.
pub fn look_beside(opened: &str, found: &[Choice]) {
    let mut known = known();
    // Once it's gone, it could be back already under another link.
    let there = found.iter().any(|c| c.link().eq_ignore_ascii_case(opened));
    if !opened.is_empty() && there && known.opened == opened {
        for c in found {
            known.add(c.link());
        }
    }
}

/// A camera maker whose bodies stream over PTP.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Vendor {
    /// Canon EOS.
    Canon,
    /// Nikon.
    Nikon,
    /// Sony.
    Sony,
    /// Fujifilm.
    Fuji,
    /// Panasonic Lumix.
    Panasonic,
    /// Olympus and OM System.
    Olympus,
    /// Sigma.
    Sigma,
}

impl Vendor {
    const ALL: [Self; 7] = [
        Self::Canon,
        Self::Nikon,
        Self::Sony,
        Self::Fuji,
        Self::Panasonic,
        Self::Olympus,
        Self::Sigma,
    ];

    /// The USB vendor ids as they appear in a device path.
    const fn vids(self) -> &'static [&'static str] {
        match self {
            Self::Canon => &["vid_04a9"],
            Self::Nikon => &["vid_04b0"],
            Self::Sony => &["vid_054c"],
            Self::Fuji => &["vid_04cb"],
            Self::Panasonic => &["vid_04da"],
            Self::Olympus => &["vid_07b4", "vid_33a2"],
            Self::Sigma => &["vid_1003"],
        }
    }

    /// The maker whose USB vendor id is in `path`.
    #[must_use]
    pub fn of(path: &str) -> Option<Self> {
        let path = path.to_ascii_lowercase();
        Self::ALL
            .into_iter()
            .find(|v| v.vids().iter().any(|id| path.contains(id)))
    }

    const fn key(self) -> &'static str {
        match self {
            Self::Canon => "canon",
            Self::Nikon => "nikon",
            Self::Sony => "sony",
            Self::Fuji => "fujifilm",
            Self::Panasonic => "panasonic",
            Self::Olympus => "olympus",
            Self::Sigma => "sigma",
        }
    }

    const fn name(self) -> &'static str {
        match self {
            Self::Canon => "Canon EOS",
            Self::Nikon => "Nikon",
            Self::Sony => "Sony",
            Self::Fuji => "Fujifilm",
            Self::Panasonic => "Panasonic",
            Self::Olympus => "Olympus",
            Self::Sigma => "Sigma",
        }
    }
}

/// One camera, named so it's found again after a replug or restart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Choice {
    /// A body on PTP. An empty `model` takes any body from `vendor`.
    Ptp {
        /// The maker.
        vendor: Vendor,
        /// The body's name in Windows, such as "Canon EOS REBEL T3".
        model: String,
    },
    /// A webcam or capture card, by `link`, or by `name` when another USB port changed the link.
    Video {
        /// The device interface path.
        link: String,
        /// Its friendly name.
        name: String,
    },
    /// A camera on the network.
    Network(Address),
}

impl Default for Choice {
    fn default() -> Self {
        Self::Ptp {
            vendor: Vendor::Canon,
            model: String::new(),
        }
    }
}

impl Choice {
    /// Reads the choice back. Anything missing or unknown gives the Canon.
    #[must_use]
    pub fn read(text: &str) -> Self {
        let (mut kind, mut device, mut link, mut address) = ("", "", "", "");
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            match key.trim() {
                "camera" => kind = value.trim(),
                "device" => device = value.trim(),
                "link" => link = value.trim(),
                "address" => address = value.trim(),
                _ => {}
            }
        }
        if kind == "webcam" && !(link.is_empty() && device.is_empty()) {
            return Self::Video {
                link: link.into(),
                name: device.into(),
            };
        }
        if kind == "network" {
            // Another Windows account's address can't be read, and that's no reason to open the
            // Canon.
            return Self::Network(Address::unsealed(address).unwrap_or_else(Address::lost));
        }
        Vendor::ALL
            .into_iter()
            .find(|v| v.key() == kind)
            .map_or_else(Self::default, |vendor| Self::Ptp {
                vendor,
                model: device.into(),
            })
    }

    /// The lines [`Choice::read`] reads back.
    #[must_use]
    pub fn lines(&self) -> String {
        // The names come from the device, so a line break in one can't add lines of its own.
        let clean = |s: &str| s.replace(char::is_control, "");
        match self {
            Self::Ptp { vendor, model } => {
                format!("camera={}\ndevice={}\n", vendor.key(), clean(model))
            }
            Self::Video { link, name } => format!(
                "camera=webcam\ndevice={}\nlink={}\n",
                clean(name),
                clean(link)
            ),
            Self::Network(address) => {
                let address = address.sealed().unwrap_or_default();
                format!("camera=network\naddress={address}\n")
            }
        }
    }

    /// The name to show for it.
    #[must_use]
    pub fn label(&self) -> &str {
        match self {
            Self::Ptp { vendor, model } if model.is_empty() => vendor.name(),
            Self::Ptp { model: name, .. } | Self::Video { name, .. } => name,
            Self::Network(address) if address.host().is_empty() => "Network Camera",
            Self::Network(address) => address.host(),
        }
    }

    /// Where this camera is in `found`. A webcam's link wins over its name, which finds it again
    /// in another port. One that was plugged in beside it is another camera with the same name.
    #[must_use]
    pub fn find(&self, found: &[Self]) -> Option<usize> {
        match self {
            Self::Ptp { vendor, model } => found.iter().position(|c| {
                matches!(c, Self::Ptp { vendor: v, model: m }
                    if v == vendor && (model.is_empty() || m == model))
            }),
            Self::Video { link, name } => found
                .iter()
                .position(
                    |c| matches!(c, Self::Video { link: l, .. } if l.eq_ignore_ascii_case(link)),
                )
                .or_else(|| {
                    // Only DirectShow's own ids start this way.
                    let own = |l: &str| l.starts_with("@device");
                    let known = known();
                    // The list was made for the opened one, which is a twin to all of the others.
                    let twin = |l: &str| {
                        known.has(l) || known.has(link) && l.eq_ignore_ascii_case(&known.opened)
                    };
                    found.iter().position(|c| {
                        matches!(c, Self::Video { link: l, name: n }
                            if !name.is_empty()
                                && n == name
                                && (link.is_empty() || own(l) == own(link))
                                && !twin(l))
                    })
                }),
            Self::Network(_) => None,
        }
    }

    pub(crate) fn link(&self) -> &str {
        match self {
            Self::Video { link, .. } => link,
            Self::Ptp { .. } | Self::Network(_) => "",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ptp(vendor: Vendor, model: &str) -> Choice {
        Choice::Ptp {
            vendor,
            model: model.into(),
        }
    }

    fn video(link: &str, name: &str) -> Choice {
        Choice::Video {
            link: link.into(),
            name: name.into(),
        }
    }

    #[test]
    fn no_file_means_the_canon() {
        assert_eq!(Choice::read(""), Choice::default());
        assert_eq!(Choice::read("Canon EOS REBEL T3\n"), Choice::default());
        assert_eq!(Choice::read("camera=polaroid\n"), Choice::default());
        assert_eq!(Choice::read("camera=webcam\n"), Choice::default());
        assert_eq!(Choice::default().label(), "Canon EOS");
    }

    #[test]
    fn reads_back_what_it_writes() {
        let link =
            r"\\?\usb#vid_30c9&pid_00ac&mi_00#6&1#{e5323777-f976-4f5b-9b55-b94699c46e44}\global";
        for c in [
            Choice::default(),
            ptp(Vendor::Nikon, "D3300"),
            ptp(Vendor::Sony, "ILCE-6400"),
            ptp(Vendor::Olympus, "OM-1"),
            video(link, "Integrated Camera"),
            Choice::Network(Address::parse("rtsp://bob:pw@cam/live").unwrap()),
        ] {
            let text = format!("model=Canon EOS REBEL T3\n{}", c.lines());
            assert_eq!(Choice::read(&text), c);
        }
    }

    #[test]
    fn a_webcam_that_drops_out_is_not_swapped_for_its_twin() {
        let (a, b) = (video("a", "Cam"), video("b", "Cam"));
        note_opened(&a, &[b.clone(), a.clone()]);
        let left = std::slice::from_ref(&b);
        assert_eq!(a.find(left), None, "only its twin is left");
        let moved = [b.clone(), video("c", "Cam")];
        assert_eq!(a.find(&moved), Some(1), "back in another port");
        assert_eq!(b.find(&moved), Some(0), "the twin can still be picked");
        let first = std::slice::from_ref(&a);
        assert_eq!(b.find(first), None, "the open one isn't its twin");
        let d = video("D", "Cam");
        look_beside("a", &[a.clone(), b.clone(), d.clone()]);
        look_beside("a", first);
        assert_eq!(a.find(left), None, "unplugged for a while");
        assert_eq!(a.find(std::slice::from_ref(&d)), None, "plugged in since");
        assert_eq!(b.find(first), None, "nor the other way around");
        let c = video("c", "Cam");
        note_opened(&c, &[b.clone(), c.clone()]);
        assert!(!moved_alone(), "D could be back there");
        note_opened(&c, &[b.clone(), d, c.clone()]);
        assert!(moved_alone());
        assert_eq!(a.find(left), None, "gone from the port it moved to");
        let dock = [video("e", "Cam"), video("f", "Cam")];
        note_opened(&video("e", "Cam"), &dock);
        assert!(!moved_alone(), "they all moved");
        note_opened(&b, left);
        assert_eq!(b.find(&dock), None, "the one open before it");
        let card = video("@device:sw:x", "Card");
        assert_eq!(card.find(&[video("d", "Card")]), None, "a webcam's name");
        assert_eq!(video("", "Card").find(std::slice::from_ref(&card)), Some(0));
    }

    #[test]
    fn what_cannot_be_read_back_opens_nothing_else() {
        let lost = Choice::read("camera=network\naddress=00ff\n");
        assert_eq!(lost.label(), "Network Camera");
        let odd = video("x\ncamera=canon", "Cam\r\ncamera=canon");
        assert_eq!(
            Choice::read(&odd.lines()),
            video("xcamera=canon", "Camcamera=canon")
        );
    }

    #[test]
    fn finds_by_name_or_link() {
        let found = [
            ptp(Vendor::Canon, "Canon EOS REBEL T3"),
            ptp(Vendor::Nikon, "D3300"),
            video("link-a", "USB Camera"),
            video("LINK-B", "USB Camera"),
        ];
        let at = |c: &Choice| {
            c.find(&found)
                .and_then(|i| found.get(i))
                .map(|f| f.label().to_owned())
        };
        assert_eq!(
            at(&Choice::default()).as_deref(),
            Some("Canon EOS REBEL T3")
        );
        assert_eq!(at(&ptp(Vendor::Nikon, "D3300")).as_deref(), Some("D3300"));
        assert_eq!(at(&ptp(Vendor::Nikon, "D750")), None);
        assert_eq!(at(&ptp(Vendor::Sony, "")), None);
        assert_eq!(
            video("link-b", "USB Camera").find(&found),
            Some(3),
            "the link picks out one of two webcams with the same name"
        );
        assert_eq!(
            video("moved", "USB Camera").find(&found),
            Some(2),
            "a moved webcam is found by its name"
        );
        assert_eq!(video("moved", "").find(&found), None);
    }
}

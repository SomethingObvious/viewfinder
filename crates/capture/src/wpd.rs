//! PTP bodies through the `canon` crate's WPD transport, and the list of every camera.

use canon::wpd::{Wpd, device_ids, device_type, friendly_name};

use crate::maker::{Body, Maker};
use crate::nikon::Nikon;
use crate::ptp::Transport;
use crate::sony::Sony;
use crate::{Choice, Error, Mta, Network, Result, Source, Vendor};

fn wpd_err(e: &windows_core::Error) -> Error {
    if canon::disconnected(e) {
        Error::Disconnected
    } else {
        Error::Failed(format!("WPD failed ({e})"))
    }
}

#[derive(Debug)]
struct Device {
    wpd: Wpd,
    _mta: Mta,
}

impl Transport for Device {
    fn call(&mut self, op: u16, params: &[u32]) -> Result<u16> {
        self.wpd.call(op, params).map_err(|e| wpd_err(&e))
    }

    fn read(&mut self, op: u16, params: &[u32], out: &mut Vec<u8>) -> Result<u16> {
        self.wpd.read(op, params, out).map_err(|e| wpd_err(&e))
    }

    fn write(&mut self, op: u16, params: &[u32], data: &[u8]) -> Result<u16> {
        self.wpd.write(op, params, data).map_err(|e| wpd_err(&e))
    }
}

/// `WPD_DEVICE_TYPE_GENERIC`, `CAMERA`, and `VIDEO`, one of which every maker's driver gives.
const CAMERAS: [u32; 3] = [0, 1, 4];

fn bodies() -> Result<Vec<(String, Choice)>> {
    let _mta = Mta::enter()?;
    let ids = device_ids().map_err(|e| wpd_err(&e))?;
    Ok(ids
        .into_iter()
        .filter_map(|id| {
            let vendor = Vendor::of(&id)?;
            // Sony phones share the cameras' USB vendor id, but their drivers say they're phones. A
            // music player can call itself generic like a camera does, and one too many in the list
            // is better than a camera missing from it.
            if device_type(&id).is_some_and(|t| !CAMERAS.contains(&t)) {
                return None;
            }
            let model = friendly_name(&id).ok()?;
            Some((id, Choice::Ptp { vendor, model }))
        })
        .collect())
}

/// The WPD `PnP` id of the PTP body `choice` names, if it's plugged in and on.
#[must_use]
pub fn ptp_id(choice: &Choice) -> Option<String> {
    let mut bodies = bodies().ok()?;
    let found: Vec<Choice> = bodies.iter().map(|b| b.1.clone()).collect();
    let at = choice.find(&found)?;
    Some(bodies.swap_remove(at).0)
}

/// Every camera Viewfinder could use, PTP bodies first.
#[must_use]
pub fn list() -> Vec<Choice> {
    let mut all: Vec<Choice> = bodies()
        .unwrap_or_default()
        .into_iter()
        .map(|b| b.1)
        .collect();
    all.extend(crate::mf::choices().unwrap_or_default());
    all.extend(crate::dshow::choices().unwrap_or_default());
    all
}

fn open_video(choice: &Choice) -> Result<Box<dyn Source>> {
    let webcams = crate::mf::choices();
    let mut found = webcams.clone().unwrap_or_default();
    let split = found.len();
    found.extend(crate::dshow::choices().unwrap_or_default());
    let Some((at, there)) = choice.find(&found).and_then(|i| Some((i, found.get(i)?))) else {
        return Err(webcams.err().unwrap_or(Error::NotFound));
    };
    let opened: Box<dyn Source> = if at < split {
        Box::new(crate::mf::open_choice(there)?)
    } else {
        Box::new(crate::dshow::open_choice(there)?)
    };
    crate::choice::note_opened(there, &found);
    Ok(opened)
}

/// Opens the camera `choice` names and nothing else.
/// # Errors
/// Fails when the camera is missing, has no USB live view, or refuses.
pub fn open(choice: &Choice) -> Result<Box<dyn Source>> {
    let vendor = match choice {
        Choice::Video { .. } => return open_video(choice),
        Choice::Network(address) => return Ok(Box::new(Network::open(address)?)),
        Choice::Ptp { vendor, .. } => *vendor,
    };
    let mta = Mta::enter()?;
    let id = ptp_id(choice).ok_or(Error::NotFound)?;
    if vendor == Vendor::Canon {
        match canon::Camera::open_at(&id) {
            Err(e) if e.no_live_view() => {}
            opened => return Ok(Box::new(opened?)),
        }
    }
    let device = Device {
        wpd: Wpd::open(&id).map_err(|e| wpd_err(&e))?,
        _mta: mta,
    };
    let maker = match vendor {
        Vendor::Nikon => return Ok(Box::new(Nikon::open(device)?)),
        Vendor::Sony => return Ok(Box::new(Sony::open(device)?)),
        Vendor::Canon => Maker::PowerShot,
        Vendor::Fuji => Maker::Fuji,
        Vendor::Panasonic => Maker::Panasonic,
        Vendor::Olympus => Maker::Olympus,
        Vendor::Sigma => Maker::Sigma,
    };
    Ok(Box::new(Body::open(device, maker)?))
}

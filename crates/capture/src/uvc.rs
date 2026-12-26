//! A webcam's own settings, which Media Foundation sources and `DirectShow` filters both offer.

use windows::Win32::Media::DirectShow::{IAMCameraControl, IAMVideoProcAmp};
use windows_core::{IUnknown, Interface};

use crate::{Control, Error, Range, Result};

const AUTO: i32 = 1;
const MANUAL: i32 = 2;
/// A `VideoProcAmp` property's id here is this plus its number, and a `CameraControl` one's is
/// `LENS` plus its number.
const IMAGE: u32 = 0x100;
const LENS: u32 = 0x200;

/// Windows' numbers for each setting. Power line frequency has no name in `DirectShow`, but the
/// USB driver answers to its kernel streaming number.
const NAMES: [(u32, &str); 18] = [
    (LENS + 4, "Exposure"),
    (IMAGE + 9, "Gain"),
    (LENS + 5, "Iris"),
    (LENS + 6, "Focus"),
    (LENS + 3, "Optical Zoom"),
    (LENS, "Pan"),
    (LENS + 1, "Tilt"),
    (LENS + 2, "Roll"),
    (IMAGE, "Brightness"),
    (IMAGE + 1, "Contrast"),
    (IMAGE + 7, "White Balance"),
    (IMAGE + 3, "Saturation"),
    (IMAGE + 2, "Hue"),
    (IMAGE + 4, "Sharpness"),
    (IMAGE + 5, "Gamma"),
    (IMAGE + 8, "Backlight Compensation"),
    (IMAGE + 6, "Colour"),
    (POWER_LINE, "Flicker Reduction"),
];
const POWER_LINE: u32 = IMAGE + 13;

/// Both interfaces have the same three calls, so one call goes to whichever `id` names.
macro_rules! on {
    ($device:expr, $id:expr, $call:ident($($arg:expr),*)) => {
        if $id >= LENS {
            $device
                .cast::<IAMCameraControl>()
                .and_then(|c| c.$call(($id - LENS).cast_signed(), $($arg),*))
        } else {
            $device
                .cast::<IAMVideoProcAmp>()
                .and_then(|c| c.$call(($id - IMAGE).cast_signed(), $($arg),*))
        }
    };
}

#[expect(unsafe_code, reason = "reading a setting is a COM call")]
fn read(device: &IUnknown, id: u32, name: &'static str) -> Option<Control> {
    let (mut min, mut max, mut step, mut default, mut can) = (0, 0, 0, 0, 0);
    let (mut value, mut flags) = (0, 0);
    // SAFETY: every out slot is a live local.
    unsafe {
        on!(
            device,
            id,
            GetRange(
                &raw mut min,
                &raw mut max,
                &raw mut step,
                &raw mut default,
                &raw mut can
            )
        )
        .and_then(|()| on!(device, id, Get(&raw mut value, &raw mut flags)))
    }
    .ok()?;
    if min >= max {
        return None;
    }
    let range = match id {
        POWER_LINE => Range::List(
            [(0, "Off"), (1, "50 Hz"), (2, "60 Hz"), (3, "Automatic")]
                .into_iter()
                .filter(|(v, _)| (min..=max).contains(v))
                .map(|(v, word)| (v.into(), word.into()))
                .collect(),
        ),
        _ if (min, max) == (0, 1) => Range::List(vec![(0, "Off".into()), (1, "On".into())]),
        _ => Range::Span {
            min: min.into(),
            max: max.into(),
            step: step.max(1).into(),
        },
    };
    Some(Control {
        id,
        name,
        value: value.into(),
        default: Some(default.into()),
        range,
        auto: (can & AUTO != 0).then_some(flags & AUTO != 0),
    })
}

/// Every setting the device answers for.
pub(crate) fn controls(device: &IUnknown) -> Vec<Control> {
    NAMES
        .iter()
        .filter_map(|&(id, name)| read(device, id, name))
        .collect()
}

/// The step nearest to `value`, as some webcams refuse anything between two.
fn on_step(value: i64, min: i64, max: i64, step: i64) -> i64 {
    let step = step.max(1);
    let steps = (value.clamp(min, max) - min + step.div_euclid(2)).div_euclid(step);
    min + steps.min((max - min).div_euclid(step)) * step
}

#[expect(unsafe_code, reason = "changing a setting is a COM call")]
pub(crate) fn set(device: &IUnknown, id: u32, value: i64, auto: bool) -> Result<()> {
    let known = NAMES.iter().find(|n| n.0 == id);
    let Some(now) = known.and_then(|&(id, name)| read(device, id, name)) else {
        return Ok(());
    };
    let value = match now.range {
        Range::Span { min, max, step } => on_step(value, min, max, step),
        Range::List(_) => value,
    };
    let flags = if auto { AUTO } else { MANUAL };
    let value = i32::try_from(if auto { now.value } else { value }).unwrap_or_default();
    // SAFETY: takes plain numbers.
    unsafe { on!(device, id, Set(value, flags)) }.map_err(|e| {
        Error::Failed(format!(
            "the camera refused {} {value} ({e})",
            known.map_or("", |n| n.1)
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::on_step;

    #[test]
    fn values_land_on_a_step() {
        let kelvin = |v| on_step(v, 2800, 6550, 100);
        assert_eq!([0, 4237, 4250, 9999].map(kelvin), [2800, 4200, 4300, 6500]);
        assert_eq!(on_step(-6, -11, -2, 1), -6);
    }
}

//! Exposure settings through the properties every PTP camera describes the same way.

use crate::ptp::{OP_SET_DEVICE_PROP_VALUE, RC_OK, Reader, Transport, check, patiently};
use crate::{Control, Error, Range, Result};

const OP_GET_DEVICE_PROP_DESC: u16 = 0x1014;
const SHUTTER: u16 = 0x500D;
const APERTURE: u16 = 0x5007;
const ISO: u16 = 0x500F;
const WHITE_BALANCE: u16 = 0x5005;
const COMPENSATION: u16 = 0x5010;

/// A body can still be busy with the last change when the next one comes.
const TRIES: u32 = 5;

const NAMES: [(u16, &str); 5] = [
    (SHUTTER, "Shutter Speed"),
    (APERTURE, "Aperture"),
    (ISO, "ISO"),
    (WHITE_BALANCE, "White Balance"),
    (COMPENSATION, "Exposure Compensation"),
];

/// A property's current value and the list it can be set to.
#[derive(Debug, PartialEq, Eq)]
struct Desc {
    kind: u16,
    now: i64,
    values: Vec<i64>,
}

/// PTP numbers its integer types 1 to 6, signed then unsigned, in 1, 2, and 4 bytes.
const fn width(kind: u16) -> Option<usize> {
    match kind {
        1 | 2 => Some(1),
        3 | 4 => Some(2),
        5 | 6 => Some(4),
        _ => None,
    }
}

fn number(r: &mut Reader<'_>, kind: u16) -> Option<i64> {
    let b = r.take(width(kind)?)?;
    let v = b.iter().rev().fold(0, |v, &x| (v << 8) | i64::from(x));
    let sign = 1_i64 << (b.len() * 8 - 1);
    Some(if kind & 1 == 1 && v & sign != 0 {
        v - sign * 2
    } else {
        v
    })
}

/// Parses a `GetDevicePropDesc` dataset, or `None` when the property is read only, holds
/// something other than a number, or can't be listed.
fn parse(d: &[u8]) -> Option<Desc> {
    const ENUMERATION: u8 = 2;
    let mut r = Reader { d };
    r.take(2)?;
    let kind = u16::from_le_bytes(r.take(2)?.try_into().ok()?);
    let writable = *r.take(1)?.first()? == 1;
    number(&mut r, kind)?;
    let now = number(&mut r, kind)?;
    if !writable || *r.take(1)?.first()? != ENUMERATION {
        return None;
    }
    let n = u16::from_le_bytes(r.take(2)?.try_into().ok()?);
    let values = (0..n).map_while(|_| number(&mut r, kind)).collect();
    Some(Desc { kind, now, values })
}

/// The shutter speeds on Fujifilm's dials, as fractions of a second and then in seconds.
const FRACTIONS: [u32; 42] = [
    32_000, 25_000, 20_000, 16_000, 13_000, 10_000, 8000, 6400, 5000, 4000, 3200, 2500, 2000, 1600,
    1250, 1000, 800, 640, 500, 400, 320, 250, 200, 160, 125, 100, 80, 60, 50, 40, 30, 25, 20, 15,
    13, 10, 8, 6, 5, 4, 3, 2,
];
const SECONDS: [f64; 22] = [
    0.4, 0.6, 0.8, 1.0, 1.3, 1.6, 2.0, 2.5, 3.0, 4.0, 5.0, 6.0, 8.0, 10.0, 13.0, 15.0, 20.0, 25.0,
    30.0, 40.0, 50.0, 60.0,
];

/// Fujifilm gives millionths of a second, a little off the speed on the dial, and counts whole
/// minutes up from 64,000,000 in thirties.
fn fuji_shutter(v: i64) -> Option<String> {
    if let Some(i) = [30, 60, 90, 120, 150, 180]
        .iter()
        .position(|m| v == 64_000_000 + m)
    {
        return [2, 4, 8, 15, 30, 60].get(i).map(|m| format!("{m} min"));
    }
    let seconds = v as f64 / 1e6;
    let near = |marked: f64| (seconds / marked - 1.0).abs() < 0.08;
    let fraction = FRACTIONS.iter().find(|&&f| near(1.0 / f64::from(f)));
    let whole = SECONDS.iter().find(|&&s| near(s));
    whole
        .map(|s| format!("{s} s"))
        .or_else(|| fraction.map(|f| format!("1/{f} s")))
}

/// The words for a value, or `None` for one only the maker knows.
fn label(prop: u16, v: i64, fuji: bool) -> Option<String> {
    match prop {
        SHUTTER if fuji => fuji_shutter(v),
        // Bodies drop the fraction, and 1.25 and 2.5 are the speeds these stand for.
        SHUTTER if v == 1 => Some("1/8000 s".into()),
        SHUTTER if v == 2 => Some("1/4000 s".into()),
        // In ten thousandths of a second.
        SHUTTER if (1..3500).contains(&v) => {
            let exact = 10_000.0 / v as f64;
            // Whole ten thousandths put the fast ones off the speed on the dial.
            let marked = FRACTIONS
                .iter()
                .map(|&f| f64::from(f))
                .find(|f| (exact / f - 1.0).abs() < 0.08);
            Some(format!("1/{} s", marked.unwrap_or(exact).round()))
        }
        SHUTTER if (3500..36_000_000).contains(&v) => {
            Some(format!("{} s", (v as f64 / 1000.0).round() / 10.0))
        }
        APERTURE if (50..12_800).contains(&v) => Some(format!("f/{}", v as f64 / 100.0)),
        // A 16 bit body gives 65535 for its own choice.
        ISO if (1..10_000_000).contains(&v) && v != 0xFFFF => Some(v.to_string()),
        WHITE_BALANCE => {
            let word = match v {
                1 => "Manual",
                2 => "Automatic",
                3 => "One Push",
                4 => "Daylight",
                5 => "Fluorescent",
                6 => "Tungsten",
                7 => "Flash",
                _ => return None,
            };
            Some(word.into())
        }
        COMPENSATION if v.abs() <= 10_000 => {
            Some(format!("{:+.1} EV", v as f64 / 1000.0).replace("+0.0", "0"))
        }
        _ => None,
    }
}

fn read<T: Transport>(t: &mut T, prop: u16) -> Option<Desc> {
    let mut buf = Vec::new();
    let code = patiently(TRIES, || {
        t.read(OP_GET_DEVICE_PROP_DESC, &[prop.into()], &mut buf)
    });
    (code == Ok(RC_OK)).then(|| parse(&buf)).flatten()
}

/// The exposure settings in `props` the body lets a computer change right now.
pub(crate) fn controls<T: Transport>(t: &mut T, props: &[u16], fuji: bool) -> Vec<Control> {
    NAMES
        .iter()
        // Many Fujifilm bodies take these without listing them.
        .filter(|(prop, _)| fuji || props.contains(prop))
        .filter_map(|&(prop, name)| {
            let desc = read(t, prop)?;
            let mut list: Vec<(i64, String)> = desc
                .values
                .iter()
                .filter_map(|&v| Some((v, label(prop, v, fuji)?)))
                .collect();
            // Fast shutter speeds round to the same number.
            list.dedup_by(|a, b| a.1 == b.1);
            (list.len() > 1).then_some(Control {
                id: prop.into(),
                name,
                value: desc.now,
                default: None,
                range: Range::List(list),
                auto: None,
            })
        })
        .collect()
}

/// Writes one of [`controls`], and passes over a value the body doesn't take right now.
pub(crate) fn set<T: Transport>(t: &mut T, id: u32, value: i64) -> Result<()> {
    let Some(prop) = NAMES.iter().map(|n| n.0).find(|&p| u32::from(p) == id) else {
        return Ok(());
    };
    let Some(desc) = read(t, prop).filter(|d| d.values.contains(&value)) else {
        return Err(Error::Failed(format!(
            "property 0x{prop:04X} doesn't take {value} right now"
        )));
    };
    let bytes = value.to_le_bytes();
    let data = bytes.get(..width(desc.kind).unwrap_or(0)).unwrap_or(&[]);
    let code = patiently(TRIES, || t.write(OP_SET_DEVICE_PROP_VALUE, &[id], data))?;
    check(OP_SET_DEVICE_PROP_VALUE, code)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ptp::RC_DEVICE_BUSY;
    use crate::ptp::tests::{Script, step};

    fn desc(prop: u16, kind: u16, writable: bool, now: i64, values: &[i64]) -> Vec<u8> {
        let n = width(kind).unwrap();
        let mut d = prop.to_le_bytes().to_vec();
        d.extend(kind.to_le_bytes());
        d.push(u8::from(writable));
        for _ in 0..2 {
            d.extend(now.to_le_bytes().iter().take(n));
        }
        d.push(2);
        d.extend((values.len() as u16).to_le_bytes());
        for v in values {
            d.extend(v.to_le_bytes().iter().take(n));
        }
        d
    }

    #[test]
    fn lists_what_can_change_and_writes_it_back() {
        let iso = desc(ISO, 4, true, 400, &[100, 400, 51_200, 0xFFFF]);
        let bias = desc(COMPENSATION, 3, true, -333, &[-333, 0, 1000]);
        let locked = desc(APERTURE, 4, false, 280, &[280, 400]);
        let mut t = Script::new([
            step(OP_GET_DEVICE_PROP_DESC, &[APERTURE.into()], RC_OK).reply(&locked),
            step(OP_GET_DEVICE_PROP_DESC, &[ISO.into()], RC_OK).reply(&iso),
            step(OP_GET_DEVICE_PROP_DESC, &[COMPENSATION.into()], RC_OK).reply(&bias),
            step(OP_GET_DEVICE_PROP_DESC, &[COMPENSATION.into()], RC_OK).reply(&bias),
            step(
                OP_SET_DEVICE_PROP_VALUE,
                &[COMPENSATION.into()],
                RC_DEVICE_BUSY,
            )
            .sent(&[0xB3, 0xFE]),
            step(OP_SET_DEVICE_PROP_VALUE, &[COMPENSATION.into()], RC_OK).sent(&[0xB3, 0xFE]),
            step(OP_GET_DEVICE_PROP_DESC, &[ISO.into()], RC_OK).reply(&iso),
        ]);
        let all = controls(&mut t, &[COMPENSATION, ISO, APERTURE], false);
        let seen: Vec<_> = all.iter().map(|c| (c.name, c.value)).collect();
        assert_eq!(seen, [("ISO", 400), ("Exposure Compensation", -333)]);
        let words = |c: &Control| match &c.range {
            Range::List(l) => l.iter().map(|o| o.1.clone()).collect::<Vec<_>>(),
            Range::Span { .. } => vec![],
        };
        let lists: Vec<_> = all.iter().map(words).collect();
        let bias_words = ["-0.3 EV", "0 EV", "+1.0 EV"];
        assert_eq!(lists, [["100", "400", "51200"], bias_words]);
        set(&mut t, COMPENSATION.into(), -333).unwrap();
        assert!(set(&mut t, ISO.into(), 125).is_err());
        set(&mut t, 7, 1).unwrap();
        assert!(t.done());
    }

    #[test]
    fn labels_shutter_speeds() {
        let said = |v| label(SHUTTER, v, false).unwrap_or_default();
        assert_eq!(said(80), "1/125 s");
        assert_eq!(said(6), "1/1600 s");
        assert_eq!([1, 2].map(said), ["1/8000 s", "1/4000 s"]);
        let slow = [3333, 4000, 5000, 6250, 7692, 10_000].map(said);
        assert_eq!(slow, ["1/3 s", "0.4 s", "0.5 s", "0.6 s", "0.8 s", "1 s"]);
        assert_eq!(said(25_000), "2.5 s");
        assert_eq!(said(0xFFFF_FFFF), "", "bulb");
        // What a GFX100 II lists, from libgphoto2's table.
        for (v, words) in [
            (30, "1/32000 s"),
            (61, "1/16000 s"),
            (244, "1/4000 s"),
            (3906, "1/250 s"),
            (6200, "1/160 s"),
            (7812, "1/125 s"),
            (9843, "1/100 s"),
            (15_625, "1/60 s"),
            (157_490, "1/6 s"),
            (314_980, "1/3 s"),
            (396_850, "0.4 s"),
            (500_000, "1/2 s"),
            (629_960, "0.6 s"),
            (1_259_921, "1.3 s"),
            (6_349_604, "6 s"),
            (64_000_000, "60 s"),
            (64_000_120, "15 min"),
            (0xFFFF_FFFF, ""),
        ] {
            assert_eq!(label(SHUTTER, v, true).unwrap_or_default(), words, "{v}");
        }
    }

    #[test]
    fn a_cut_off_description_is_passed_over() {
        let full = desc(ISO, 6, true, 200, &[100, 200]);
        for cut in 0..15 {
            assert_eq!(parse(full.get(..cut).unwrap()), None, "cut {cut}");
        }
        assert_eq!(
            parse(full.get(..full.len() - 4).unwrap()).unwrap().values,
            [100]
        );
    }
}

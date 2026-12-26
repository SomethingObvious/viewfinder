//! Live view from the makers whose bodies need only a few operations each, following gphoto's
//! `camera_capture_preview` and `camera_prepare_capture`. Untested on real bodies.

use crate::ptp::{
    DeviceInfo, OP_GET_DEVICE_INFO, OP_GET_DEVICE_PROP_VALUE, OP_GET_OBJECT, OP_GET_OBJECT_INFO,
    OP_SET_DEVICE_PROP_VALUE, RC_ACCESS_DENIED, RC_DEVICE_BUSY, RC_INVALID_OBJECT_HANDLE, RC_OK,
    RC_OPERATION_NOT_SUPPORTED, RC_PROP_NOT_SUPPORTED, Transport, check, find_jpeg,
    parse_device_info, patiently, wait,
};
use crate::{Control, Error, Format, Result, Source, props};

const OP_DELETE_OBJECT: u16 = 0x100B;
const OP_TERMINATE_OPEN_CAPTURE: u16 = 0x1018;
const OP_INITIATE_OPEN_CAPTURE: u16 = 0x101C;

const FUJI_PC_MODE: u16 = 0xD38C;
const FUJI_PRIORITY_MODE: u16 = 0xD207;
const FUJI_LIVE_VIEW: u32 = 0x8000_0001;

const PANASONIC_LIVE_VIEW: u16 = 0x9412;
const PANASONIC_FRAME: u16 = 0x9706;
const PANASONIC_START: u32 = 0x0D00_0010;
const PANASONIC_STOP: u32 = 0x0D00_0011;

const OLYMPUS_CONTROL_MODE: u16 = 0xD052;
/// Gives the dials back. The mode takes 1 for the computer or this, and refuses 0.
const OLYMPUS_BY_HAND: u16 = 2;
/// The width in the high half and the height in the low, or 0 for off.
const OLYMPUS_LIVE_VIEW: u16 = 0xD06D;
const OLYMPUS_SIZE: u32 = 1024 * 0x1_0000 + 768;
const OLYMPUS_FRAME: u16 = 0x9484;

const SIGMA_INFO: u16 = 0x9035;
const SIGMA_CAN_SET: u16 = 0x9030;
const SIGMA_FRAME: u16 = 0x902B;

const CANON_EVENT_MODE: u16 = 0xD045;
const CANON_START: u16 = 0x9008;
const CANON_STOP: u16 = 0x9009;
const CANON_VIEWFINDER_ON: u16 = 0x900B;
const CANON_VIEWFINDER_OFF: u16 = 0x900C;
const CANON_CHECK_EVENT: u16 = 0x9013;
const CANON_FRAME: u16 = 0x901D;
const RC_CANON_ALREADY_ON: u16 = 0xA009;

/// Who made the body, and so how it's asked for live view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Maker {
    /// Fujifilm X and GFX bodies.
    Fuji,
    /// Panasonic Lumix bodies.
    Panasonic,
    /// Olympus and OM System OM-D and OM bodies.
    Olympus,
    /// The Sigma fp and fp L.
    Sigma,
    /// Canon `PowerShot`, IXUS, and early Digital Rebel bodies with the protocol before EOS.
    PowerShot,
}

impl Maker {
    const fn name(self) -> &'static str {
        match self {
            Self::Fuji => "Fujifilm",
            Self::Panasonic => "Panasonic",
            Self::Olympus => "Olympus",
            Self::Sigma => "Sigma",
            Self::PowerShot => "Canon",
        }
    }

    /// What to change on the body when it turns live view down.
    const fn hint(self) -> &'static str {
        match self {
            Self::Fuji => "needs its Connection Mode set to USB Tether Shooting Auto",
            Self::Panasonic => "needs its USB Mode set to PC (Tether)",
            Self::Olympus => "needs its USB connection set to RAW/Control or Tether",
            Self::Sigma => "needs its USB Mode set to Camera Control",
            Self::PowerShot => "has no live view over USB. Try it in its shooting mode",
        }
    }
}

/// A body streaming live view.
#[derive(Debug)]
pub struct Body<T> {
    t: T,
    maker: Maker,
    info: DeviceInfo,
    name: String,
    buf: Vec<u8>,
    live: bool,
    /// Taken from its own controls, which a start that then fails still has to undo.
    held: bool,
}

impl<T: Transport> Body<T> {
    /// Reads what the body can do.
    /// # Errors
    /// Fails when the body refuses or is gone.
    pub fn open(mut t: T, maker: Maker) -> Result<Self> {
        let mut buf = Vec::new();
        check(
            OP_GET_DEVICE_INFO,
            t.read(OP_GET_DEVICE_INFO, &[], &mut buf)?,
        )?;
        let info = parse_device_info(&buf)
            .ok_or_else(|| Error::Failed("the camera sent a broken DeviceInfo".into()))?;
        let known = ["Canon", "FUJIFILM", "Fujifilm", "OM-", "SIGMA"];
        let name = if known.iter().any(|k| info.model.starts_with(k)) {
            info.model.clone()
        } else {
            format!("{} {}", maker.name(), info.model)
        };
        Ok(Self {
            t,
            maker,
            info,
            name,
            buf,
            live: false,
            held: false,
        })
    }

    /// Turns a refusal into the setting to change on the body.
    fn need(&self, op: u16, code: u16) -> Result<()> {
        if code == RC_OPERATION_NOT_SUPPORTED {
            return Err(Error::Unsupported(format!(
                "The {} {} for live view.",
                self.name,
                self.maker.hint()
            )));
        }
        check(op, code)
    }

    fn write(&mut self, prop: u16, value: &[u8]) -> Result<u16> {
        self.t
            .write(OP_SET_DEVICE_PROP_VALUE, &[prop.into()], value)
    }

    fn value(&mut self, prop: u16) -> Result<Option<u32>> {
        let code = self
            .t
            .read(OP_GET_DEVICE_PROP_VALUE, &[prop.into()], &mut self.buf)?;
        let value = self
            .buf
            .iter()
            .take(4)
            .rev()
            .fold(0, |v, &x| (v << 8) | u32::from(x));
        Ok((code == RC_OK && !self.buf.is_empty()).then_some(value))
    }

    fn start_fuji(&mut self) -> Result<()> {
        // Only some bodies have this, and gphoto carries on without it.
        self.write(FUJI_PC_MODE, &1_u16.to_le_bytes())?;
        // An X-S10 lists no properties at all when it's set up right, so only asking tells.
        let code = self.write(FUJI_PRIORITY_MODE, &2_u16.to_le_bytes())?;
        if code == RC_PROP_NOT_SUPPORTED {
            return self.need(OP_SET_DEVICE_PROP_VALUE, RC_OPERATION_NOT_SUPPORTED);
        }
        self.held = true;
        let code = patiently(5, || self.t.call(OP_INITIATE_OPEN_CAPTURE, &[0, 0]))?;
        self.need(OP_INITIATE_OPEN_CAPTURE, code)
    }

    fn start_olympus(&mut self) -> Result<()> {
        self.held = true;
        let code = self.write(OLYMPUS_CONTROL_MODE, &1_u16.to_le_bytes())?;
        if code != RC_OK && code != RC_DEVICE_BUSY {
            return self.need(OP_SET_DEVICE_PROP_VALUE, RC_OPERATION_NOT_SUPPORTED);
        }
        // Some bodies finish changing mode a while after they answer.
        for _ in 0..50 {
            if self.value(OLYMPUS_CONTROL_MODE)?.map(|v| v & 0xFFFF) == Some(1) {
                break;
            }
            wait(100);
        }
        if self.value(OLYMPUS_LIVE_VIEW)?.unwrap_or(0) == 0 {
            let code = self.write(OLYMPUS_LIVE_VIEW, &OLYMPUS_SIZE.to_le_bytes())?;
            check(OP_SET_DEVICE_PROP_VALUE, code)?;
        }
        Ok(())
    }

    fn start_powershot(&mut self) -> Result<()> {
        if !self.info.ops.contains(&CANON_VIEWFINDER_ON) {
            return self.need(CANON_VIEWFINDER_ON, RC_OPERATION_NOT_SUPPORTED);
        }
        self.held = true;
        // The steps Canon's own software takes, which make the body list its shooting properties.
        self.write(CANON_EVENT_MODE, &1_u16.to_le_bytes())?;
        for _ in 0..2 {
            self.t.read(OP_GET_DEVICE_INFO, &[], &mut self.buf)?;
        }
        self.write(CANON_EVENT_MODE, &7_u16.to_le_bytes())?;
        let code = self.t.call(CANON_START, &[])?;
        if code != RC_CANON_ALREADY_ON {
            check(CANON_START, code)?;
        }
        // The lens comes out here, and the body says so in its events.
        for _ in 0..10 {
            self.t.read(CANON_CHECK_EVENT, &[], &mut self.buf)?;
            wait(50);
        }
        let code = self.t.call(CANON_VIEWFINDER_ON, &[])?;
        check(CANON_VIEWFINDER_ON, code)
    }

    /// The code and whether the reply holds a frame.
    fn pull(&mut self) -> Result<(u16, u16)> {
        let (op, params): (u16, &[u32]) = match self.maker {
            Maker::Fuji => {
                let params = &[FUJI_LIVE_VIEW];
                let code = self.t.read(OP_GET_OBJECT_INFO, params, &mut self.buf)?;
                if code == RC_INVALID_OBJECT_HANDLE {
                    return Ok((OP_GET_OBJECT_INFO, RC_DEVICE_BUSY));
                }
                let code = self.t.read(OP_GET_OBJECT, params, &mut self.buf)?;
                // The next frame only comes once this one is gone.
                self.t.call(OP_DELETE_OBJECT, &[FUJI_LIVE_VIEW, 0])?;
                return Ok((OP_GET_OBJECT, code));
            }
            Maker::Panasonic => (PANASONIC_FRAME, &[]),
            Maker::Olympus => (OLYMPUS_FRAME, &[1]),
            Maker::Sigma => (SIGMA_FRAME, &[]),
            Maker::PowerShot => (CANON_FRAME, &[]),
        };
        Ok((op, self.t.read(op, params, &mut self.buf)?))
    }
}

impl<T: Transport + Send> Source for Body<T> {
    fn model(&self) -> &str {
        &self.name
    }

    fn start(&mut self) -> Result<()> {
        if self.live {
            return Ok(());
        }
        match self.maker {
            Maker::Fuji => self.start_fuji()?,
            Maker::Panasonic => {
                let code = self.t.call(PANASONIC_LIVE_VIEW, &[PANASONIC_START])?;
                self.need(PANASONIC_LIVE_VIEW, code)?;
                wait(100);
            }
            Maker::Olympus => self.start_olympus()?,
            Maker::Sigma => {
                // Sigma's own software opens with these, and the replies aren't needed.
                for op in [SIGMA_INFO, SIGMA_CAN_SET] {
                    self.t.read(op, &[], &mut self.buf)?;
                }
            }
            Maker::PowerShot => self.start_powershot()?,
        }
        (self.live, self.held) = (true, true);
        Ok(())
    }

    fn frame(&mut self, out: &mut Vec<u8>) -> Result<Option<Format>> {
        let (op, code) = self.pull()?;
        match code {
            RC_OK => {
                // An empty reply is a frame that isn't ready.
                let Some(jpeg) = find_jpeg(&self.buf) else {
                    wait(20);
                    return Ok(None);
                };
                out.clear();
                out.extend_from_slice(jpeg);
                Ok(Some(Format::Jpeg))
            }
            RC_DEVICE_BUSY | RC_ACCESS_DENIED => {
                wait(10);
                Ok(None)
            }
            code => self.need(op, code).map(|()| None),
        }
    }

    fn controls(&mut self) -> Vec<Control> {
        let fuji = matches!(self.maker, Maker::Fuji);
        props::controls(&mut self.t, &self.info.props, fuji)
    }

    fn set(&mut self, id: u32, value: i64, _auto: bool) -> Result<()> {
        props::set(&mut self.t, id, value)
    }

    fn close(mut self: Box<Self>) -> Result<()> {
        // The step that gives the body back runs even when the one before it fails, and again
        // while the body is busy. Without it the dials stay dead until it's turned off.
        const TRIES: u32 = 20;
        if !self.held {
            return Ok(());
        }
        match self.maker {
            Maker::Fuji => {
                // This wants the transaction number that started live view, which WPD keeps to
                // itself, so handing the dials back is what ends it when this is refused.
                self.t.call(OP_TERMINATE_OPEN_CAPTURE, &[0]).ok();
                let by_hand = 1_u16.to_le_bytes();
                let code = patiently(TRIES, || self.write(FUJI_PRIORITY_MODE, &by_hand))?;
                check(OP_SET_DEVICE_PROP_VALUE, code)
            }
            Maker::Panasonic => {
                let code = patiently(TRIES, || {
                    self.t.call(PANASONIC_LIVE_VIEW, &[PANASONIC_STOP])
                })?;
                check(PANASONIC_LIVE_VIEW, code)
            }
            Maker::Olympus => {
                self.write(OLYMPUS_LIVE_VIEW, &0_u32.to_le_bytes()).ok();
                let by_hand = OLYMPUS_BY_HAND.to_le_bytes();
                let code = patiently(TRIES, || self.write(OLYMPUS_CONTROL_MODE, &by_hand))?;
                check(OP_SET_DEVICE_PROP_VALUE, code)
            }
            Maker::Sigma => Ok(()),
            Maker::PowerShot => {
                self.t.call(CANON_VIEWFINDER_OFF, &[]).ok();
                let code = patiently(TRIES, || self.t.call(CANON_STOP, &[]))?;
                check(CANON_STOP, code)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ptp::tests::{Script, Step, device_info, step, tricky_jpeg};

    fn body(
        maker: Maker,
        model: &str,
        ops: &[u16],
        props: &[u16],
        steps: Vec<Step>,
    ) -> Body<Script> {
        let info = device_info(6, ops, props, "Maker", model);
        let first = step(OP_GET_DEVICE_INFO, &[], RC_OK).reply(&info);
        Body::open(Script::new(std::iter::once(first).chain(steps)), maker).unwrap()
    }

    fn put(prop: u16, value: &[u8]) -> Step {
        step(OP_SET_DEVICE_PROP_VALUE, &[prop.into()], RC_OK).sent(value)
    }

    fn get(prop: u16, value: &[u8]) -> Step {
        step(OP_GET_DEVICE_PROP_VALUE, &[prop.into()], RC_OK).reply(value)
    }

    /// Starts, expects a frame that isn't ready and then a real one, and closes.
    fn session(mut cam: Body<Script>) {
        let mut out = Vec::new();
        cam.start().unwrap();
        cam.start().unwrap();
        assert_eq!(cam.frame(&mut out).unwrap(), None);
        assert_eq!(cam.frame(&mut out).unwrap(), Some(Format::Jpeg));
        assert_eq!(out, tricky_jpeg());
        Box::new(cam).close().unwrap();
    }

    fn wrapped() -> Vec<u8> {
        let mut d = vec![7; 128];
        d.extend(tricky_jpeg());
        d.extend([0; 5]);
        d
    }

    #[test]
    fn fuji() {
        let steps = vec![
            put(FUJI_PC_MODE, &[1, 0]),
            put(FUJI_PRIORITY_MODE, &[2, 0]),
            step(OP_INITIATE_OPEN_CAPTURE, &[0, 0], RC_DEVICE_BUSY),
            step(OP_INITIATE_OPEN_CAPTURE, &[0, 0], RC_OK),
            step(
                OP_GET_OBJECT_INFO,
                &[FUJI_LIVE_VIEW],
                RC_INVALID_OBJECT_HANDLE,
            ),
            step(OP_GET_OBJECT_INFO, &[FUJI_LIVE_VIEW], RC_OK),
            step(OP_GET_OBJECT, &[FUJI_LIVE_VIEW], RC_OK).reply(&tricky_jpeg()),
            step(OP_DELETE_OBJECT, &[FUJI_LIVE_VIEW, 0], RC_OK),
            step(OP_TERMINATE_OPEN_CAPTURE, &[0], 0x2004),
            step(
                OP_SET_DEVICE_PROP_VALUE,
                &[FUJI_PRIORITY_MODE.into()],
                RC_DEVICE_BUSY,
            )
            .sent(&[1, 0]),
            put(FUJI_PRIORITY_MODE, &[1, 0]),
        ];
        let cam = body(Maker::Fuji, "X-T3", &[], &[], steps);
        assert_eq!(cam.model(), "Fujifilm X-T3");
        session(cam);
        // A body that never starts still gets its dials back.
        let mut steps = vec![put(FUJI_PC_MODE, &[1, 0]), put(FUJI_PRIORITY_MODE, &[2, 0])];
        steps.extend((0..5).map(|_| step(OP_INITIATE_OPEN_CAPTURE, &[0, 0], RC_DEVICE_BUSY)));
        steps.push(step(OP_TERMINATE_OPEN_CAPTURE, &[0], 0x2004));
        steps.push(put(FUJI_PRIORITY_MODE, &[1, 0]));
        let mut busy = body(Maker::Fuji, "X-T3", &[], &[FUJI_PRIORITY_MODE], steps);
        assert!(busy.start().is_err());
        Box::new(busy).close().unwrap();
        let refused = |prop: u16, value| {
            step(
                OP_SET_DEVICE_PROP_VALUE,
                &[prop.into()],
                RC_PROP_NOT_SUPPORTED,
            )
            .sent(&[value, 0])
        };
        let steps = vec![refused(FUJI_PC_MODE, 1), refused(FUJI_PRIORITY_MODE, 2)];
        let mut card_reader = body(Maker::Fuji, "X-T3", &[], &[], steps);
        assert_eq!(
            card_reader.start(),
            Err(Error::Unsupported(
                "The Fujifilm X-T3 needs its Connection Mode set to USB Tether Shooting Auto for live view."
                    .into()
            ))
        );
        Box::new(card_reader).close().unwrap();
    }

    #[test]
    fn panasonic() {
        let steps = vec![
            step(PANASONIC_LIVE_VIEW, &[PANASONIC_START], RC_OK),
            step(PANASONIC_FRAME, &[], RC_DEVICE_BUSY),
            step(PANASONIC_FRAME, &[], RC_OK).reply(&wrapped()),
            step(PANASONIC_LIVE_VIEW, &[PANASONIC_STOP], RC_OK),
        ];
        session(body(Maker::Panasonic, "DC-GH5", &[], &[], steps));
        let refused = step(
            PANASONIC_LIVE_VIEW,
            &[PANASONIC_START],
            RC_OPERATION_NOT_SUPPORTED,
        );
        let mut cam = body(Maker::Panasonic, "DC-GH5", &[], &[], vec![refused]);
        assert!(matches!(cam.start(), Err(Error::Unsupported(_))));
    }

    #[test]
    fn olympus() {
        let steps = vec![
            put(OLYMPUS_CONTROL_MODE, &[1, 0]),
            get(OLYMPUS_CONTROL_MODE, &[0, 0]),
            get(OLYMPUS_CONTROL_MODE, &[1, 0]),
            get(OLYMPUS_LIVE_VIEW, &[0; 4]),
            put(OLYMPUS_LIVE_VIEW, &[0, 3, 0, 4]),
            step(OLYMPUS_FRAME, &[1], RC_OK),
            step(OLYMPUS_FRAME, &[1], RC_OK).reply(&tricky_jpeg()),
            put(OLYMPUS_LIVE_VIEW, &[0; 4]),
            put(OLYMPUS_CONTROL_MODE, &[2, 0]),
        ];
        let cam = body(Maker::Olympus, "OM-1", &[], &[], steps);
        assert_eq!(cam.model(), "OM-1");
        session(cam);
    }

    #[test]
    fn sigma() {
        session(body(
            Maker::Sigma,
            "SIGMA fp",
            &[],
            &[],
            vec![
                step(SIGMA_INFO, &[], RC_OK),
                step(SIGMA_CAN_SET, &[], 0x2005),
                step(SIGMA_FRAME, &[], RC_DEVICE_BUSY),
                step(SIGMA_FRAME, &[], RC_OK).reply(&wrapped()),
            ],
        ));
    }

    #[test]
    fn powershot() {
        let mut steps = vec![
            put(CANON_EVENT_MODE, &[1, 0]),
            step(OP_GET_DEVICE_INFO, &[], RC_OK),
            step(OP_GET_DEVICE_INFO, &[], RC_OK),
            put(CANON_EVENT_MODE, &[7, 0]),
            step(CANON_START, &[], RC_CANON_ALREADY_ON),
        ];
        steps.extend((0..10).map(|_| step(CANON_CHECK_EVENT, &[], RC_OK)));
        steps.extend([
            step(CANON_VIEWFINDER_ON, &[], RC_OK),
            step(CANON_FRAME, &[], RC_DEVICE_BUSY),
            step(CANON_FRAME, &[], RC_OK).reply(&tricky_jpeg()),
            step(CANON_VIEWFINDER_OFF, &[], RC_OK),
            step(CANON_STOP, &[], RC_OK),
        ]);
        let ops = [CANON_VIEWFINDER_ON];
        let cam = body(Maker::PowerShot, "Canon PowerShot G9", &ops, &[], steps);
        assert_eq!(cam.model(), "Canon PowerShot G9");
        session(cam);
        let mut old = body(Maker::PowerShot, "Canon PowerShot A20", &[], &[], vec![]);
        assert!(matches!(old.start(), Err(Error::Unsupported(_))));
    }
}

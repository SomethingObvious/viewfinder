//! H.264 and H.265 pictures through the decoder Windows has for each.

use std::mem::ManuallyDrop;
use std::ptr::null_mut;

use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFSample, IMFTransform, MF_E_NOTACCEPTING, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_E_TRANSFORM_STREAM_CHANGE, MF_LOW_LATENCY, MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE,
    MF_MT_SUBTYPE, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video,
    MFT_CATEGORY_VIDEO_DECODER, MFT_ENUM_FLAG_LOCALMFT, MFT_ENUM_FLAG_SORTANDFILTER,
    MFT_ENUM_FLAG_SYNCMFT, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MFTEnumEx,
    MFVideoFormat_H264, MFVideoFormat_HEVC, MFVideoFormat_NV12,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows_core::Result as WinResult;

use crate::mf::{Mf, aperture, copy_out, format_of, trimmed};
use crate::{Error, Format, Mta, Result};

/// Windows' decoder for one stream. It stays on the thread that made it.
pub(super) struct Decoder {
    transform: IMFTransform,
    format: Option<Format>,
    /// The picture inside the decoder's padded one.
    size: Option<(u32, u32)>,
    /// Set when the decoder brings its own output samples.
    provides: bool,
    /// The video turned out to be a size nothing here can take.
    unfit: bool,
    clock: i64,
    _mf: Mf,
    _mta: Mta,
}

#[expect(unsafe_code, reason = "listing decoders is a Media Foundation call")]
fn find(hevc: bool) -> WinResult<Option<IMFTransform>> {
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: if hevc {
            MFVideoFormat_HEVC
        } else {
            MFVideoFormat_H264
        },
    };
    let flags = MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_LOCALMFT | MFT_ENUM_FLAG_SORTANDFILTER;
    let mut list: *mut Option<IMFActivate> = null_mut();
    let mut n = 0;
    // SAFETY: `input` outlives the call, and both out slots are live locals.
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_DECODER,
            flags,
            Some(&raw const input),
            None,
            &raw mut list,
            &raw mut n,
        )?;
    }
    if list.is_null() {
        return Ok(None);
    }
    // SAFETY: Media Foundation returned `n` slots at `list`, each owning one reference.
    let slots = unsafe { std::slice::from_raw_parts_mut(list, n as usize) };
    let all: Vec<IMFActivate> = slots.iter_mut().filter_map(Option::take).collect();
    // SAFETY: the array came from CoTaskMemAlloc, and its references were all taken out above.
    unsafe { CoTaskMemFree(Some(list.cast())) };
    // SAFETY: each activation object is live.
    Ok(all
        .iter()
        .find_map(|a| unsafe { a.ActivateObject::<IMFTransform>() }.ok()))
}

#[expect(unsafe_code, reason = "samples and their memory are COM objects")]
fn sample_of(size: u32, data: &[u8]) -> WinResult<IMFSample> {
    // SAFETY: the buffer is new and holds `size` bytes, and `data` fits because every caller
    // passes a `size` at least as long. Unlock pairs with Lock.
    unsafe {
        let buffer = MFCreateMemoryBuffer(size)?;
        if !data.is_empty() {
            let mut p = null_mut();
            buffer.Lock(&raw mut p, None, None)?;
            std::ptr::copy_nonoverlapping(data.as_ptr(), p, data.len().min(size as usize));
            buffer.Unlock()?;
            buffer.SetCurrentLength(size)?;
        }
        let sample = MFCreateSample()?;
        sample.AddBuffer(&buffer)?;
        Ok(sample)
    }
}

impl Decoder {
    pub(super) fn new(hevc: bool) -> Result<Self> {
        let mta = Mta::enter()?;
        let mf = Mf::start()?;
        let broken = |e| Error::Failed(format!("the video decoder didn't start ({e})"));
        let transform = find(hevc).map_err(broken)?.ok_or_else(|| {
            Error::Unsupported(if hevc {
                "Windows can't play this camera's H.265 video. Set the camera to H.264, or install HEVC Video Extensions from the Microsoft Store.".into()
            } else {
                "Windows has no H.264 decoder. On an N edition, add the Media Feature Pack in Optional Features.".into()
            })
        })?;
        let mut decoder = Self {
            transform,
            format: None,
            size: None,
            provides: false,
            unfit: false,
            clock: 0,
            _mf: mf,
            _mta: mta,
        };
        decoder.set_up(hevc).map_err(broken)?;
        Ok(decoder)
    }

    #[expect(unsafe_code, reason = "a transform is a COM object")]
    fn set_up(&mut self, hevc: bool) -> WinResult<()> {
        // SAFETY: everything passed is live, and the keys and values are statics.
        unsafe {
            // Without this the decoder holds frames back to reorder them.
            if let Ok(a) = self.transform.GetAttributes() {
                a.SetUINT32(&MF_LOW_LATENCY, 1).ok();
            }
            let input = MFCreateMediaType()?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            let coding = if hevc {
                &MFVideoFormat_HEVC
            } else {
                &MFVideoFormat_H264
            };
            input.SetGUID(&MF_MT_SUBTYPE, coding)?;
            if hevc {
                // This decoder won't start without a size. The video itself brings the real one.
                input.SetUINT64(&MF_MT_FRAME_SIZE, (1920 << 32) + 1080)?;
            }
            self.transform.SetInputType(0, &input, 0)?;
            self.choose_output()?;
            self.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            self.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
        }
    }

    /// Takes NV12, which the decoder offers again whenever the picture changes size.
    #[expect(unsafe_code, reason = "a transform is a COM object")]
    fn choose_output(&mut self) -> WinResult<()> {
        for i in 0.. {
            // SAFETY: a type past the last one is an error, which ends the search.
            let t = unsafe { self.transform.GetOutputAvailableType(0, i)? };
            // SAFETY: the key is a static.
            if unsafe { t.GetGUID(&MF_MT_SUBTYPE)? } != MFVideoFormat_NV12 {
                continue;
            }
            // SAFETY: the type came from this transform.
            unsafe { self.transform.SetOutputType(0, &t, 0)? };
            // SAFETY: the transform is live.
            let info = unsafe { self.transform.GetOutputStreamInfo(0)? };
            self.provides = info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 != 0;
            self.format = format_of(&t);
            self.size = aperture(&t);
            break;
        }
        Ok(())
    }

    /// Decodes one whole picture, and puts the newest finished one in `out`. The first few
    /// give `None`, as does anything before a key frame.
    #[expect(unsafe_code, reason = "a transform is a COM object")]
    pub(super) fn decode(&mut self, unit: &[u8], out: &mut Vec<u8>) -> Result<Option<Format>> {
        let broken = |e| Error::Failed(format!("the video decoder stopped ({e})"));
        let sample = sample_of(unit.len() as u32, unit).map_err(broken)?;
        // The decoder orders pictures by time. Only the order matters here, so any steady
        // clock does.
        self.clock += 333_333;
        // SAFETY: the sample is live.
        unsafe { sample.SetSampleTime(self.clock) }.map_err(broken)?;
        // SAFETY: the sample and transform are live.
        let put = || unsafe { self.transform.ProcessInput(0, &sample, 0) };
        let first = put();
        let mut got = None;
        if first.as_ref().is_err_and(|e| e.code() == MF_E_NOTACCEPTING) {
            got = self.drain(out).map_err(broken)?;
            // SAFETY: the sample and transform are live.
            unsafe { self.transform.ProcessInput(0, &sample, 0) }.map_err(broken)?;
        } else if first.is_err() {
            // A damaged picture. The next key frame puts it right.
            return Ok(None);
        }
        let got = self.drain(out).map_err(broken)?.or(got);
        if self.unfit {
            return Err(Error::Unsupported(
                "This camera's video is wider or taller than 4096 pixels. Pick a smaller size in the camera's own settings.".into(),
            ));
        }
        Ok(got)
    }

    #[expect(unsafe_code, reason = "a transform is a COM object")]
    fn drain(&mut self, out: &mut Vec<u8>) -> WinResult<Option<Format>> {
        let mut got = None;
        loop {
            let mut buffer = MFT_OUTPUT_DATA_BUFFER::default();
            if !self.provides {
                // SAFETY: the transform is live.
                let info = unsafe { self.transform.GetOutputStreamInfo(0)? };
                buffer.pSample = ManuallyDrop::new(Some(sample_of(info.cbSize, &[])?));
            }
            let mut buffers = [buffer];
            let mut status = 0;
            // SAFETY: the buffer and status are live locals.
            let done = unsafe {
                self.transform
                    .ProcessOutput(0, &mut buffers, &raw mut status)
            };
            let [mut buffer] = buffers;
            // SAFETY: each is taken once, and the buffer isn't used again.
            let (sample, events) = unsafe {
                (
                    ManuallyDrop::take(&mut buffer.pSample),
                    ManuallyDrop::take(&mut buffer.pEvents),
                )
            };
            drop(events);
            match done {
                Ok(()) => {}
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(got),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    self.choose_output()?;
                    self.unfit = self.format.is_none();
                    continue;
                }
                // A damaged picture can also fail here, and the next key frame puts it right.
                Err(_) => return Ok(got),
            }
            let (Some(sample), Some(format)) = (sample, self.format) else {
                continue;
            };
            // SAFETY: the sample is live.
            copy_out(&unsafe { sample.ConvertToContiguousBuffer()? }, out)?;
            got = Some(self.size.map_or(format, |size| trimmed(out, format, size)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two red 320 by 180 pictures in 10 bits, from x265.
    const TEN_BITS: &[u8] = b"\x00\x00\x00\x01\x40\x01\x0c\x01\xff\xff\x02\x20\x00\x00\x03\x00\x90\x00\x00\x03\x00\x00\x03\x00\x3c\x92\x80\x90\x00\x00\x00\x01\x42\x01\x01\x02\x20\x00\x00\x03\x00\x90\x00\x00\x03\x00\x00\x03\x00\x3c\xa0\x0a\x08\x0b\x9f\x6d\x96\x4a\x92\x4c\xaf\x01\x68\x08\x00\x00\x03\x00\x08\x00\x00\x03\x00\xf0\x40\x00\x00\x00\x01\x44\x01\xc1\x72\xb4\x62\x40\x00\x00\x01\x28\x01\xaf\x08\x59\x6a\x88\xf9\xee\xad\x5f\xfd\xdf\xd7\xf7\xf4\x52\xe6\x72\xbf\x9f\xca\xea\x4d\x9b\x60\x14\x44\xb4\xa8\x66\xd8\x05\x40\x82\x28\xb7\xe0\x93\x00\x00\x03\x00\x36\x80\x00\x28\x00\x00\x03\x00\x00\x03\x00\x00\x12\xf0\x00\x00\x00\x01\x02\x01\xd0\x09\x7e\x10\xc6\x10\xb6\x9c\xfa\x9d\xfe\xf4\x0c\x57\x49\x94\xe8\x20\x80";

    #[test]
    fn ten_bit_video_comes_out_red() {
        let Ok(mut decoder) = Decoder::new(true) else {
            return;
        };
        let mut out = Vec::new();
        let Ok(Some(Format::Raw {
            pixels,
            bt709,
            full,
            ..
        })) = decoder.decode(TEN_BITS, &mut out)
        else {
            panic!("no picture");
        };
        let mut rgb = Vec::new();
        crate::convert::to_rgb(pixels, (320, 180), (bt709, full), &out, &mut rgb).unwrap();
        let [r, g, b] = rgb.as_chunks::<3>().0.get(320 * 90).copied().unwrap();
        assert!(r > 235 && g < 20 && b < 20, "{r} {g} {b}");
    }

    #[test]
    fn both_decoders_start() {
        Decoder::new(false).unwrap();
        // HEVC Video Extensions are an extra, and the sentence for a PC without them is its own.
        match Decoder::new(true) {
            Ok(_) => {}
            Err(Error::Unsupported(why)) => assert!(why.contains("HEVC Video Extensions")),
            Err(e) => panic!("{e}"),
        }
    }
}

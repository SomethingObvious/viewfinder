//! Live view to limited range BT.709 NV12 or YUY2. A picture size that NVIDIA's VideoSuperRes
//! fails on goes to the CPU path, and after a few of those, so do all of them.

use std::path::PathBuf;
use std::time::Instant;

use fast_image_resize::images::{Image, ImageRef};
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use shared::{Format, NV12, YUY2};
use zune_jpeg::JpegDecoder;
use zune_jpeg::zune_core::bytestream::ZCursor;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;

use crate::adjust::Adjust;

const HALF: i32 = 1 << 15;

#[derive(Clone, Copy, Debug, PartialEq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent switches, each saved on its own line"
)]
pub struct Look {
    /// Where the 16:9 crop sits in the 3:2 frame, 0 is the top edge.
    pub framing: f32,
    pub sharpen: f32,
    /// VideoSuperRes `QualityLevel`, 0 turns the GPU path off.
    pub vsr_quality: u32,
    pub vsr_strength: f32,
    /// 8 to 11, or 0 for none.
    pub denoise: u32,
    pub fix_pixels: bool,
    /// The same for anything but a camera body. Off unless asked for, as a full stop on a shared
    /// screen looks just like a stuck pixel.
    pub fix_video_pixels: bool,
    pub fit: bool,
    pub smooth: bool,
    pub mirror: bool,
    /// Clockwise, in quarter turns from 0 to 3.
    pub quarters: u32,
    /// Percent, 100 to 200.
    pub zoom: u32,
    /// Where a zoomed crop sits across the frame, 0 is the left edge.
    pub pan: f32,
    pub auto_frame: bool,
}

impl Default for Look {
    fn default() -> Self {
        // Mode 3 takes out blocking without smearing text, where the streaming modes grey out
        // fine detail. Denoise 10 takes 12 to 17 dB of grain off flat areas and still gains
        // detail, for about 4 ms. Ultra costs the same and loses detail.
        Self {
            framing: 0.5,
            sharpen: 0.55,
            vsr_quality: 3,
            vsr_strength: 1.0,
            denoise: 10,
            fix_pixels: true,
            fix_video_pixels: false,
            fit: true,
            smooth: true,
            mirror: false,
            quarters: 0,
            zoom: 100,
            pan: 0.5,
            auto_frame: false,
        }
    }
}

impl Look {
    /// The Hot Pixel Repair switch for the kind of camera in use.
    pub(crate) const fn repair(&mut self, body: bool) -> &mut bool {
        if body {
            &mut self.fix_pixels
        } else {
            &mut self.fix_video_pixels
        }
    }
}

/// Building a model takes about a second, so the last two sizes are kept.
#[derive(Default)]
struct Gpu {
    dir: Option<PathBuf>,
    models: Vec<Model>,
    settings: Option<vsr::Settings>,
    /// The picture sizes that failed, and why. The library can turn one down and still take the
    /// next camera's.
    failed: Vec<((u32, u32), String)>,
}

/// After this many sizes it isn't the size, and each try holds the picture up for a second.
const GIVE_UP: usize = 3;

struct Model {
    input: (u32, u32),
    output: (u32, u32),
    settings: vsr::Settings,
    sr: vsr::SuperRes,
}

#[derive(Default)]
pub(crate) struct Pipeline {
    decoded: Vec<u8>,
    /// Frames decode into this and swap with `decoded` only once they've worked, so a broken
    /// one can't leave `decoded` resized under the last frame's geometry.
    incoming: Vec<u8>,
    /// The decoded frame before `finish`, while Compare needs it.
    untouched: Vec<u8>,
    luma: Vec<u8>,
    chroma: Vec<u8>,
    blur: Vec<u8>,
    scratch_luma: Vec<u8>,
    scratch_chroma: Vec<u8>,
    width: u32,
    height: u32,
    /// One for each band `scale` splits a plane into.
    resizers: Vec<Resizer>,
    /// Bytes into `decoded` where the crop starts, and from one of its rows to the next.
    offset: usize,
    stride: usize,
    /// The amount for the CPU path, or 0 on the GPU, which sharpens as it scales.
    sharpen: f32,
    /// Whether `luma` and `chroma` hold this frame. Only the CPU path and scaling down need them.
    planes_fresh: bool,
    gpu: Gpu,
    repair: crate::pixels::Repair,
    quarters: u32,
    staging: Vec<u8>,
    padded: Vec<u8>,
    held: std::collections::VecDeque<(u64, Vec<u8>)>,
    spare: Vec<Vec<u8>>,
    /// The held frame `decoded` is a copy of, so a repeat costs nothing.
    current: Option<u64>,
    decoded_size: (usize, usize),
    mirror: bool,
    adjusting: crate::adjust::Pass,
    builds: u32,
    /// Milliseconds per stage since the caller last took them, indexed by `DECODE` and the rest.
    pub(crate) times: [f32; 4],
}

impl Pipeline {
    pub(crate) fn with_gpu(vfx: Option<PathBuf>) -> Self {
        let mut p = Self::default();
        p.gpu.dir = vfx;
        p
    }

    pub(crate) const fn stuck_pixels(&self) -> usize {
        self.repair.count()
    }

    pub(crate) fn avoid_eyes(&mut self, face: Option<crate::face::Face>) {
        self.repair.avoid_eyes(face);
    }

    pub(crate) fn gpu_problem(&self) -> Option<&str> {
        let failed = &self.gpu.failed;
        let size = (self.width, self.height);
        failed
            .iter()
            .find(|f| f.0 == size)
            .or_else(|| failed.last().filter(|_| failed.len() >= GIVE_UP))
            .map(|f| f.1.as_str())
    }

    /// Forgets the last camera's stuck pixels, which can be in a frame of the same size.
    pub(crate) fn new_camera(&mut self) {
        self.repair = crate::pixels::Repair::default();
    }

    #[cfg(test)]
    pub(crate) const fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub(crate) fn decode(&mut self, jpeg: &[u8], look: Look) -> Result<(), String> {
        let Err(e) = self.decode_whole(jpeg, look) else {
            return Ok(());
        };
        // Many webcams leave out the standard tables, and the decoder only fills those in for a
        // picture marked the way webcam video files are.
        match jpeg.split_first_chunk::<2>() {
            Some((start, rest)) if !jpeg.windows(2).any(|w| w == [0xFF, 0xC4]) => {
                let marked = [start, &b"\xFF\xE0\x00\x07AVI1\0"[..], rest].concat();
                self.decode_whole(&marked, look)
            }
            _ => Err(e),
        }
    }

    fn decode_whole(&mut self, jpeg: &[u8], look: Look) -> Result<(), String> {
        let options = DecoderOptions::default()
            .jpeg_set_out_colorspace(ColorSpace::RGB)
            // `check_size` turns a big one down in words that help, before anything is decoded.
            .set_max_width(usize::from(u16::MAX))
            .set_max_height(usize::from(u16::MAX));
        let mut decoder = JpegDecoder::new_with_options(ZCursor::new(jpeg), options);
        decoder.decode_headers().map_err(|e| unreadable(&e))?;
        let (w, h) = decoder.dimensions().ok_or("live view JPEG has no size")?;
        check_size(w, h)?;
        let len = decoder
            .output_buffer_size()
            .ok_or("live view JPEG has no size")?;
        let grey = len == w * h;
        if !grey && len != w * h * 3 {
            return Err(format!(
                "live view JPEG is {w}x{h} in a colour format it can't use"
            ));
        }
        let started = Instant::now();
        self.incoming.resize(len, 0);
        decoder
            .decode_into(&mut self.incoming)
            .map_err(|e| unreadable(&e))?;
        // Infrared and microscope cameras send brightness alone.
        if grey {
            self.scratch_luma.clear();
            self.scratch_luma
                .extend(self.incoming.iter().flat_map(|&y| [y; 3]));
            std::mem::swap(&mut self.incoming, &mut self.scratch_luma);
        }
        self.times[DECODE] += ms_since(started);
        self.place(w, h, look);
        Ok(())
    }

    pub(crate) fn decode_frame(
        &mut self,
        frame: &[u8],
        format: capture::Format,
        look: Look,
    ) -> Result<(), String> {
        let capture::Format::Raw {
            pixels,
            width,
            height,
            bt709,
            full,
        } = format
        else {
            return self.decode(frame, look);
        };
        check_size(width as usize, height as usize)?;
        let started = Instant::now();
        capture::convert::to_rgb(
            pixels,
            (width, height),
            (bt709, full),
            frame,
            &mut self.incoming,
        )
        .map_err(|e| e.to_string())?;
        self.times[DECODE] += ms_since(started);
        self.place(width as usize, height as usize, look);
        Ok(())
    }

    /// Takes `incoming` as the frame and works out which part of it apps see.
    fn place(&mut self, w: usize, h: usize, look: Look) {
        let started = Instant::now();
        // Turned before anything looks at it, since the face finder misses a face on its side.
        let (w, h) = turned(&self.incoming, &mut self.decoded, (w, h), look.quarters)
            .unwrap_or_else(|| {
                std::mem::swap(&mut self.decoded, &mut self.incoming);
                (w, h)
            });
        // A turn moves every pixel, and some keep the frame's size in bytes or even its shape.
        if (self.decoded_size, self.quarters) != ((w, h), look.quarters) {
            self.quarters = look.quarters;
            self.forget();
            self.repair = crate::pixels::Repair::default();
        }
        self.decoded_size = (w, h);
        self.current = None;
        if look.fix_pixels {
            self.repair.apply(&mut self.decoded, w, h);
        }
        self.times[REPAIR] += ms_since(started);

        let (cw, ch) = crop_size((w, h), look);
        // Pan only shows when zoomed, so at 1x a wide picture that loses its sides stays centred.
        let pan = if look.zoom > 100 { look.pan } else { 0.5 };
        let left = ((w - cw) as f32 * pan.clamp(0.0, 1.0)).floor() as usize;
        let top = ((h - ch) as f32 * look.framing.clamp(0.0, 1.0)).round() as usize;
        self.mirror = look.mirror;
        self.width = cw as u32;
        self.height = ch as u32;
        self.planes_fresh = false;
        self.offset = (top * w + left) * 3;
        self.stride = w * 3;
        if self.gpu_path(look) {
            self.sharpen = 0.0;
            let denoise = if (8..=11).contains(&look.denoise) {
                look.denoise
            } else {
                0
            };
            self.gpu.settings = Some(vsr::Settings {
                quality: look.vsr_quality,
                strength: look.vsr_strength.clamp(0.0, 1.0),
                denoise,
            });
        } else {
            self.sharpen = look.sharpen;
            self.gpu.settings = None;
        }
    }

    /// The last decoded frame uncropped, and its width.
    pub(crate) fn frame(&self) -> (&[u8], usize) {
        (&self.decoded, self.decoded_size.0)
    }

    fn gpu_path(&self, look: Look) -> bool {
        look.vsr_quality > 0 && self.gpu.dir.is_some() && self.gpu_problem().is_none()
    }

    /// Takes `cast` out and applies Adjust in one pass. `keep` holds the original for Compare.
    pub(crate) fn finish(&mut self, cast: Option<crate::white::Cast>, adjust: &Adjust, keep: bool) {
        self.untouched.clear();
        if cast.is_none() && adjust.is_neutral() {
            return;
        }
        let started = Instant::now();
        if keep {
            self.untouched.extend_from_slice(&self.decoded);
        }
        let lut = balance_lut(cast);
        if adjust.is_neutral() {
            let at = |table: &[u8; 256], c: u8| table.get(usize::from(c)).copied().unwrap_or(c);
            let [r, g, b] = &lut;
            for px in self.decoded.as_chunks_mut::<3>().0 {
                *px = [at(r, px[0]), at(g, px[1]), at(b, px[2])];
            }
        } else {
            let window = self.window();
            self.adjusting
                .apply(&mut self.decoded, self.decoded_size.0, window, &lut, adjust);
        }
        self.times[REPAIR] += ms_since(started);
    }

    pub(crate) fn auto(
        &self,
        cast: Option<crate::white::Cast>,
        face: Option<crate::face::Face>,
    ) -> Option<Adjust> {
        let lut = balance_lut(cast);
        (!self.decoded.is_empty()).then(|| {
            crate::adjust::auto(
                &self.decoded,
                self.decoded_size.0,
                self.window(),
                &lut,
                face,
            )
        })
    }

    /// The left, top, width and height of the part of `decoded` that apps see.
    fn window(&self) -> [usize; 4] {
        [
            self.offset
                .checked_rem(self.stride)
                .unwrap_or_default()
                .div_euclid(3),
            self.offset.checked_div(self.stride).unwrap_or_default(),
            self.width as usize,
            self.height as usize,
        ]
    }

    pub(crate) fn hold(&mut self, seq: u64) {
        if self
            .held
            .back()
            .is_some_and(|(_, f)| f.len() != self.decoded.len())
        {
            self.forget();
        }
        let mut frame = self.spare.pop().unwrap_or_default();
        frame.clone_from(&self.decoded);
        self.held.push_back((seq, frame));
        self.current = Some(seq);
        while self.held.len() > 8
            && let Some((_, f)) = self.held.pop_front()
        {
            self.spare.push(f);
        }
    }

    pub(crate) fn forget(&mut self) {
        self.spare.extend(self.held.drain(..).map(|(_, f)| f));
    }

    /// Makes the current frame the held one nearest `at` frames along, so 4.25 shows frame 4.
    /// Frames before `at` are dropped.
    pub(crate) fn show_at(&mut self, at: f64) {
        let base = at.floor() as u64;
        while self.held.len() > 1
            && self.held.front().is_some_and(|(seq, _)| *seq < base)
            && let Some((_, f)) = self.held.pop_front()
        {
            self.spare.push(f);
        }
        let Some(&(first, _)) = self.held.front() else {
            return;
        };
        let next = self.held.iter().position(|(seq, _)| *seq == base + 1);
        let pick = match next {
            Some(i) if base == first && at - base as f64 >= 0.5 => i,
            _ if base < first => 0,
            _ => self
                .held
                .iter()
                .rposition(|(seq, _)| *seq <= base)
                .unwrap_or(0),
        };
        if let Some((seq, frame)) = self.held.get(pick)
            && self.current != Some(*seq)
        {
            self.decoded.clone_from(frame);
            self.current = Some(*seq);
            self.planes_fresh = false;
        }
    }

    /// Builds and runs once the GPU passes `out` will use, since a fresh pass takes another 0.1
    /// to 0.2 s its first time. All of it takes about a second.
    pub(crate) fn prepare(&mut self, out: Format, look: Look) {
        if self.width == 0
            || self.height == 0
            || !self.gpu_path(look)
            || self.gpu.settings.is_none()
        {
            return;
        }
        // A failure here is recorded by render, as it would be on a real frame.
        let mut scratch = vec![0; out.bytes()];
        self.render(out, &mut scratch).ok();
    }

    pub(crate) const fn builds(&self) -> u32 {
        self.builds
    }

    /// Whether [`Pipeline::release`] would free anything big.
    pub(crate) fn holding(&self) -> bool {
        !(self.gpu.models.is_empty() && self.held.is_empty() && self.spare.is_empty())
    }

    pub(crate) fn release(&mut self) {
        self.gpu.models.clear();
        self.forget();
        self.spare = Vec::new();
        for buf in [
            &mut self.staging,
            &mut self.padded,
            &mut self.scratch_luma,
            &mut self.scratch_chroma,
            &mut self.blur,
        ] {
            *buf = Vec::new();
        }
    }

    fn fill_planes(&mut self) {
        if self.planes_fresh {
            return;
        }
        let (cw, ch) = (self.width as usize, self.height as usize);
        self.luma.resize(cw * ch, 0);
        self.chroma.resize(cw * ch * 2, 0);
        planes(
            self.decoded.get(self.offset..).unwrap_or_default(),
            self.stride,
            cw,
            &mut self.luma,
            &mut self.chroma,
        );
        if self.sharpen > 0.0 {
            sharpen(&mut self.luma, &mut self.blur, cw, ch, self.sharpen);
        }
        self.planes_fresh = true;
    }

    pub(crate) fn render(&mut self, out: Format, dst: &mut [u8]) -> Result<(), String> {
        if self.width == 0 || self.height == 0 {
            return Err("nothing decoded yet".into());
        }
        let inner = self.fit(out);
        let result = if inner == out {
            self.render_exact(out, dst)
        } else {
            let mut picture = std::mem::take(&mut self.padded);
            picture.resize(inner.bytes(), 0);
            let result = self.render_exact(inner, &mut picture).and_then(|()| {
                pad(inner, &picture, out, frame_of(dst, out)?);
                Ok(())
            });
            self.padded = picture;
            result
        };
        if result.is_ok() && self.mirror {
            mirror(out, frame_of(dst, out)?);
        }
        result
    }

    /// The biggest even size inside `out` that keeps the picture's shape.
    fn fit(&self, out: Format) -> Format {
        let across = |a: u32, b: u32, c: u32| {
            (u64::from(a) * u64::from(b)).div_euclid(u64::from(c.max(1))) as u32
        };
        let width = across(out.height, self.width, self.height) & !1;
        // An even crop can come out a hair off the output's shape, which isn't worth a bar.
        let hair = (4 * out.width)
            .div_euclid(self.height.max(1))
            .min(out.width.div_euclid(50))
            .max(8);
        if width.abs_diff(out.width) <= hair {
            return out;
        }
        if width < out.width {
            return Format {
                width: width.clamp(2, out.width),
                ..out
            };
        }
        Format {
            height: (across(out.width, self.height, self.width) & !1).clamp(2, out.height),
            ..out
        }
    }

    fn render_exact(&mut self, out: Format, dst: &mut [u8]) -> Result<(), String> {
        // VideoSuperRes only scales up, and scaling down hides noise anyway.
        // After a GPU failure this frame and every later one its size go to the CPU, as each try
        // builds another model for a second.
        let up = out.height >= self.height && out.width >= self.width;
        if self.gpu.settings.is_some() && up && self.gpu_problem().is_none() {
            match self.render_gpu(out, dst) {
                Ok(()) => return Ok(()),
                Err(e) => {
                    self.gpu.failed.push(((self.width, self.height), e));
                    self.gpu.models.clear();
                }
            }
        }
        self.fill_planes();
        let (w, h) = (out.width, out.height);
        let luma_bytes = (w * h) as usize;
        match out.fourcc {
            NV12 => {
                let (y, uv) = frame_of(dst, out)?.split_at_mut(luma_bytes);
                self.scale(Plane::Luma, w, h, y)?;
                self.scale(Plane::Chroma, w.div_euclid(2), h.div_euclid(2), uv)?;
            }
            YUY2 => {
                let mut y = std::mem::take(&mut self.scratch_luma);
                let mut uv = std::mem::take(&mut self.scratch_chroma);
                y.resize(luma_bytes, 0);
                uv.resize(luma_bytes, 0);
                let scaled = self
                    .scale(Plane::Luma, w, h, &mut y)
                    .and_then(|()| self.scale(Plane::Chroma, w.div_euclid(2), h, &mut uv))
                    .and_then(|()| frame_of(dst, out));
                let result = scaled.map(|dst| {
                    for ((d, y), uv) in dst
                        .as_chunks_mut::<4>()
                        .0
                        .iter_mut()
                        .zip(y.as_chunks::<2>().0)
                        .zip(uv.as_chunks::<2>().0)
                    {
                        *d = [y[0], uv[0], y[1], uv[1]];
                    }
                });
                self.scratch_luma = y;
                self.scratch_chroma = uv;
                result?;
            }
            other => return Err(format!("can't render fourcc {other:#x}")),
        }
        Ok(())
    }

    fn model(&mut self, output: (u32, u32)) -> Result<usize, String> {
        let dir = self.gpu.dir.as_deref().ok_or("no NVIDIA libraries")?;
        let settings = self.gpu.settings.ok_or("no super resolution settings")?;
        let input = (self.width, self.height);
        // Turning denoise on or off rewires the GPU passes, so it needs its own model.
        let denoised = settings.denoise > 0;
        let i = if let Some(i) = self.gpu.models.iter().position(|m| {
            m.input == input && m.output == output && (m.settings.denoise > 0) == denoised
        }) {
            i
        } else {
            let sr = vsr::SuperRes::new(dir, input, output, settings)?;
            if self.gpu.models.len() == 2 {
                self.gpu.models.remove(0);
            }
            self.gpu.models.push(Model {
                input,
                output,
                settings,
                sr,
            });
            self.builds += 1;
            self.gpu.models.len() - 1
        };
        let m = self.gpu.models.get_mut(i).ok_or(NO_MODEL)?;
        if m.settings != settings {
            m.sr.set(settings)?;
            m.settings = settings;
        }
        Ok(i)
    }

    fn render_gpu(&mut self, out: Format, dst: &mut [u8]) -> Result<(), String> {
        let i = self.model((out.width, out.height))?;
        let model = &mut self.gpu.models.get_mut(i).ok_or(NO_MODEL)?.sr;
        let stride = self.stride;
        let window = self
            .decoded
            .get(self.offset..)
            .ok_or("the crop is outside the frame")?;
        // The call blocks until the GPU is done, so timing around it needs no extra sync.
        let mut gpu = 0.0;
        let mut run = |nv12: &mut [u8]| {
            let started = Instant::now();
            let result = model.run(window, stride, nv12);
            gpu += ms_since(started);
            result
        };
        let result = match out.fourcc {
            NV12 => frame_of(dst, out).and_then(&mut run),
            YUY2 => {
                let nv12 = Format {
                    fourcc: NV12,
                    ..out
                };
                self.staging.resize(nv12.bytes(), 0);
                run(&mut self.staging).and_then(|()| {
                    nv12_to_yuy2(
                        &self.staging,
                        out.width as usize,
                        out.height as usize,
                        frame_of(dst, out)?,
                    );
                    Ok(())
                })
            }
            other => Err(format!("can't render fourcc {other:#x}")),
        };
        self.times[GPU] += gpu;
        result
    }

    pub(crate) fn preview(&self, rgba: &mut Vec<u8>) -> (usize, usize) {
        let (w, h) = (self.width as usize, self.height as usize);
        let (pw, ph) = (w.div_euclid(2), h.div_euclid(2));
        rgba.clear();
        rgba.reserve(pw * ph * 4);
        if pw == 0 || ph == 0 {
            return (pw, ph);
        }
        let original = if self.untouched.is_empty() {
            &self.decoded
        } else {
            &self.untouched
        };
        let window = original.get(self.offset..).unwrap_or_default();
        for row in window.chunks(self.stride * 2).take(ph) {
            for px in row.as_chunks::<6>().0.iter().take(pw) {
                rgba.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
        }
        (pw, ph)
    }

    /// Splits the plane into bands, one a thread, since Lanczos takes 9 ms for 1080p luma on one.
    fn scale(&mut self, plane: Plane, w: u32, h: u32, dst: &mut [u8]) -> Result<(), String> {
        let (src, kind, filter) = match plane {
            Plane::Luma => (&self.luma, PixelType::U8, FilterType::Lanczos3),
            Plane::Chroma => (&self.chroma, PixelType::U8x2, FilterType::CatmullRom),
        };
        let src = ImageRef::new(self.width, self.height, src, kind).map_err(|e| e.to_string())?;
        self.resizers.resize_with(threads(), Resizer::new);
        let rows = (h as usize).div_ceil(self.resizers.len());
        let row = w as usize * kind.size();
        let bands = dst
            .chunks_mut((rows * row).max(1))
            .zip(&mut self.resizers)
            .enumerate();
        std::thread::scope(|scope| {
            let running: Vec<_> = bands
                .map(|(i, (band, resizer))| {
                    let src = &src;
                    scope.spawn(move || {
                        let deep = band.len().checked_div(row).unwrap_or_default() as u32;
                        let (top, tall) =
                            span((i * rows, deep as usize), (src.height(), h as usize));
                        // The filter still reads past the crop, so bands meet without a seam.
                        let options = ResizeOptions::new()
                            .resize_alg(ResizeAlg::Convolution(filter))
                            .crop(0.0, top, f64::from(src.width()), tall);
                        let mut out =
                            Image::from_slice_u8(w, deep, band, kind).map_err(|e| e.to_string())?;
                        resizer
                            .resize(src, &mut out, &options)
                            .map_err(|e| e.to_string())
                    })
                })
                .collect();
            running.into_iter().try_for_each(|t| {
                t.join()
                    .unwrap_or_else(|_| Err("scaling the picture failed".into()))
            })
        })
    }
}

/// Where `count` output rows from `start` begin in the picture and how tall they are there.
/// Rounding can put the last band's end a hair past the picture, so that's cut off.
fn span((start, count): (usize, usize), (from, to): (u32, usize)) -> (f64, f64) {
    let from = f64::from(from);
    let step = from / to.max(1) as f64;
    let top = start as f64 * step;
    (top, (count as f64 * step).min(from - top))
}

/// Past four, starting the threads costs what they save, and a game wants the rest.
fn threads() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get().clamp(1, 4))
}

pub(crate) const DECODE: usize = 0;
pub(crate) const REPAIR: usize = 1;
pub(crate) const GPU: usize = 2;
pub(crate) const OUTPUT: usize = 3;

fn balance_lut(cast: Option<crate::white::Cast>) -> [[u8; 256]; 3] {
    cast.map_or_else(
        || [std::array::from_fn(|c| c as u8); 3],
        crate::white::balance_lut,
    )
}

fn ms_since(started: Instant) -> f32 {
    started.elapsed().as_secs_f32() * 1000.0
}

#[derive(Clone, Copy)]
enum Plane {
    Luma,
    Chroma,
}

const NO_MODEL: &str = "the super resolution model went missing";

fn frame_of(dst: &mut [u8], f: Format) -> Result<&mut [u8], String> {
    let len = dst.len();
    dst.get_mut(..f.bytes())
        .ok_or_else(|| format!("{len} bytes is too small for a {f:?} frame"))
}

/// Centres `picture` in `dst` with black around it.
fn pad(inner: Format, picture: &[u8], out: Format, dst: &mut [u8]) {
    let (iw, ih) = (inner.width as usize, inner.height as usize);
    let (ow, oh) = (out.width as usize, out.height as usize);
    // Even, so NV12 chroma pairs and YUY2 macropixels stay aligned.
    let left = ow.saturating_sub(iw).div_euclid(2) & !1;
    let top = oh.saturating_sub(ih).div_euclid(2) & !1;
    let place = |src: &[u8], dst: &mut [u8], [from, to, left, top]: [usize; 4], black: [u8; 2]| {
        dst.as_chunks_mut::<2>().0.fill(black);
        for (src, row) in src
            .chunks_exact(from)
            .zip(dst.chunks_exact_mut(to).skip(top))
        {
            if let Some(middle) = row.get_mut(left..left + from) {
                middle.copy_from_slice(src);
            }
        }
    };
    if out.fourcc == YUY2 {
        place(picture, dst, [iw * 2, ow * 2, left * 2, top], [16, 128]);
        return;
    }
    let (src_y, src_uv) = picture.split_at(iw * ih);
    let (dst_y, dst_uv) = dst.split_at_mut(ow * oh);
    place(src_y, dst_y, [iw, ow, left, top], [16; 2]);
    place(src_uv, dst_uv, [iw, ow, left, top.div_euclid(2)], [128; 2]);
}

/// RGBA of exactly what apps get. Halving frames wider than 1280 still covers a 4K screen. A
/// row at a time takes a 1080p frame in 0.8 ms, against 6.3 ms a byte at a time.
pub(crate) fn preview_output(f: Format, frame: &[u8], rgba: &mut Vec<u8>) -> (usize, usize) {
    let (w, h) = (f.width as usize, f.height as usize);
    let step = if w > 1280 { 2 } else { 1 };
    let (pw, ph) = (w.div_euclid(step), h.div_euclid(step));
    rgba.clear();
    rgba.resize(pw * ph * 4, 0);
    if pw == 0 {
        return (pw, ph);
    }
    let rows = rgba.chunks_exact_mut(pw * 4).enumerate();
    if f.fourcc == YUY2 {
        for (py, out) in rows {
            let row = py * step;
            let src = frame
                .get(row * w * 2..(row + 1) * w * 2)
                .unwrap_or_default();
            let pairs = src.as_chunks::<4>().0;
            let out = out.as_chunks_mut::<4>().0;
            if step == 2 {
                for (o, p) in out.iter_mut().zip(pairs) {
                    *o = bt709_limited_to_rgba(p[0], p[1], p[3]);
                }
            } else {
                for (o, p) in out.as_chunks_mut::<2>().0.iter_mut().zip(pairs) {
                    *o = [
                        bt709_limited_to_rgba(p[0], p[1], p[3]),
                        bt709_limited_to_rgba(p[2], p[1], p[3]),
                    ];
                }
            }
        }
        return (pw, ph);
    }
    let (luma, chroma) = frame.split_at(frame.len().min(w * h));
    for (py, out) in rows {
        let row = py * step;
        let half = row.div_euclid(2);
        let y = luma.get(row * w..(row + 1) * w).unwrap_or_default();
        let uv = chroma.get(half * w..(half + 1) * w).unwrap_or_default();
        let (y, uv) = (y.as_chunks::<2>().0, uv.as_chunks::<2>().0);
        let out = out.as_chunks_mut::<4>().0;
        if step == 2 {
            for ((o, y), c) in out.iter_mut().zip(y).zip(uv) {
                *o = bt709_limited_to_rgba(y[0], c[0], c[1]);
            }
        } else {
            for ((o, y), c) in out.as_chunks_mut::<2>().0.iter_mut().zip(y).zip(uv) {
                *o = [
                    bt709_limited_to_rgba(y[0], c[0], c[1]),
                    bt709_limited_to_rgba(y[1], c[0], c[1]),
                ];
            }
        }
    }
    (pw, ph)
}

fn bt709_limited_to_rgba(y: u8, cb: u8, cr: u8) -> [u8; 4] {
    let y = (i32::from(y) - 16) * 298;
    let (cb, cr) = (i32::from(cb) - 128, i32::from(cr) - 128);
    let c = |v: i32| ((v + 128) >> 8).clamp(0, 255) as u8;
    [
        c(y + 459 * cr),
        c(y - 55 * cb - 136 * cr),
        c(y + 541 * cb),
        255,
    ]
}

fn nv12_to_yuy2(nv12: &[u8], w: usize, h: usize, dst: &mut [u8]) {
    let (luma, chroma) = nv12.split_at(w * h);
    let chroma_rows = chroma.chunks_exact(w).flat_map(|uv| [uv, uv]);
    let rows = dst
        .chunks_exact_mut(w * 2)
        .zip(luma.chunks_exact(w))
        .zip(chroma_rows)
        .take(h);
    for ((out, y), uv) in rows {
        let pairs = y.as_chunks::<2>().0.iter().zip(uv.as_chunks::<2>().0);
        for (d, (y, uv)) in out.as_chunks_mut::<4>().0.iter_mut().zip(pairs) {
            *d = [y[0], uv[0], y[1], uv[1]];
        }
    }
}

/// Live view is 1056 by 704 and webcams stop at 4K. A forged huge header costs hundreds of MB.
const SIDES: std::ops::RangeInclusive<usize> = 16..=4096;

fn unreadable(e: &impl std::fmt::Debug) -> String {
    format!("The camera sent a picture that can't be read ({e:?}).")
}

fn check_size(w: usize, h: usize) -> Result<(), String> {
    if SIDES.contains(&w) && SIDES.contains(&h) {
        Ok(())
    } else {
        Err(format!(
            "This camera's pictures are {w} × {h}, and each side has to be between {} and {} pixels. Pick another size in the camera's own settings.",
            SIDES.start(),
            SIDES.end()
        ))
    }
}

/// A picture wider than 16:9 loses its sides even in Whole Picture, so it fills the output apps
/// nearly always pick.
pub(crate) fn crop_size((w, h): (usize, usize), look: Look) -> (usize, usize) {
    let whole = look.fit && w * 9 <= h * 16;
    zoomed(if whole { (w, h) } else { crop_16_9(w, h) }, look.zoom)
}

fn zoomed((w, h): (usize, usize), zoom: u32) -> (usize, usize) {
    if zoom <= 100 {
        return (w, h);
    }
    let zoom = zoom.min(200) as usize;
    (
        (w * 100).div_euclid(zoom) & !1,
        (h * 100).div_euclid(zoom) & !1,
    )
}

fn mirror(f: Format, frame: &mut [u8]) {
    let (w, h) = (f.width as usize, f.height as usize);
    if f.fourcc == YUY2 {
        for row in frame.chunks_exact_mut(w * 2) {
            let pairs = row.as_chunks_mut::<4>().0;
            pairs.reverse();
            for p in pairs {
                p.swap(0, 2);
            }
        }
        return;
    }
    let (luma, chroma) = frame.split_at_mut((w * h).min(frame.len()));
    for row in luma.chunks_exact_mut(w) {
        row.reverse();
    }
    for row in chroma.chunks_exact_mut(w) {
        row.as_chunks_mut::<2>().0.reverse();
    }
}

/// Writes the RGB frame turned clockwise into `dst` and gives its new size, or `None` when it
/// stays the way it is.
fn turned(
    src: &[u8],
    dst: &mut Vec<u8>,
    (w, h): (usize, usize),
    quarters: u32,
) -> Option<(usize, usize)> {
    /// A strip this many rows deep stays in cache while each output row takes from all of them.
    const STRIP: usize = 32;
    let quarters = quarters.rem_euclid(4);
    if quarters == 0 {
        return None;
    }
    dst.resize(src.len(), 0);
    let px = src.as_chunks::<3>().0;
    let out = dst.as_chunks_mut::<3>().0;
    if quarters == 2 {
        for (o, p) in out.iter_mut().zip(px.iter().rev()) {
            *o = *p;
        }
        return Some((w, h));
    }
    for (strip, rows) in px.chunks(w * STRIP).enumerate() {
        for (x, line) in out.chunks_exact_mut(h).enumerate() {
            let column = if quarters == 1 { x } else { w - 1 - x };
            let taken = rows.iter().skip(column).step_by(w);
            let from = strip * STRIP;
            let deep = rows.len().div_euclid(w);
            if quarters == 1 {
                let to = line.get_mut(h - from - deep..h - from).unwrap_or_default();
                to.iter_mut().rev().zip(taken).for_each(|(o, p)| *o = *p);
            } else {
                let to = line.get_mut(from..from + deep).unwrap_or_default();
                to.iter_mut().zip(taken).for_each(|(o, p)| *o = *p);
            }
        }
    }
    Some((h, w))
}

fn crop_16_9(w: usize, h: usize) -> (usize, usize) {
    let even = |v: usize| v & !1;
    if w * 9 <= h * 16 {
        (even(w), even((w * 9).div_euclid(16)))
    } else {
        (even((h * 16).div_euclid(9)), even(h))
    }
}

/// Full-range RGB to limited-range BT.709, in 1/65536ths, as luma, Cb, then Cr.
const TO_BT709: [[i32; 3]; 3] = [
    [11_966, 40_254, 4_064],
    [-6_596, -22_189, 28_784],
    [28_784, -26_145, -2_639],
];

/// `src` starts at the crop's first pixel.
#[expect(unsafe_code, reason = "calling the AVX2 build of the loop")]
fn planes(src: &[u8], stride: usize, width: usize, luma: &mut [u8], chroma: &mut [u8]) {
    #[target_feature(enable = "avx2")]
    fn wide(src: &[u8], stride: usize, width: usize, luma: &mut [u8], chroma: &mut [u8]) {
        plain(src, stride, width, luma, chroma);
    }
    #[expect(
        clippy::inline_always,
        reason = "inlined into the AVX2 build, which only then compiles it for AVX2"
    )]
    #[inline(always)]
    fn plain(src: &[u8], stride: usize, width: usize, luma: &mut [u8], chroma: &mut [u8]) {
        let rows = src
            .chunks(stride)
            .zip(luma.chunks_exact_mut(width))
            .zip(chroma.chunks_exact_mut(width * 2));
        let [y, cb, cr] = TO_BT709;
        for ((src, luma), chroma) in rows {
            let out = luma.iter_mut().zip(chroma.as_chunks_mut::<2>().0);
            for (&[r, g, b], (l, c)) in src.as_chunks::<3>().0.iter().zip(out) {
                let [r, g, b] = [i32::from(r), i32::from(g), i32::from(b)];
                let mix =
                    |m: [i32; 3], from: i32| ((m[0] * r + m[1] * g + m[2] * b + HALF) >> 16) + from;
                *l = mix(y, 16) as u8;
                *c = [mix(cb, 128) as u8, mix(cr, 128) as u8];
            }
        }
    }
    if width == 0 || stride == 0 {
        return;
    }
    let rows = luma.len().div_euclid(width).div_ceil(threads()).max(1);
    let avx2 = std::arch::is_x86_feature_detected!("avx2");
    std::thread::scope(|scope| {
        for ((src, luma), chroma) in src
            .chunks(stride * rows)
            .zip(luma.chunks_mut(width * rows))
            .zip(chroma.chunks_mut(width * 2 * rows))
        {
            scope.spawn(move || {
                if avx2 {
                    // SAFETY: the CPU has AVX2, checked just above.
                    unsafe { wide(src, stride, width, luma, chroma) }
                } else {
                    plain(src, stride, width, luma, chroma);
                }
            });
        }
    });
}

/// Detail this small is left alone, so sharpening doesn't lift grain that calls spend bits on.
/// With ISO 3200 grain the default costs 8% more bits, where 0.35 without it costs 31%.
const CORE: i32 = 8;

#[expect(unsafe_code, reason = "calling the AVX2 build of the loop")]
fn sharpen(luma: &mut [u8], blur: &mut Vec<u8>, w: usize, h: usize, amount: f32) {
    #[target_feature(enable = "avx2")]
    fn wide(out: &mut [u8], around: &[u8], w: usize, k: i32) {
        plain(out, around, w, k);
    }
    /// `around` starts a row above `out` and ends a row below it.
    #[expect(
        clippy::inline_always,
        reason = "inlined into the AVX2 build, which only then compiles it for AVX2"
    )]
    #[inline(always)]
    fn plain(out: &mut [u8], around: &[u8], w: usize, k: i32) {
        let rows = out
            .chunks_exact_mut(w)
            .zip(around.windows(3 * w).step_by(w));
        for (out, around) in rows {
            let (up, rest) = around.split_at(w);
            let (mid, down) = rest.split_at(w);
            let windows = up
                .array_windows()
                .zip(mid.array_windows())
                .zip(down.array_windows());
            for (o, ((&[u0, u1, u2], &[m0, m1, m2]), &[d0, d1, d2])) in
                out.iter_mut().skip(1).zip(windows)
            {
                let sum: u32 = [u0, u1, u2, m0, m1, m2, d0, d1, d2]
                    .into_iter()
                    .map(u32::from)
                    .sum();
                let centre = i32::from(m1);
                let detail = centre - sum.div_euclid(9).cast_signed();
                let detail = detail - detail.clamp(-CORE, CORE);
                *o = (centre + ((detail * k) >> 8)).clamp(16, 235) as u8;
            }
        }
    }
    if w < 3 || h < 3 {
        return;
    }
    blur.clear();
    blur.extend_from_slice(luma);
    let k = (amount * 256.0) as i32;
    let rows = (h - 2).div_ceil(threads());
    let avx2 = std::arch::is_x86_feature_detected!("avx2");
    let inner = luma.get_mut(w..w * (h - 1)).unwrap_or_default();
    std::thread::scope(|scope| {
        for (i, out) in inner.chunks_mut(w * rows).enumerate() {
            let around = blur
                .get(i * rows * w..i * rows * w + out.len() + 2 * w)
                .unwrap_or_default();
            scope.spawn(move || {
                if avx2 {
                    // SAFETY: the CPU has AVX2, checked just above.
                    unsafe { wide(out, around, w, k) }
                } else {
                    plain(out, around, w, k);
                }
            });
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn jpeg_of(w: u16, h: u16, rgb: [u8; 3]) -> Vec<u8> {
        let pixels: Vec<u8> = (0..w as usize * h as usize).flat_map(|_| rgb).collect();
        let mut out = Vec::new();
        let encoder = jpeg_encoder::Encoder::new(&mut out, 95);
        encoder
            .encode(&pixels, w, h, jpeg_encoder::ColorType::Rgb)
            .unwrap();
        out
    }

    fn rendered(rgb: [u8; 3], out: Format) -> Vec<u8> {
        let mut p = Pipeline::default();
        let look = Look {
            sharpen: 0.0,
            ..Look::default()
        };
        p.decode(&jpeg_of(1056, 704, rgb), look).unwrap();
        assert_eq!(p.size(), (1056, 704));
        let mut dst = vec![0; out.bytes()];
        p.render(out, &mut dst).unwrap();
        dst
    }

    fn at(buf: &[u8], i: usize) -> u8 {
        buf.get(i).copied().unwrap()
    }

    fn near(got: u8, want: u8) {
        assert!(
            (i32::from(got) - i32::from(want)).abs() <= 2,
            "got {got}, want {want}"
        );
    }

    #[test]
    fn a_picture_without_its_tables_decodes_the_same() {
        let (w, h) = (64_usize, 48_usize);
        let rgb: Vec<u8> = (0..w * h * 3).map(|i| (i * 7 % 251) as u8).collect();
        let mut jpeg = Vec::new();
        jpeg_encoder::Encoder::new(&mut jpeg, 90)
            .encode(&rgb, w as u16, h as u16, jpeg_encoder::ColorType::Rgb)
            .unwrap();
        let mut bare = Vec::new();
        let (start, mut rest) = jpeg.split_at(2);
        bare.extend(start);
        while let [0xFF, kind, high, low, ..] = *rest
            && kind != 0xDA
        {
            let length = 2 + usize::from(u16::from_be_bytes([high, low]));
            let (segment, after) = rest.split_at(length);
            if kind != 0xC4 {
                bare.extend(segment);
            }
            rest = after;
        }
        bare.extend(rest);
        assert!(bare.len() + 400 < jpeg.len(), "the tables are gone");
        let decoded = |jpeg: &[u8]| {
            let mut p = Pipeline::default();
            p.decode(jpeg, Look::default()).unwrap();
            p.frame().0.to_vec()
        };
        assert_eq!(decoded(&bare), decoded(&jpeg));
    }

    #[test]
    fn a_picture_too_big_says_so() {
        let mut jpeg = Vec::new();
        jpeg_encoder::Encoder::new(&mut jpeg, 50)
            .encode(&vec![9; 4320 * 16], 4320, 16, jpeg_encoder::ColorType::Luma)
            .unwrap();
        let why = Pipeline::default().decode(&jpeg, Look::default());
        assert!(why.is_err_and(|e| e.contains("4320 × 16") && e.contains("4096")));
    }

    #[test]
    fn sharpening_lifts_edges_and_leaves_grain() {
        let (w, h) = (8, 3);
        let mut grain: Vec<u8> = (0..w * h)
            .map(|i| if i % 2 == 0 { 120 } else { 126 })
            .collect();
        let before = grain.clone();
        sharpen(&mut grain, &mut Vec::new(), w, h, 1.0);
        assert_eq!(grain, before);
        let mut edge: Vec<u8> = (0..w * h)
            .map(|i| if i % w < 4 { 60 } else { 180 })
            .collect();
        sharpen(&mut edge, &mut Vec::new(), w, h, 1.0);
        assert!(at(&edge, w + 3) < 60 && at(&edge, w + 4) > 180);
    }

    #[test]
    fn crops_three_by_two_to_sixteen_by_nine() {
        assert_eq!(crop_16_9(1056, 704), (1056, 594));
        assert_eq!(crop_16_9(1920, 1080), (1920, 1080));
        assert_eq!(crop_16_9(800, 300), (532, 300));
    }

    #[test]
    fn zoom_crops_the_middle_before_scaling() {
        assert_eq!(zoomed((1056, 704), 100), (1056, 704));
        assert_eq!(zoomed((1056, 704), 200), (528, 352));
        assert_eq!(zoomed((1056, 594), 150), (704, 396));
        let mut p = Pipeline::default();
        let look = Look {
            zoom: 200,
            ..Look::default()
        };
        p.decode(&jpeg_of(1056, 704, [255, 0, 0]), look).unwrap();
        assert_eq!(p.size(), (528, 352));
    }

    #[test]
    fn mirror_swaps_left_and_right() {
        let f = Format {
            width: 4,
            height: 2,
            fourcc: NV12,
        };
        let mut frame: Vec<u8> = (0..f.bytes()).map(|i| i as u8).collect();
        mirror(f, &mut frame);
        assert_eq!(frame, [3, 2, 1, 0, 7, 6, 5, 4, 10, 11, 8, 9]);
        let f = Format { fourcc: YUY2, ..f };
        let mut frame = vec![10, 128, 20, 130, 30, 132, 40, 134];
        mirror(f, &mut frame);
        assert_eq!(frame, [40, 132, 30, 134, 20, 128, 10, 130]);
    }

    #[test]
    fn turning_moves_every_pixel_where_it_belongs() {
        // Taller than one strip, so a wrong strip offset shows.
        let (w, h) = (5usize, 71usize);
        let src: Vec<u8> = (0..w * h)
            .flat_map(|i| [i.rem_euclid(w) as u8, i.div_euclid(w) as u8, 7])
            .collect();
        for quarters in 1..4 {
            let mut dst = Vec::new();
            let (tw, th) = turned(&src, &mut dst, (w, h), quarters).unwrap();
            assert_eq!((tw, th), if quarters == 2 { (w, h) } else { (h, w) });
            for (i, &[x, y, _]) in dst.as_chunks::<3>().0.iter().enumerate() {
                let (tx, ty) = (i.rem_euclid(tw), i.div_euclid(tw));
                let from = match quarters {
                    1 => (ty, h - 1 - tx),
                    2 => (w - 1 - tx, h - 1 - ty),
                    _ => (w - 1 - ty, tx),
                };
                assert_eq!((x as usize, y as usize), from, "{quarters} at {tx}, {ty}");
            }
        }
        assert_eq!(turned(&src, &mut Vec::new(), (w, h), 0), None);
    }

    #[test]
    fn a_sideways_camera_gets_bars_and_a_square_app_gets_the_whole_picture() {
        let mut p = Pipeline::default();
        let look = Look {
            quarters: 1,
            sharpen: 0.0,
            ..Look::default()
        };
        p.decode(&jpeg_of(640, 360, [255, 0, 0]), look).unwrap();
        assert_eq!(p.size(), (360, 640));
        let out = Format {
            width: 640,
            height: 480,
            fourcc: NV12,
        };
        assert_eq!((p.fit(out).width, p.fit(out).height), (270, 480));
        let mut dst = vec![0; out.bytes()];
        p.render(out, &mut dst).unwrap();
        near(at(&dst, 240 * 640 + 320), 63);
        assert_eq!(at(&dst, 240 * 640 + 100), 16);

        p.decode(
            &jpeg_of(640, 360, [255, 0, 0]),
            Look {
                quarters: 0,
                ..look
            },
        )
        .unwrap();
        assert_eq!((p.fit(out).width, p.fit(out).height), (640, 360));
        for fourcc in [NV12, YUY2] {
            let out = Format { fourcc, ..out };
            let step = if fourcc == YUY2 { 2 } else { 1 };
            let mut dst = vec![0; out.bytes()];
            p.render(out, &mut dst).unwrap();
            assert_eq!(at(&dst, (30 * 640 + 320) * step), 16, "bar above");
            near(at(&dst, (240 * 640 + 320) * step), 63);
            assert_eq!(at(&dst, (450 * 640 + 320) * step), 16, "bar below");
        }
    }

    #[test]
    fn grey_cameras_work() {
        let mut jpeg = Vec::new();
        jpeg_encoder::Encoder::new(&mut jpeg, 95)
            .encode(&[128; 64 * 48], 64, 48, jpeg_encoder::ColorType::Luma)
            .unwrap();
        let mut p = Pipeline::default();
        p.decode(&jpeg, Look::default()).unwrap();
        let (pixels, width) = p.frame();
        assert_eq!((pixels.len(), width), (64 * 48 * 3, 64));
        assert!(pixels.iter().all(|&v| v.abs_diff(128) <= 1));
    }

    #[test]
    fn adjust_works_without_an_nvidia_card() {
        let mut p = Pipeline::default();
        let out = Format {
            width: 640,
            height: 360,
            fourcc: NV12,
        };
        let mut lit = |exposure| {
            p.decode(&jpeg_of(640, 360, [60, 60, 60]), Look::default())
                .unwrap();
            let adjust = Adjust {
                exposure,
                ..Adjust::default()
            };
            p.finish(None, &adjust, false);
            let mut dst = vec![0; out.bytes()];
            p.render(out, &mut dst).unwrap();
            at(&dst, 180 * 640 + 320)
        };
        assert!(lit(1.0) > lit(0.0) + 15);
    }

    #[test]
    fn broken_frame_sizes_are_refused() {
        let mut p = Pipeline::default();
        let look = Look {
            zoom: 150,
            ..Look::default()
        };
        for (width, height) in [(64, 2), (8192, 8192)] {
            let format = capture::Format::Raw {
                pixels: capture::Pixels::Yuy2,
                width,
                height,
                bt709: false,
                full: false,
            };
            assert!(
                p.decode_frame(&[], format, look).is_err(),
                "{width}x{height}"
            );
        }
        let out = Format {
            width: 1280,
            height: 720,
            fourcc: NV12,
        };
        assert!(p.render(out, &mut vec![0; out.bytes()]).is_err());
    }

    #[test]
    fn wide_pictures_crop_instead_of_squashing() {
        let look = Look {
            fit: true,
            zoom: 100,
            ..Look::default()
        };
        assert_eq!(crop_size((2560, 1080), look), (1920, 1080));
        assert_eq!(crop_size((1056, 704), look), (1056, 704));
    }

    #[test]
    fn a_short_frame_keeps_the_last_good_one() {
        let mut p = Pipeline::default();
        let look = Look::default();
        let raw = |width, height| capture::Format::Raw {
            pixels: capture::Pixels::Yuy2,
            width,
            height,
            bt709: false,
            full: false,
        };
        p.decode_frame(&[81, 90, 81, 240].repeat(8 * 16), raw(16, 16), look)
            .unwrap();
        let good = p.frame().0.to_vec();
        assert!(p.decode_frame(&[0; 64], raw(32, 32), look).is_err());
        let (pixels, width) = p.frame();
        assert_eq!((pixels, width), (good.as_slice(), 16));
    }

    #[test]
    fn raw_webcam_frames_land_on_the_same_colours() {
        // BT.601 limited red as a webcam sends it in YUY2, which apps get as BT.709 red.
        let mut p = Pipeline::default();
        let look = Look {
            sharpen: 0.0,
            ..Look::default()
        };
        let yuy2: Vec<u8> = [81, 90, 81, 240].repeat(640 * 720);
        let format = capture::Format::Raw {
            pixels: capture::Pixels::Yuy2,
            width: 1280,
            height: 720,
            bt709: false,
            full: false,
        };
        p.decode_frame(&yuy2, format, look).unwrap();
        assert_eq!(p.size(), (1280, 720));
        let out = Format {
            width: 1920,
            height: 1080,
            fourcc: NV12,
        };
        let mut nv12 = vec![0; out.bytes()];
        p.render(out, &mut nv12).unwrap();
        let uv = 1920 * 1080 + 1920 * 270 + 960;
        near(at(&nv12, 1920 * 540 + 960), 63);
        near(at(&nv12, uv), 102);
        near(at(&nv12, uv + 1), 240);
    }

    /// BT.709 limited red is Y 63, Cb 102, Cr 240.
    #[test]
    fn yuy2_interleaves_luma_and_chroma() {
        let out = Format {
            width: 640,
            height: 360,
            fourcc: YUY2,
        };
        let yuy2 = rendered([255, 0, 0], out);
        let px = (180 * 640 + 320) * 2;
        near(at(&yuy2, px), 63);
        near(at(&yuy2, px + 1), 102);
        near(at(&yuy2, px + 2), 63);
        near(at(&yuy2, px + 3), 240);
    }

    #[test]
    fn a_turn_drops_the_frames_held_from_before_it() {
        let mut p = Pipeline::with_gpu(None);
        let frame = jpeg_of(640, 360, [255, 0, 0]);
        let steps: [(u32, &[u64]); 5] =
            [(0, &[1]), (0, &[1, 2]), (1, &[3]), (3, &[4]), (3, &[4, 5])];
        for (seq, (quarters, expected)) in (1..).zip(steps) {
            let look = Look {
                quarters,
                ..Look::default()
            };
            p.decode(&frame, look).unwrap();
            p.hold(seq);
            let held: Vec<u64> = p.held.iter().map(|h| h.0).collect();
            assert_eq!(held, expected);
        }
    }

    #[test]
    fn every_picture_height_scales_to_every_output() {
        for (w, h, zoom, out) in [
            (720, 480, 100, (640, 480)),
            (1920, 1080, 125, (960, 540)),
            (1056, 704, 110, (640, 360)),
        ] {
            let out = Format {
                width: out.0,
                height: out.1,
                fourcc: NV12,
            };
            let mut p = Pipeline::with_gpu(None);
            let look = Look {
                zoom,
                ..Look::default()
            };
            p.decode(&jpeg_of(w, h, [255, 0, 0]), look).unwrap();
            p.render(out, &mut vec![0; out.bytes()]).unwrap();
        }
        // Every even height a crop can leave, split as any thread count would.
        for from in (16..=2160).step_by(2) {
            for to in [180, 240, 270, 360, 480, 540, 720, 1080_usize] {
                for threads in 1..=4 {
                    let rows = to.div_ceil(threads);
                    for start in (0..to).step_by(rows) {
                        let (top, tall) = span((start, rows.min(to - start)), (from, to));
                        assert!(
                            tall > 0.0 && top + tall <= f64::from(from),
                            "{from} to {to}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn gpu_path_matches_colours() {
        let Some(dir) = std::env::var_os("VIEWFINDER_VFX").map(PathBuf::from) else {
            return;
        };
        let out = Format {
            width: 1920,
            height: 1080,
            fourcc: NV12,
        };
        let mut p = Pipeline::with_gpu(Some(dir));
        let mut dst = vec![0; out.bytes()];
        let bicubic = Look {
            vsr_quality: 0,
            ..Look::default()
        };
        p.decode(
            &jpeg_of(1056, 704, [255, 0, 0]),
            Look {
                vsr_quality: 3,
                vsr_strength: 0.0,
                ..bicubic
            },
        )
        .unwrap();
        p.render(out, &mut dst).unwrap();
        let uv = 1920 * 1080 + 1920 * 270 + 960;
        near(at(&dst, 1920 * 540 + 960), 63);
        near(at(&dst, uv), 102);
        near(at(&dst, uv + 1), 240);

        let pixels = test_pattern();
        let mut jpeg = Vec::new();
        jpeg_encoder::Encoder::new(&mut jpeg, 85)
            .encode(&pixels, 1056, 704, jpeg_encoder::ColorType::Rgb)
            .unwrap();
        p.decode(&jpeg, Look::default()).unwrap();
        p.render(out, &mut dst).unwrap();
        assert!(p.gpu_problem().is_none());

        for (w, h) in [(1280, 720), (640, 360)] {
            let f = Format {
                width: w,
                height: h,
                fourcc: NV12,
            };
            let mut dst = vec![0; f.bytes()];
            p.decode(&jpeg, Look::default()).unwrap();
            p.render(f, &mut dst).unwrap();
            assert!(p.gpu_problem().is_none(), "{w}x{h}: {:?}", p.gpu_problem());
            assert_eq!(
                at(&dst, (h as usize).div_euclid(2) * w as usize),
                16,
                "{w}x{h} has no bar"
            );
        }

        let look = Look {
            fit: false,
            zoom: 200,
            pan: 0.0,
            mirror: true,
            quarters: 2,
            ..Look::default()
        };
        p.decode(&jpeg, look).unwrap();
        p.render(out, &mut dst).unwrap();
        assert!(p.gpu_problem().is_none(), "zoomed: {:?}", p.gpu_problem());
    }

    fn preview_by_pixel(f: Format, frame: &[u8]) -> Vec<u8> {
        let (w, h) = (f.width as usize, f.height as usize);
        let step = if w > 1280 { 2 } else { 1 };
        let at = |i: usize| frame.get(i).copied().unwrap_or_default();
        let mut rgba = Vec::new();
        for py in 0..h.div_euclid(step) {
            let row = py * step;
            for px in 0..w.div_euclid(step) {
                let col = (px * step) & !1;
                let (y, cb, cr) = if f.fourcc == YUY2 {
                    let i = (row * w + col) * 2;
                    (at(i + ((px * step) & 1) * 2), at(i + 1), at(i + 3))
                } else {
                    let uv = w * h + row.div_euclid(2) * w + col;
                    (at(row * w + px * step), at(uv), at(uv + 1))
                };
                rgba.extend_from_slice(&bt709_limited_to_rgba(y, cb, cr));
            }
        }
        rgba
    }

    #[test]
    fn preview_matches_pixel_by_pixel_on_random_frames() {
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut rgba = Vec::new();
        for (width, height) in [(1920, 1080), (1280, 720), (1622, 1082), (640, 360), (2, 2)] {
            for fourcc in [NV12, YUY2] {
                let f = Format {
                    width,
                    height,
                    fourcc,
                };
                for _ in 0..4 {
                    let frame: Vec<u8> = (0..f.bytes())
                        .map(|_| {
                            state ^= state << 13;
                            state ^= state >> 7;
                            state ^= state << 17;
                            (state >> 32) as u8
                        })
                        .collect();
                    let size = preview_output(f, &frame, &mut rgba);
                    let step = if width > 1280 { 2 } else { 1 };
                    assert_eq!(
                        size,
                        (
                            width.div_euclid(step) as usize,
                            height.div_euclid(step) as usize
                        )
                    );
                    assert!(
                        rgba == preview_by_pixel(f, &frame),
                        "{width}x{height} {fourcc:#x}"
                    );
                }
            }
        }
    }

    #[test]
    fn fit_keeps_the_whole_frame_between_black_bars() {
        for fourcc in [NV12, YUY2] {
            let out = Format {
                width: 1920,
                height: 1080,
                fourcc,
            };
            let frame = rendered([255, 0, 0], out);
            // 1056x704 at 1080 tall is 1620 wide, so the bars are 150 pixels each.
            let luma = |x: usize| {
                if fourcc == YUY2 {
                    at(&frame, (540 * 1920 + x) * 2)
                } else {
                    at(&frame, 540 * 1920 + x)
                }
            };
            for x in [0, 149, 1771, 1919] {
                assert_eq!(luma(x), 16, "{fourcc:#x} pixel {x} isn't bar black");
            }
            for x in [152, 960, 1767] {
                near(luma(x), 63);
            }
            if fourcc == NV12 {
                let uv = 1920 * 1080 + 270 * 1920;
                assert_eq!([at(&frame, uv), at(&frame, uv + 1)], [128, 128]);
                near(at(&frame, uv + 960 + 1), 240);
            }
        }
    }

    fn test_pattern() -> Vec<u8> {
        (0..1056 * 704)
            .flat_map(|i: usize| {
                [
                    i.rem_euclid(251) as u8,
                    i.rem_euclid(97) as u8,
                    i.div_euclid(1056).rem_euclid(256) as u8,
                ]
            })
            .collect()
    }

    #[test]
    fn full_frame_fits_well_inside_the_frame_budget() {
        let pixels = test_pattern();
        let mut jpeg = Vec::new();
        jpeg_encoder::Encoder::new(&mut jpeg, 85)
            .encode(&pixels, 1056, 704, jpeg_encoder::ColorType::Rgb)
            .unwrap();
        let out = Format {
            width: 1920,
            height: 1080,
            fourcc: NV12,
        };
        let mut dst = vec![0; out.bytes()];
        let mut p = Pipeline::default();
        p.decode(&jpeg, Look::default()).unwrap();
        p.render(out, &mut dst).unwrap();
        // The fastest three frames, since anything else running on the PC only slows them down,
        // and the search for stuck pixels runs on every third.
        let (ms, stages) = (0..14)
            .map(|_| {
                p.times = [0.0; 4];
                let start = Instant::now();
                for _ in 0..3 {
                    p.decode(&jpeg, Look::default()).unwrap();
                    p.render(out, &mut dst).unwrap();
                }
                (ms_since(start) / 3.0, p.times.map(|t| t / 3.0))
            })
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .unwrap();
        println!("decode + 1080p NV12 render: {ms:.1} ms, by stage {stages:.1?}");
        if !cfg!(debug_assertions) {
            assert!(ms < 20.0, "{ms:.1} ms per frame");
        }
    }
}

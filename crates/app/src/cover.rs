//! The picture someone picked for apps to get while the camera is hidden.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use shared::Format;
use windows::Graphics::Imaging::{
    BitmapAlphaMode, BitmapDecoder, BitmapInterpolationMode, BitmapPixelFormat, BitmapTransform,
    ColorManagementMode, ExifOrientationMode,
};
use windows::Storage::Streams::{DataWriter, InMemoryRandomAccessStream};
use windows::Win32::Foundation::{ERROR_CANCELLED, HWND};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoTaskMemFree, CoUninitialize,
};
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::{
    FOS_FORCEFILESYSTEM, FileOpenDialog, IFileOpenDialog, SIGDN_FILESYSPATH,
};
use windows_core::{HRESULT, w};

use crate::pipeline::{Look, Pipeline};
use crate::store;
use crate::worker::{Hub, lock, log};

/// A copy, so moving the original changes nothing. It holds pixels only, without a photo's place
/// and date.
const FILE: &str = "hidden.png";
/// The biggest size apps can ask for.
const WIDTH: u32 = 1920;
const HEIGHT: u32 = 1080;
const ROW: usize = WIDTH as usize * 3;
const BIGGEST: u64 = 64 << 20;

static ASKING: AtomicBool = AtomicBool::new(false);

/// [`WIDTH`] by [`HEIGHT`] RGB pixels.
pub(crate) struct Cover(Vec<u8>);

impl Cover {
    fn read(data: &[u8]) -> Result<Self, String> {
        let decoded = || -> windows_core::Result<Self> {
            let stream = InMemoryRandomAccessStream::new()?;
            let writer = DataWriter::CreateDataWriter(&stream)?;
            writer.WriteBytes(data)?;
            writer.StoreAsync()?.join()?;
            writer.DetachStream()?;
            stream.Seek(0)?;
            let decoder = BitmapDecoder::CreateAsync(&stream)?.join()?;
            // Scaling comes before a sideways photo is turned.
            let (w, h) = (decoder.PixelWidth()?, decoder.PixelHeight()?);
            let turned = decoder.OrientedPixelWidth()? != w;
            let (fit_w, fit_h) = if turned {
                (HEIGHT, WIDTH)
            } else {
                (WIDTH, HEIGHT)
            };
            let scale = (f64::from(fit_w) / f64::from(w)).min(f64::from(fit_h) / f64::from(h));
            let scaled = |n: u32| ((f64::from(n) * scale).round() as u32).max(1);
            let transform = BitmapTransform::new()?;
            transform.SetInterpolationMode(BitmapInterpolationMode::Fant)?;
            transform.SetScaledWidth(scaled(w))?;
            transform.SetScaledHeight(scaled(h))?;
            let pixels = decoder
                .GetPixelDataTransformedAsync(
                    BitmapPixelFormat::Rgba8,
                    // See-through parts come out black.
                    BitmapAlphaMode::Premultiplied,
                    &transform,
                    ExifOrientationMode::RespectExifOrientation,
                    ColorManagementMode::ColorManageToSRgb,
                )?
                .join()?
                .DetachPixelData()?;
            let (width, height) = if turned { (h, w) } else { (w, h) };
            Ok(Self(centred(&pixels, scaled(width), scaled(height))))
        };
        decoded().map_err(|_| "Windows can't read it as a picture.".to_owned())
    }

    fn png(&self) -> Result<Vec<u8>, String> {
        crate::photo::encode(WIDTH, HEIGHT, &self.0).map_err(|e| e.to_string())
    }

    pub(crate) fn frame(&self, f: Format) -> Result<Vec<u8>, String> {
        let format = capture::Format::Raw {
            pixels: capture::Pixels::Rgb,
            width: WIDTH,
            height: HEIGHT,
            bt709: true,
            full: true,
        };
        let look = Look {
            sharpen: 0.0,
            vsr_quality: 0,
            fix_pixels: false,
            ..Look::default()
        };
        let mut pipeline = Pipeline::default();
        let mut out = vec![0; f.bytes()];
        pipeline.decode_frame(&self.0, format, look)?;
        pipeline.render(f, &mut out)?;
        Ok(out)
    }
}

/// The whole of an RGBA picture on black, as its shape can be anything.
fn centred(rgba: &[u8], width: u32, height: u32) -> Vec<u8> {
    let mut canvas = vec![0; (WIDTH * HEIGHT * 3) as usize];
    let left = WIDTH.saturating_sub(width).div_euclid(2) as usize;
    let top = HEIGHT.saturating_sub(height).div_euclid(2) as usize;
    let rows = canvas.as_chunks_mut::<ROW>().0.iter_mut().skip(top);
    for (row, from) in rows.zip(rgba.chunks_exact(width as usize * 4)) {
        let to = row.as_chunks_mut::<3>().0.iter_mut();
        for (to, &[r, g, b, _]) in to.skip(left).zip(from.as_chunks::<4>().0) {
            *to = [r, g, b];
        }
    }
    canvas
}

/// On a thread of its own, as decoding needs the MTA and the window doesn't have to wait.
pub(crate) fn load(hub: &Arc<Hub>) {
    let (hub, turn) = (Arc::clone(hub), lock(&hub.cover_turn).used);
    let spawned = std::thread::Builder::new().spawn(move || {
        crate::mta();
        read_saved(&hub, turn);
    });
    if let Err(e) = spawned {
        log(&format!("can't load the hidden picture: {e}"));
    }
}

fn read_saved(hub: &Hub, turn: u64) {
    let Some(data) = store::path(FILE).and_then(|p| std::fs::read(p).ok()) else {
        return;
    };
    match Cover::read(&data) {
        Ok(cover) => {
            let now = lock(&hub.cover_turn);
            if now.used == turn {
                *lock(&hub.cover) = Some(Arc::new(cover));
            }
            drop(now);
        }
        Err(e) => log(&format!("can't use the saved hidden picture: {e}")),
    }
}

/// Numbers every pick and removal, so a picture that was slow to read can't undo a later one.
#[derive(Default)]
pub(crate) struct Turn {
    last: u64,
    /// The one whose picture is in use, or that removed it.
    used: u64,
}

impl Turn {
    const fn next(&mut self) -> u64 {
        self.last += 1;
        self.last
    }
}

pub(crate) fn clear(hub: &Hub, persist: bool) {
    let mut turn = lock(&hub.cover_turn);
    turn.used = turn.next();
    *lock(&hub.cover) = None;
    let saved = store::path(FILE).filter(|_| persist);
    let problem = saved.and_then(|p| delete(&p).err());
    drop(turn);
    hub.update(|s| s.cover_problem = problem);
}

fn delete(path: &Path) -> Result<(), String> {
    let gone = |path: &Path| match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    };
    // A write that was cut off can have left most of a photo in the other.
    let (whole, half) = (gone(path), gone(&store::part(path)));
    match whole.and(half) {
        Err(e) => {
            log(&format!("can't delete the hidden picture: {e}"));
            Err("The saved copy couldn't be deleted, so it will be back the next time Viewfinder starts. Press Remove to try again.".into())
        }
        Ok(()) => Ok(()),
    }
}

/// Asks for a picture on a thread of its own, since the window has to keep drawing.
pub(crate) fn pick(hub: &Arc<Hub>, owner: isize, persist: bool) {
    let hub = Arc::clone(hub);
    let spawned = std::thread::Builder::new()
        .name("hidden picture".into())
        .spawn(move || {
            // The window only stops taking clicks once the dialog is up.
            if ASKING.swap(true, Ordering::Relaxed) {
                return;
            }
            let picked = ask(owner);
            ASKING.store(false, Ordering::Relaxed);
            let problem = match picked {
                // Whatever the last one ran into is still so.
                Ok(None) => return,
                Ok(Some(path)) => {
                    crate::mta();
                    let turn = lock(&hub.cover_turn).next();
                    set(&hub, &path, persist, turn);
                    return;
                }
                Err(e) => e.message(),
            };
            hub.update(|s| s.cover_problem = Some(problem));
        });
    if let Err(e) = spawned {
        log(&format!("can't ask for a picture: {e}"));
    }
}

/// Puts a picked picture to use, unless it was removed or a later one took its place while it was
/// read.
fn set(hub: &Hub, path: &Path, persist: bool, turn: u64) {
    let read = read_picked(path);
    let mut now = lock(&hub.cover_turn);
    if now.used > turn {
        return;
    }
    let kept = read.and_then(|(cover, png)| {
        now.used = turn;
        *lock(&hub.cover) = Some(Arc::new(cover));
        if !persist || store::path(FILE).is_some_and(|p| store::write_at(&p, png)) {
            Ok(())
        } else {
            Err("It's in use now, but couldn't be saved for next time.".into())
        }
    });
    hub.update(|s| s.cover_problem = kept.err());
    drop(now);
}

fn read_picked(path: &Path) -> Result<(Cover, Vec<u8>), String> {
    let size = std::fs::metadata(path).map_err(|e| e.to_string())?.len();
    if size > BIGGEST {
        return Err("It's over 64 MB. Pick a smaller one.".into());
    }
    let cover = Cover::read(&std::fs::read(path).map_err(|e| e.to_string())?)?;
    let png = cover.png()?;
    Ok((cover, png))
}

/// Windows' own Open dialog, or `None` if it's cancelled.
#[expect(unsafe_code, reason = "the Open dialog is a COM API")]
fn ask(owner: isize) -> windows_core::Result<Option<PathBuf>> {
    // SAFETY: this thread is new, and is left again below. The dialog needs an STA.
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.ok()?;
    let picked = show(owner);
    // SAFETY: balances the call above, with every COM object already dropped.
    unsafe { CoUninitialize() };
    match picked {
        Err(e) if e.code() == HRESULT::from_win32(ERROR_CANCELLED.0) => Ok(None),
        picked => picked.map(Some),
    }
}

#[expect(unsafe_code, reason = "the Open dialog is a COM API")]
fn show(owner: isize) -> windows_core::Result<PathBuf> {
    let kinds = [COMDLG_FILTERSPEC {
        pszName: w!("Pictures"),
        pszSpec: w!(
            "*.png;*.jpg;*.jpeg;*.jfif;*.bmp;*.gif;*.webp;*.heic;*.heif;*.avif;*.tif;*.tiff"
        ),
    }];
    let owner = HWND(owner as *mut std::ffi::c_void);
    // SAFETY: plain COM calls on a new dialog, with strings that are static.
    unsafe {
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
        dialog.SetTitle(w!("Choose a Hidden Picture"))?;
        dialog.SetFileTypes(&kinds)?;
        dialog.SetOptions(dialog.GetOptions()? | FOS_FORCEFILESYSTEM)?;
        dialog.Show(Some(owner))?;
        let path = dialog.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
        let text = path.to_string();
        CoTaskMemFree(Some(path.0.cast()));
        Ok(PathBuf::from(text?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sideways_photo_is_turned_the_right_way() {
        crate::mta();
        // Orientation 6, which phones write for a photo taken upright.
        let exif = b"MM\0\x2A\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01\0\x06\0\0\0\0\0\0";
        let mut jpeg = Vec::new();
        let mut encoder = jpeg_encoder::Encoder::new(&mut jpeg, 95);
        encoder.add_exif_metadata(exif).unwrap();
        // Red on the left, which that turns to the top.
        let rgb: Vec<u8> = (0..2160_u32 * 1080)
            .flat_map(|i| {
                if i.rem_euclid(2160) < 1080 {
                    [255, 0, 0]
                } else {
                    [0, 0, 255]
                }
            })
            .collect();
        encoder
            .encode(&rgb, 2160, 1080, jpeg_encoder::ColorType::Rgb)
            .unwrap();
        let cover = Cover::read(&jpeg).unwrap();
        let at = |x: usize, y: usize| {
            let pixels = cover.0.as_chunks::<3>().0;
            pixels.get(y * WIDTH as usize + x).copied().unwrap()
        };
        assert!(matches!(at(960, 100), [200..=255, _, 0..60]));
        assert!(matches!(at(960, 980), [0..60, _, 200..=255]));
        assert_eq!((at(680, 540), at(1240, 540)), ([0; 3], [0; 3]));
    }

    #[test]
    fn a_removed_picture_stays_away() {
        crate::mta();
        let dir = std::env::temp_dir().join(format!("viewfinder-cover-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("picked.png");
        std::fs::write(&file, crate::photo::encode(2, 2, &[200; 12]).unwrap()).unwrap();
        let hub = Hub::new(Look::default());
        let next = || lock(&hub.cover_turn).next();
        let has = || lock(&hub.cover).is_some();
        let first = next();
        clear(&hub, false);
        set(&hub, &file, false, first);
        assert!(!has(), "removed while it was read");
        let (slow, bad, last) = (next(), next(), next());
        set(&hub, &dir, false, bad);
        assert!(!has() && lock(&hub.status).cover_problem.is_some());
        set(&hub, &file, false, slow);
        assert!(has(), "one that can't be used doesn't stop it");
        set(&hub, &file, false, last);
        set(&hub, &dir, false, slow);
        assert_eq!(lock(&hub.status).cover_problem, None, "that's over");
        let part = store::part(&file);
        std::fs::write(&part, "half").unwrap();
        assert_eq!(delete(&file), Ok(()));
        assert!(!part.exists());
        assert_eq!(delete(&file), Ok(()), "gone already");
        assert!(delete(&dir).is_err());
        std::fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn a_picked_picture_is_what_apps_get() {
        crate::mta();
        // Red over blue, wider than 16:9 and bigger than apps can ask for.
        let (width, height) = (2400_u32, 600);
        let rgb: Vec<u8> = (0..width * height)
            .flat_map(|i| {
                if i < (width * height).div_euclid(2) {
                    [255, 0, 0]
                } else {
                    [0, 0, 255]
                }
            })
            .collect();
        let png = crate::photo::encode(width, height, &rgb).unwrap();
        let cover = Cover::read(&png).unwrap();
        let again = Cover::read(&cover.png().unwrap()).unwrap();
        assert!(again.0 == cover.0, "the saved copy is the same picture");
        for (width, height, fourcc) in [
            (1920, 1080, shared::NV12),
            (1280, 720, shared::YUY2),
            (640, 360, shared::NV12),
        ] {
            let f = Format {
                width,
                height,
                fourcc,
            };
            let frame = cover.frame(f).unwrap();
            assert_eq!(frame.len(), f.bytes());
            let luma = |down: u32| {
                let step = if fourcc == shared::YUY2 { 2 } else { 1 };
                let at = ((height * down).div_euclid(100) * width + width.div_euclid(2)) * step;
                frame.get(at as usize).copied().unwrap()
            };
            // BT.709 red, then blue, between two black bars.
            for (down, want) in [(5, 16), (40, 63), (60, 32), (95, 16)] {
                assert!(
                    luma(down).abs_diff(want) < 3,
                    "{f:?} at {down}%: {}",
                    luma(down)
                );
            }
        }
        assert!(Cover::read(b"not a picture").is_err());
    }
}

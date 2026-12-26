//! Photos of what apps get, saved as PNG in Pictures.

use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use shared::{Format, YUY2};
use windows::Graphics::Imaging::{BitmapAlphaMode, BitmapEncoder, BitmapPixelFormat};
use windows::Storage::Streams::{DataReader, InMemoryRandomAccessStream};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::UI::Shell::{FOLDERID_Pictures, KF_FLAG_DEFAULT, SHGetKnownFolderPath};

#[expect(unsafe_code, reason = "the path comes back in COM task memory")]
fn folder() -> Option<PathBuf> {
    // SAFETY: the folder id is a static, and the string is freed below.
    let path = unsafe { SHGetKnownFolderPath(&FOLDERID_Pictures, KF_FLAG_DEFAULT, None) }.ok()?;
    // SAFETY: the call succeeded, so this is a NUL-terminated string.
    let text = unsafe { path.to_string() };
    // SAFETY: allocated with CoTaskMemAlloc and owned by this function.
    unsafe { CoTaskMemFree(Some(path.0.cast())) };
    Some(PathBuf::from(text.ok()?).join("Viewfinder"))
}

fn png(f: Format, frame: &[u8]) -> Result<Vec<u8>, String> {
    let pixels = if f.fourcc == YUY2 {
        capture::Pixels::Yuy2
    } else {
        capture::Pixels::Nv12
    };
    let mut rgb = Vec::new();
    capture::convert::to_rgb(pixels, (f.width, f.height), (true, false), frame, &mut rgb)
        .map_err(|e| e.to_string())?;
    encode(f.width, f.height, &rgb).map_err(|e| e.to_string())
}

pub(crate) fn encode(width: u32, height: u32, rgb: &[u8]) -> windows::core::Result<Vec<u8>> {
    let rgba: Vec<u8> = rgb
        .as_chunks::<3>()
        .0
        .iter()
        .flat_map(|&[r, g, b]| [r, g, b, 255])
        .collect();
    let stream = InMemoryRandomAccessStream::new()?;
    let encoder = BitmapEncoder::CreateAsync(BitmapEncoder::PngEncoderId()?, &stream)?.join()?;
    encoder.SetPixelData(
        BitmapPixelFormat::Rgba8,
        BitmapAlphaMode::Ignore,
        width,
        height,
        96.0,
        96.0,
        &rgba,
    )?;
    encoder.FlushAsync()?.join()?;
    let size = stream.Size()? as u32;
    let reader = DataReader::CreateDataReader(&stream.GetInputStreamAt(0)?)?;
    reader.LoadAsync(size)?.join()?;
    let mut bytes = vec![0; size as usize];
    reader.ReadBytes(&mut bytes)?;
    Ok(bytes)
}

/// Writes `data` as `name`.png in `dir`, numbering it if there's one already.
fn write(dir: &Path, name: &str, data: &[u8]) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    for n in 1..100 {
        let name = if n == 1 {
            format!("{name}.png")
        } else {
            format!("{name} ({n}).png")
        };
        let path = dir.join(name);
        match std::fs::File::create_new(&path) {
            Ok(mut file) => {
                let written = file.write_all(data);
                drop(file);
                // A full disk would otherwise leave half a picture behind.
                if written.is_err() {
                    std::fs::remove_file(path).ok();
                }
                return written;
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    Err(ErrorKind::AlreadyExists.into())
}

/// Saves a frame as apps get it, and gives the words for the window.
#[expect(unsafe_code, reason = "reading the clock is a Win32 call")]
pub(crate) fn save(f: Format, frame: &[u8]) -> Result<(), String> {
    // SAFETY: takes nothing.
    let t = unsafe { GetLocalTime() };
    let name = format!(
        "Viewfinder {:04}-{:02}-{:02} {:02}.{:02}.{:02}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
    );
    let data = png(f, frame)?;
    let dir = folder().ok_or("Windows has no Pictures folder")?;
    write(&dir, &name, &data).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_photo_is_a_png_and_never_replaces_one() {
        let f = Format {
            width: 64,
            height: 36,
            fourcc: shared::NV12,
        };
        crate::mta();
        let data = png(f, &vec![128; f.bytes()]).unwrap();
        assert!(data.starts_with(b"\x89PNG\r\n\x1a\n"));
        let dir = std::env::temp_dir().join(format!("viewfinder-photo-{}", std::process::id()));
        write(&dir, "a", &data).unwrap();
        write(&dir, "a", b"second").unwrap();
        assert_eq!(std::fs::read(dir.join("a.png")).unwrap(), data);
        assert_eq!(std::fs::read(dir.join("a (2).png")).unwrap(), b"second");
        std::fs::remove_dir_all(dir).unwrap();
    }
}

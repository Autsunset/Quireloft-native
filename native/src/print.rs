use crate::pdf_source::PdfSource;
use crate::preview::Pixels;
#[cfg(target_os = "linux")]
use quireloft_pdf::imposition::Paper;
use quireloft_pdf::imposition::Settings;
use std::path::Path;

pub enum Job {
    Pdf {
        source: PdfSource,
        pages: Vec<usize>,
        settings: Settings,
        grayscale: bool,
    },
    Image {
        title: String,
        bitmap: Pixels,
    },
}

pub fn export_pdf(
    source: PdfSource,
    pages: &[usize],
    settings: &Settings,
    path: &Path,
) -> Result<(), String> {
    let data = source.read()?;
    crate::files::write_new_with(path, |output| {
        quireloft_pdf::imposition::write_pdf(&data, pages, settings, output)
            .map_err(std::io::Error::other)
    })
    .map_err(|error| error.to_string())
}

#[cfg(target_os = "linux")]
pub fn submit(job: Job) -> Result<bool, String> {
    use image::ImageEncoder;
    use std::process::{Command, Stdio};

    let mut command = Command::new("lp");
    match job {
        Job::Pdf {
            source,
            pages,
            settings,
            grayscale,
        } => {
            let mut file = tempfile::tempfile().map_err(|error| error.to_string())?;
            quireloft_pdf::imposition::write_pdf(&source.read()?, &pages, &settings, &mut file)?;
            std::io::Seek::rewind(&mut file).map_err(|error| error.to_string())?;
            let title = source.path.file_name().unwrap_or(source.path.as_os_str());
            command
                .arg("-t")
                .arg(title)
                .arg("-o")
                .arg("print-scaling=none")
                .stdin(file);
            if let Some(media) = match settings.paper {
                Paper::A4 => Some("media=A4"),
                Paper::Letter => Some("media=Letter"),
                Paper::Original => None,
            } {
                command.arg("-o").arg(media);
            }
            if grayscale {
                command.arg("-o").arg("print-color-mode=monochrome");
            }
        }
        Job::Image { title, bitmap } => {
            let mut png = tempfile::tempfile().map_err(|e| e.to_string())?;
            image::codecs::png::PngEncoder::new(&mut png)
                .write_image(
                    &bitmap.rgba,
                    bitmap.width,
                    bitmap.height,
                    image::ExtendedColorType::Rgba8,
                )
                .map_err(|e| e.to_string())?;
            std::io::Seek::rewind(&mut png).map_err(|e| e.to_string())?;
            command
                .arg("-t")
                .arg(title)
                .arg("-o")
                .arg("fit-to-page")
                .stdin(png);
        }
    }
    let output = command
        .arg("-")
        .stdout(Stdio::null())
        .output()
        .map_err(|error| format!("无法启动系统打印命令 lp · {error}"))?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_owned());
    }
    Ok(true)
}

#[cfg(windows)]
mod windows {
    use super::{Job, Pixels};
    use quireloft_pdf::{imposition, PdfDocument};
    use std::ffi::OsStr;
    use std::mem::size_of;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::GlobalFree;
    use windows_sys::Win32::Graphics::Gdi::*;
    use windows_sys::Win32::Storage::Xps::*;
    use windows_sys::Win32::UI::Controls::Dialogs::*;

    struct Printer(PRINTDLGW);

    impl Drop for Printer {
        fn drop(&mut self) {
            // PrintDlgW gives the caller ownership of these handles even on cancellation.
            unsafe {
                if !self.0.hDC.is_null() {
                    DeleteDC(self.0.hDC);
                }
                if !self.0.hDevMode.is_null() {
                    GlobalFree(self.0.hDevMode);
                }
                if !self.0.hDevNames.is_null() {
                    GlobalFree(self.0.hDevNames);
                }
            }
        }
    }

    pub fn submit(job: Job) -> Result<bool, String> {
        match job {
            Job::Pdf {
                source,
                pages,
                settings,
                grayscale,
            } => {
                let mut composed = Vec::new();
                imposition::write_pdf(&source.read()?, &pages, &settings, &mut composed)?;
                let mut pdf = PdfDocument::new(composed);
                let count = pdf.open("")?;
                let title = source.path.file_name().unwrap_or(source.path.as_os_str());
                print_pages(title, 1, count.min(u16::MAX as usize), grayscale, |page| {
                    let bitmap = pdf.render_page(page, 3.0)?;
                    let (width, height) = (u32::from(bitmap.width), u32::from(bitmap.height));
                    Ok(Pixels {
                        width,
                        height,
                        rgba: bitmap.into_rgba().into(),
                    })
                })
            }
            Job::Image { title, bitmap } => {
                print_pages(OsStr::new(&title), 1, 1, false, |_| Ok(bitmap.clone()))
            }
        }
    }

    fn print_pages(
        title: &OsStr,
        current: usize,
        count: usize,
        grayscale: bool,
        render: impl Fn(usize) -> Result<Pixels, String>,
    ) -> Result<bool, String> {
        let mut printer = Printer(PRINTDLGW {
            lStructSize: size_of::<PRINTDLGW>() as u32,
            Flags: PD_RETURNDC
                | PD_NOSELECTION
                | PD_USEDEVMODECOPIESANDCOLLATE
                | PD_HIDEPRINTTOFILE,
            nMinPage: 1,
            nMaxPage: count as u16,
            nFromPage: current.min(count) as u16,
            nToPage: count as u16,
            nCopies: 1,
            ..Default::default()
        });
        // The dialog configures an HDC for GDI printing. All GDI calls run on this worker.
        unsafe {
            if PrintDlgW(&mut printer.0) == 0 {
                let code = CommDlgExtendedError();
                return if code == 0 {
                    Ok(false)
                } else {
                    Err(format!("无法打开系统打印窗口 · {code:#x}"))
                };
            }
            let hdc = printer.0.hDC;
            if hdc.is_null() {
                return Err("打印机未提供绘图设备。".into());
            }
            let title: Vec<_> = title.encode_wide().chain([0]).collect();
            let doc = DOCINFOW {
                cbSize: size_of::<DOCINFOW>() as i32,
                lpszDocName: title.as_ptr(),
                ..Default::default()
            };
            if StartDocW(hdc, &doc) <= 0 {
                return Err("无法开始打印作业。".into());
            }
            let (first, last) = if printer.0.Flags & PD_PAGENUMS != 0 {
                (
                    usize::from(printer.0.nFromPage).clamp(1, count),
                    usize::from(printer.0.nToPage).clamp(1, count),
                )
            } else {
                (current.min(count), count)
            };
            for page in (first.min(last) - 1)..last {
                if let Err(error) =
                    render(page).and_then(|bitmap| draw_page(hdc, &bitmap, grayscale))
                {
                    AbortDoc(hdc);
                    return Err(error);
                }
            }
            if EndDoc(hdc) <= 0 {
                return Err("无法提交打印作业。".into());
            }
        }
        Ok(true)
    }

    fn draw_page(hdc: HDC, bitmap: &Pixels, grayscale: bool) -> Result<(), String> {
        let (width, height) = (bitmap.width, bitmap.height);
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                biHeight: -(height as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..Default::default()
            },
            ..Default::default()
        };
        // pixels and the bitmap header are kept alive for the synchronous GDI draw call.
        unsafe {
            let paper_w = GetDeviceCaps(hdc, HORZRES as i32);
            let paper_h = GetDeviceCaps(hdc, VERTRES as i32);
            if paper_w <= 0 || paper_h <= 0 || StartPage(hdc) <= 0 {
                return Err("无法创建打印页面。".into());
            }
            let rotate = (width > height) != (paper_w > paper_h);
            let (width, height, pixels) = printer_pixels(bitmap, rotate, grayscale);
            let mut info = info;
            info.bmiHeader.biWidth = width as i32;
            info.bmiHeader.biHeight = -(height as i32);
            let scale =
                (f64::from(paper_w) / f64::from(width)).min(f64::from(paper_h) / f64::from(height));
            let w = (f64::from(width) * scale) as i32;
            let h = (f64::from(height) * scale) as i32;
            SetStretchBltMode(hdc, HALFTONE);
            let rows = StretchDIBits(
                hdc,
                (paper_w - w) / 2,
                (paper_h - h) / 2,
                w,
                h,
                0,
                0,
                width as i32,
                height as i32,
                pixels.as_ptr().cast(),
                &info,
                DIB_RGB_COLORS,
                SRCCOPY,
            );
            if rows <= 0 || EndPage(hdc) <= 0 {
                return Err("无法绘制打印页面。".into());
            }
        }
        Ok(())
    }

    fn printer_pixels(bitmap: &Pixels, rotate: bool, grayscale: bool) -> (u32, u32, Vec<u8>) {
        let (w, h) = (bitmap.width as usize, bitmap.height as usize);
        let mut output = vec![0; bitmap.rgba.len()];
        for (i, pixel) in bitmap.rgba.chunks_exact(4).enumerate() {
            let alpha = u16::from(pixel[3]);
            let white = |c: u8| ((u16::from(c) * alpha + 255 * (255 - alpha)) / 255) as u8;
            let at = if rotate {
                (i % w) * h + h - (i / w) - 1
            } else {
                i
            };
            let (r, g, b) = (white(pixel[0]), white(pixel[1]), white(pixel[2]));
            let bgra = if grayscale {
                let gray =
                    ((299 * u32::from(r) + 587 * u32::from(g) + 114 * u32::from(b)) / 1000) as u8;
                [gray, gray, gray, 0]
            } else {
                [b, g, r, 0]
            };
            output[at * 4..at * 4 + 4].copy_from_slice(&bgra);
        }
        if rotate {
            (bitmap.height, bitmap.width, output)
        } else {
            (bitmap.width, bitmap.height, output)
        }
    }
}

#[cfg(windows)]
pub use windows::submit;

#[cfg(not(any(windows, target_os = "linux")))]
pub fn submit(_job: Job) -> Result<bool, String> {
    Err("当前平台不支持原生打印。".into())
}

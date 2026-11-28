use std::sync::Once;

use png::{BitDepth, ColorType, Encoder};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS,
    DeleteDC, DeleteObject, HBITMAP, HDC, HGDIOBJ, SelectObject,
};
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::GetWindowRect;

use crate::error::{DriverError, Result};

const PW_RENDERFULLCONTENT: u32 = 2;

static DPI_INIT: Once = Once::new();

pub fn ensure_dpi_awareness() {
    DPI_INIT.call_once(|| unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    });
}

struct DcGuard(HDC);

impl Drop for DcGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = DeleteDC(self.0);
            }
        }
    }
}

struct BitmapGuard(HBITMAP);

impl Drop for BitmapGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = DeleteObject(HGDIOBJ(self.0.0));
            }
        }
    }
}

struct SelectGuard {
    dc: HDC,
    prev: HGDIOBJ,
}

impl Drop for SelectGuard {
    fn drop(&mut self) {
        if !self.dc.is_invalid() && !self.prev.is_invalid() {
            unsafe {
                let _ = SelectObject(self.dc, self.prev);
            }
        }
    }
}

pub struct WindowCapture {
    pub rect_left: i32,
    pub rect_top: i32,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

pub fn capture_window_rgba(hwnd: HWND) -> Result<WindowCapture> {
    ensure_dpi_awareness();
    if hwnd.0.is_null() {
        return Err(DriverError::Other(
            "Gemini window handle unavailable.".to_string(),
        ));
    }

    let mut rect = RECT::default();
    unsafe {
        GetWindowRect(hwnd, &mut rect)
            .map_err(|e| DriverError::Other(format!("Could not read Gemini window bounds: {e}")))?;
    }

    let w = (rect.right - rect.left).max(1) as u32;
    let h = (rect.bottom - rect.top).max(1) as u32;

    unsafe {
        let mem_dc = CreateCompatibleDC(None);
        if mem_dc.is_invalid() {
            return Err(DriverError::Other(
                "CreateCompatibleDC failed for screenshot.".to_string(),
            ));
        }
        let _dc_guard = DcGuard(mem_dc);

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                biHeight: -(h as i32), // top-down DIB
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };

        let mut bits_ptr: *mut std::ffi::c_void = std::ptr::null_mut();
        let hbm = CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0)
            .map_err(|e| DriverError::Other(format!("CreateDIBSection failed: {e}")))?;
        let _bm_guard = BitmapGuard(hbm);

        if bits_ptr.is_null() {
            return Err(DriverError::Other(
                "CreateDIBSection returned null pixel buffer.".to_string(),
            ));
        }

        let prev = SelectObject(mem_dc, HGDIOBJ(hbm.0));
        let _sel_guard = SelectGuard { dc: mem_dc, prev };

        if !PrintWindow(hwnd, mem_dc, PRINT_WINDOW_FLAGS(PW_RENDERFULLCONTENT)).as_bool() {
            return Err(DriverError::Other(
                "PrintWindow failed for Gemini window.".to_string(),
            ));
        }

        let total_bytes = (w as usize) * (h as usize) * 4;
        let src = std::slice::from_raw_parts(bits_ptr as *const u8, total_bytes);
        let mut rgba = Vec::with_capacity(total_bytes);
        for px in src.chunks_exact(4) {
            // DIB is BGRA; force opaque alpha so non-DWM regions never render transparent.
            rgba.extend_from_slice(&[px[2], px[1], px[0], 255]);
        }

        Ok(WindowCapture {
            rect_left: rect.left,
            rect_top: rect.top,
            width: w,
            height: h,
            rgba,
        })
    }
}

pub fn encode_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    {
        let mut encoder = Encoder::new(&mut out, width, height);
        encoder.set_color(ColorType::Rgba);
        encoder.set_depth(BitDepth::Eight);
        let mut writer = encoder
            .write_header()
            .map_err(|e| DriverError::Other(format!("PNG header error: {e}")))?;
        writer
            .write_image_data(rgba)
            .map_err(|e| DriverError::Other(format!("PNG encode error: {e}")))?;
    }
    Ok(out)
}

pub fn crop_rgba(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
) -> Vec<u8> {
    let x_end = (x + w).min(src_w);
    let y_end = (y + h).min(src_h);
    let out_w = x_end.saturating_sub(x) as usize;
    let out_h = y_end.saturating_sub(y) as usize;
    let mut out = Vec::with_capacity(out_w * out_h * 4);
    let stride = (src_w as usize) * 4;
    for row in y as usize..y_end as usize {
        let start = row * stride + (x as usize) * 4;
        let end = start + out_w * 4;
        out.extend_from_slice(&src[start..end]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_and_crops_rgba_to_valid_png() {
        let mut rgba = Vec::with_capacity(4 * 4 * 4);
        for y in 0..4u8 {
            for x in 0..4u8 {
                rgba.extend_from_slice(&[x * 50, y * 50, 128, 255]);
            }
        }
        let cropped = crop_rgba(&rgba, 4, 4, 1, 1, 2, 2);
        assert_eq!(cropped.len(), 2 * 2 * 4);
        let png = encode_png(2, 2, &cropped).unwrap();
        assert_eq!(&png[0..8], b"\x89PNG\r\n\x1a\n");
    }
}

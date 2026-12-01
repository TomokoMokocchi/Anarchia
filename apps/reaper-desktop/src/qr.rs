//! QR codes as images: read one from a screenshot/photo (friend strings, server invites), and save
//! one as a PNG. Lets people share codes without a clipboard (e.g. the Anarchia VM).
use std::path::Path;

/// The text in the (first readable) QR code in an image file.
pub fn read(path: &Path) -> Result<String, String> {
    let img = image::open(path).map_err(|e| format!("can't open the image: {e}"))?;
    // Big screenshots: scale down a bit first (faster, and the reader copes better).
    let img = if img.width() > 2400 { img.resize(2400, 2400 * img.height() / img.width().max(1), image::imageops::FilterType::Triangle) } else { img };
    let g = img.to_luma8();
    let (w, h) = (g.width() as usize, g.height() as usize);
    let mut prep = rqrr::PreparedImage::prepare_from_greyscale(w, h, |x, y| g.get_pixel(x as u32, y as u32).0[0]);
    for grid in prep.detect_grids() {
        if let Ok((_, text)) = grid.decode() { if !text.trim().is_empty() { return Ok(text.trim().to_string()); } }
    }
    Err("no QR code found in that image".into())
}

/// Save `text` as a QR code PNG (black on white, with the standard white margin).
pub fn save_png(matrix: &[Vec<bool>], path: &Path) -> Result<(), String> {
    let (n, px, quiet) = (matrix.len() as u32, 8u32, 4u32);
    let size = (n + quiet * 2) * px;
    let img = image::GrayImage::from_fn(size, size, |x, y| {
        let (mx, my) = (x / px, y / px);
        let dark = mx >= quiet && my >= quiet && mx < n + quiet && my < n + quiet && matrix[(my - quiet) as usize][(mx - quiet) as usize];
        image::Luma([if dark { 0 } else { 255 }])
    });
    img.save(path).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    #[test]
    fn round_trip() {
        let text = "anarchia1:hello-qr-test-0123456789";
        let m = reaper_core::friend::Invite::qr_matrix(text).unwrap();
        let p = std::env::temp_dir().join(format!("anarchia-qr-{}.png", std::process::id()));
        super::save_png(&m, &p).unwrap();
        assert_eq!(super::read(&p).unwrap(), text);
        let _ = std::fs::remove_file(p);
    }
}

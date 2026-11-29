//! Pictures in, tensors out.

use std::io::Cursor;

use base64::Engine;
use image::imageops::FilterType;
use image::{ImageReader, Limits, RgbImage};
use starbooru_core::people_ai::{Letterbox, Rect};

/// The server sends pictures of 1536 px at most.
const MAX_DECODE_BYTES: u64 = 256 * 1024 * 1024;

pub fn decode(base64_jpeg: &str) -> Result<RgbImage, String> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(base64_jpeg)
        .map_err(|_| "not a picture".to_string())?;
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|_| "not a picture".to_string())?;
    let mut limits = Limits::default();
    limits.max_alloc = Some(MAX_DECODE_BYTES);
    reader.limits(limits);
    reader
        .decode()
        .map(|i| i.to_rgb8())
        .map_err(|_| "not a picture".to_string())
}

/// Channels first, 0 to 1, stretched to a square with `filter`.
pub fn stretched_chw(image: &RgbImage, size: u32, filter: FilterType) -> (Vec<i64>, Vec<f32>) {
    let small = image::imageops::resize(image, size, size, filter);
    let side = i64::from(size);
    let pixels = small.as_raw();
    let mut data = Vec::with_capacity(pixels.len());
    for channel in 0..3 {
        data.extend(
            pixels
                .iter()
                .skip(channel)
                .step_by(3)
                .map(|&v| f32::from(v) / 255.0),
        );
    }
    (vec![1, 3, side, side], data)
}

/// The picture on a white square, at `size`².
fn padded(image: &RgbImage, size: u32) -> RgbImage {
    let side = image.width().max(image.height()).max(1);
    let mut square = RgbImage::from_pixel(side, side, image::Rgb([255, 255, 255]));
    let (x, y) = (
        i64::from((side - image.width()) / 2),
        i64::from((side - image.height()) / 2),
    );
    image::imageops::replace(&mut square, image, x, y);
    image::imageops::resize(&square, size, size, FilterType::CatmullRom)
}

/// Channels first in the order given, padded to a white square, with each
/// channel's 0 to 1 shifted by `mean` and scaled by `std`.
pub fn padded_chw(
    image: &RgbImage,
    size: u32,
    order: [usize; 3],
    mean: [f32; 3],
    std: [f32; 3],
) -> (Vec<i64>, Vec<f32>) {
    let small = padded(image, size);
    let pixels = small.as_raw();
    let mut data = Vec::with_capacity(pixels.len());
    for ((channel, mean), std) in order.into_iter().zip(mean).zip(std) {
        data.extend(
            pixels
                .iter()
                .skip(channel)
                .step_by(3)
                .map(|&v| (f32::from(v) / 255.0 - mean) / std),
        );
    }
    let side = i64::from(size);
    (vec![1, 3, side, side], data)
}

/// Channels last, blue first, 0 to 255, padded to a white square.
pub fn padded_bgr_hwc(image: &RgbImage, size: u32) -> (Vec<i64>, Vec<f32>) {
    let data = padded(image, size)
        .pixels()
        .flat_map(|p| [f32::from(p.0[2]), f32::from(p.0[1]), f32::from(p.0[0])])
        .collect();
    let side = i64::from(size);
    (vec![1, side, side, 3], data)
}

/// The picture fitted in a white `size`² square, centred: RGB channels
/// first, with each channel's 0 to 1 shifted by `mean` and scaled by `std`.
pub fn fitted_chw(
    image: &RgbImage,
    size: u32,
    mean: [f32; 3],
    std: [f32; 3],
) -> (Vec<i64>, Vec<f32>) {
    let (w, h) = image.dimensions();
    let canvas = if (w, h) == (size, size) {
        image.clone()
    } else {
        let scale =
            (f64::from(size) / f64::from(w.max(1))).min(f64::from(size) / f64::from(h.max(1)));
        let nw = ((f64::from(w) * scale) as u32).clamp(1, size);
        let nh = ((f64::from(h) * scale) as u32).clamp(1, size);
        let small = image::imageops::resize(image, nw, nh, FilterType::CatmullRom);
        let mut canvas = RgbImage::from_pixel(size, size, image::Rgb([255, 255, 255]));
        let (x, y) = (i64::from((size - nw) / 2), i64::from((size - nh) / 2));
        image::imageops::replace(&mut canvas, &small, x, y);
        canvas
    };
    let pixels = canvas.as_raw();
    let mut data = Vec::with_capacity(pixels.len());
    for (channel, (m, s)) in mean.into_iter().zip(std).enumerate() {
        data.extend(
            pixels
                .iter()
                .skip(channel)
                .step_by(3)
                .map(|&v| (f32::from(v) / 255.0 - m) / s),
        );
    }
    let side = i64::from(size);
    (vec![1, 3, side, side], data)
}

/// The picture fit into `fit` pixels and put in the top-left corner of a
/// `side`² square of `fill`: channels first in the order given, each value
/// times `scale`. With the [`Letterbox`] that maps boxes back.
pub fn letterboxed_chw(
    image: &RgbImage,
    fit: u32,
    side: u32,
    fill: u8,
    order: [usize; 3],
    scale: f32,
) -> (Letterbox, Vec<i64>, Vec<f32>) {
    let fit = fit.clamp(1, side.max(1));
    let side = side.max(1);
    let lb = Letterbox::new(image.width(), image.height(), fit);
    let small = image::imageops::resize(image, lb.width, lb.height, FilterType::Triangle);
    let mut canvas = RgbImage::from_pixel(side, side, image::Rgb([fill; 3]));
    image::imageops::replace(&mut canvas, &small, 0, 0);
    let pixels = canvas.as_raw();
    let mut data = Vec::with_capacity(pixels.len());
    for channel in order {
        data.extend(
            pixels
                .iter()
                .skip(channel)
                .step_by(3)
                .map(|&v| f32::from(v) * scale),
        );
    }
    let s = i64::from(side);
    (lb, vec![1, 3, s, s], data)
}

/// A part of the picture, as a picture of its own.
pub fn crop(image: &RgbImage, rect: Rect) -> RgbImage {
    image::imageops::crop_imm(image, rect.x, rect.y, rect.w.max(1), rect.h.max(1)).to_image()
}

/// A square grey crop for Manga OCR: channels first, -1 to 1.
pub fn ocr_crop(
    image: &RgbImage,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    size: u32,
) -> (Vec<i64>, Vec<f32>) {
    let crop = image::imageops::crop_imm(image, x, y, w.max(1), h.max(1)).to_image();
    let small = image::imageops::resize(&crop, size, size, FilterType::Triangle);
    let grey: Vec<f32> = small
        .pixels()
        .map(|p| {
            let [r, g, b] = p.0;
            let luma = (299 * u32::from(r) + 587 * u32::from(g) + 114 * u32::from(b)) / 1000;
            (luma as f32 / 255.0 - 0.5) / 0.5
        })
        .collect();
    let mut data = Vec::with_capacity(grey.len().saturating_mul(3));
    for _ in 0..3 {
        data.extend_from_slice(&grey);
    }
    let side = i64::from(size);
    (vec![1, 3, side, side], data)
}

/// A repeatable picture with some detail, for timing models.
pub fn generated(width: u32, height: u32) -> RgbImage {
    RgbImage::from_fn(width, height, |x, y| {
        let wave = (x.wrapping_mul(7) ^ y.wrapping_mul(13)) & 0xff;
        image::Rgb([
            (x.wrapping_mul(255) / width.max(1)) as u8,
            (y.wrapping_mul(255) / height.max(1)) as u8,
            wave as u8,
        ])
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rubbish_is_not_a_picture() {
        assert!(decode("AAAA").is_err());
        assert!(decode("not base64 !").is_err());
    }

    #[test]
    fn tensors_have_the_shape_they_claim() {
        let image = generated(30, 10);
        let (shape, data) = stretched_chw(&image, 8, FilterType::CatmullRom);
        assert_eq!(shape, [1, 3, 8, 8]);
        assert_eq!(data.len(), 3 * 8 * 8);
        assert!(data.iter().all(|v| (0.0..=1.0).contains(v)));
        let (shape, data) = padded_bgr_hwc(&image, 8);
        assert_eq!(shape, [1, 8, 8, 3]);
        assert_eq!(data.len(), 3 * 8 * 8);
        // The padding is white.
        assert_eq!(data.first(), Some(&255.0));
        let (shape, data) = padded_chw(&image, 8, [2, 1, 0], [0.5; 3], [0.5; 3]);
        assert_eq!(shape, [1, 3, 8, 8]);
        assert_eq!(data.len(), 3 * 8 * 8);
        assert_eq!(data.first(), Some(&1.0));
        let (shape, data) = ocr_crop(&image, 2, 2, 5, 5, 8);
        assert_eq!(shape, [1, 3, 8, 8]);
        assert!(data.iter().all(|v| (-1.0..=1.0).contains(v)));
    }

    #[test]
    fn channels_come_in_the_order_asked() {
        let red = RgbImage::from_pixel(2, 2, image::Rgb([255, 0, 0]));
        let (_, rgb) = padded_chw(&red, 2, [0, 1, 2], [0.0; 3], [1.0; 3]);
        assert_eq!(rgb.first(), Some(&1.0));
        assert_eq!(rgb.last(), Some(&0.0));
        let (_, bgr) = padded_chw(&red, 2, [2, 1, 0], [0.0; 3], [1.0; 3]);
        assert_eq!(bgr.first(), Some(&0.0));
        assert_eq!(bgr.last(), Some(&1.0));
    }

    #[test]
    fn letterboxes_go_in_the_corner() {
        let wide = RgbImage::from_pixel(40, 20, image::Rgb([255, 0, 0]));
        let (lb, shape, data) = letterboxed_chw(&wide, 8, 10, 0, [2, 1, 0], 1.0);
        assert_eq!((lb.width, lb.height), (8, 4));
        assert_eq!(shape, [1, 3, 10, 10]);
        assert_eq!(data.len(), 3 * 10 * 10);
        // Blue first: the picture's blue is 0, its red 255; the rest is fill.
        let red = &data[200..300];
        assert_eq!(red[0], 255.0);
        assert_eq!(red[7], 255.0);
        assert_eq!(red[8], 0.0);
        assert_eq!(red[4 * 10], 0.0);
        let (_, _, scaled) = letterboxed_chw(&wide, 64, 10, 114, [0, 1, 2], 0.5);
        assert_eq!(scaled.len(), 300);
        assert_eq!(scaled[0], 127.5);
        assert_eq!(scaled[299], 57.0);
        let cut = crop(
            &wide,
            Rect {
                x: 39,
                y: 19,
                w: 10,
                h: 10,
            },
        );
        assert!(cut.width() >= 1 && cut.height() >= 1);
    }

    #[test]
    fn crops_past_the_edge_stay_inside() {
        let image = generated(10, 10);
        let (_, data) = ocr_crop(&image, 50, 50, 500, 0, 4);
        assert_eq!(data.len(), 3 * 4 * 4);
    }
}

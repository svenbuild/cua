// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Downscale window captures without PNG round trips.
//!
//! The results are pixel for pixel those of `image::imageops::resize`: the
//! same weights, summed in the same order in `f32`. The `image` crate sums
//! one pixel at a time down the columns of the whole frame; this walks rows,
//! which the CPU cache and the vectorizer can follow.

use anyhow::{anyhow, Result};
use cua_driver_core::image_utils::{
    encode_rgba_to_png, resize_png_if_needed, CapturedImage, ScreenshotEncoding,
};
use image::{ColorType, ImageDecoder};

const CHANNELS: usize = 4;
/// Most threads one resize uses.
const THREADS: usize = 4;

/// The filters the captures use, as `image::imageops::FilterType` names them.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Filter {
    Lanczos3,
    Triangle,
}

impl Filter {
    fn support(self) -> f32 {
        match self {
            Self::Lanczos3 => 3.0,
            Self::Triangle => 1.0,
        }
    }

    fn weight(self, x: f32) -> f32 {
        fn sinc(t: f32) -> f32 {
            let a = t * std::f32::consts::PI;
            if t == 0.0 {
                1.0
            } else {
                a.sin() / a
            }
        }
        match self {
            Self::Lanczos3 if x.abs() < 3.0 => sinc(x) * sinc(x / 3.0),
            Self::Triangle if x.abs() < 1.0 => 1.0 - x.abs(),
            _ => 0.0,
        }
    }
}

/// For each output position, the first input position and the weights of the
/// inputs from there on.
fn weights(input: u32, output: u32, filter: Filter) -> Vec<(usize, Vec<f32>)> {
    let ratio = input as f32 / output as f32;
    let scale = if ratio < 1.0 { 1.0 } else { ratio };
    let support = filter.support() * scale;
    (0..output)
        .map(|position| {
            let center = (position as f32 + 0.5) * ratio;
            let left = ((center - support).floor() as i64).clamp(0, i64::from(input) - 1);
            let right = ((center + support).ceil() as i64).clamp(left + 1, i64::from(input));
            let center = center - 0.5;
            let mut weights: Vec<f32> = (left..right)
                .map(|i| filter.weight((i as f32 - center) / scale))
                .collect();
            let mut sum = 0.0;
            for weight in &weights {
                sum += weight;
            }
            for weight in &mut weights {
                *weight /= sum;
            }
            (left as usize, weights)
        })
        .collect()
}

/// `value.clamp(0, 255)` rounded half up, as `f32::round` does for these.
fn to_u8(value: f32) -> u8 {
    let value = value.clamp(0.0, 255.0);
    let whole = value as i32;
    (whole + i32::from(value - whole as f32 >= 0.5)) as u8
}

/// Add up `rows`, each times its weight, column by column into `sums`.
fn weigh_rows(rows: &[(f32, &[u8])], sums: &mut [f32]) {
    // A block fits the CPU registers, so its sums are stored only once.
    const BLOCK: usize = 16;
    let blocks = sums.len() / BLOCK;
    for block in 0..blocks {
        let range = block * BLOCK..(block + 1) * BLOCK;
        let mut block = [0f32; BLOCK];
        for (weight, row) in rows {
            for (sum, value) in block.iter_mut().zip(&row[range.clone()]) {
                *sum += f32::from(*value) * weight;
            }
        }
        sums[range].copy_from_slice(&block);
    }
    for column in blocks * BLOCK..sums.len() {
        let mut sum = 0.0;
        for (weight, row) in rows {
            sum += f32::from(row[column]) * weight;
        }
        sums[column] = sum;
    }
}

/// Resize RGBA `pixels` from `from` to exactly `to`.
pub(crate) fn resize_rgba(
    pixels: Vec<u8>,
    from: (u32, u32),
    to: (u32, u32),
    filter: Filter,
) -> Result<Vec<u8>> {
    let stride = from.0 as usize * CHANNELS;
    if from.0 == 0 || from.1 == 0 || pixels.len() != stride * from.1 as usize {
        return Err(anyhow!("invalid RGBA buffer for {}x{}", from.0, from.1));
    }
    if from == to {
        return Ok(pixels);
    }
    let out_stride = to.0 as usize * CHANNELS;
    let mut out = vec![0; out_stride * to.1 as usize];
    if out.is_empty() {
        return Ok(out);
    }
    let columns = weights(from.0, to.0, filter);
    let rows = weights(from.1, to.1, filter);
    let resize_rows = |rows: &[(usize, Vec<f32>)], out: &mut [u8]| {
        let mut tall = vec![0f32; stride];
        let mut wide = vec![0f32; out_stride];
        for ((top, weights), out) in rows.iter().zip(out.chunks_exact_mut(out_stride)) {
            let sources = pixels[top * stride..].chunks_exact(stride);
            let sources: Vec<_> = weights.iter().copied().zip(sources).collect();
            weigh_rows(&sources, &mut tall);
            for ((left, weights), wide) in columns.iter().zip(wide.chunks_exact_mut(CHANNELS)) {
                let mut sums = [0f32; CHANNELS];
                let sources = tall[left * CHANNELS..].chunks_exact(CHANNELS);
                for (weight, source) in weights.iter().zip(sources) {
                    for channel in 0..CHANNELS {
                        sums[channel] += source[channel] * weight;
                    }
                }
                wide.copy_from_slice(&sums);
            }
            for (out, value) in out.iter_mut().zip(&wide) {
                *out = to_u8(*value);
            }
        }
    };
    // Every output row depends on the input alone.
    let threads = std::thread::available_parallelism().map_or(1, |cores| cores.get().min(THREADS));
    let share = rows.len().div_ceil(threads);
    let shares = std::sync::Mutex::new(rows.chunks(share).zip(out.chunks_mut(share * out_stride)));
    let work = || loop {
        let next = shares.lock().unwrap().next();
        let Some((rows, out)) = next else {
            break;
        };
        resize_rows(rows, out);
    };
    std::thread::scope(|scope| {
        for _ in 1..threads {
            // Without a free thread the others do its share.
            let _ = std::thread::Builder::new().spawn_scoped(scope, work);
        }
        work();
    });
    Ok(out)
}

/// The size `resize_png_if_needed(_, max_dim)` gives a `size` image, or
/// `None` when it leaves the image alone (`max_dim` 0 is no limit).
fn capped_size((w, h): (u32, u32), max_dim: u32) -> Option<(u32, u32)> {
    if max_dim == 0 || (w <= max_dim && h <= max_dim) {
        return None;
    }
    let scale = f64::from(max_dim) / f64::from(w.max(h));
    let wanted = [w, h].map(|side| (f64::from(side) * scale).round());
    // `DynamicImage::resize` fits the image into the wanted box once more.
    let ratio = (wanted[0] / f64::from(w)).min(wanted[1] / f64::from(h));
    let [w, h] = [w, h].map(|side| ((f64::from(side) * ratio).round() as u32).max(1));
    Some((w, h))
}

fn decode_rgba(png: &[u8]) -> Result<Option<Vec<u8>>> {
    let decoder = image::codecs::png::PngDecoder::new(std::io::Cursor::new(png))?;
    if decoder.color_type() != ColorType::Rgba8 {
        return Ok(None);
    }
    let mut pixels = vec![0u8; decoder.total_bytes() as usize];
    decoder.read_image(&mut pixels)?;
    Ok(Some(pixels))
}

/// Resize an RGBA `png` to exactly `to`, as decoding it, resizing it with the
/// `image` crate and encoding it again would. `None` for any other PNG.
pub(crate) fn resize_png_exact(
    png: &[u8],
    to: (u32, u32),
    filter: Filter,
) -> Result<Option<Vec<u8>>> {
    let from = cua_driver_core::image_utils::png_dimensions(png)?;
    let Some(pixels) = decode_rgba(png)? else {
        return Ok(None);
    };
    let pixels = resize_rgba(pixels, from, to, filter)?;
    encode_rgba_to_png(&pixels, to.0, to.1).map(Some)
}

/// Encode a capture for delivery: long edge at most `max_dim` (0: no limit),
/// then at most what `cap` answers for that size. The bytes are those of
/// `image.encode(max_dim, Png)` followed by `resize_png_if_needed(_, cap)`,
/// but the pixels are encoded once, at the end.
pub(crate) fn encode_png_capped(
    image: CapturedImage,
    max_dim: u32,
    cap: impl FnOnce(u32, u32) -> Option<u32>,
) -> Result<(Vec<u8>, u32, u32)> {
    let native = image.dimensions()?;
    let first = capped_size(native, max_dim).unwrap_or(native);
    let cap = cap(first.0, first.1);
    let last = cap
        .and_then(|edge| capped_size(first, edge))
        .unwrap_or(first);
    let pixels = match &image {
        // Nothing to resize: a PNG stays as it is, pixels are encoded below.
        CapturedImage::Png(_) if last == native => return image.encode(0, ScreenshotEncoding::Png),
        CapturedImage::Png(png) => decode_rgba(png)?,
        CapturedImage::Rgba(_) => None,
    };
    let pixels = match (image, pixels) {
        (CapturedImage::Rgba(frame), _) => frame.rgba,
        (_, Some(pixels)) => pixels,
        // A PNG without alpha (ImageMagick, GNOME) keeps its color type.
        (image, None) => {
            let (png, w, h) = image.encode(max_dim, ScreenshotEncoding::Png)?;
            let Some(edge) = cap else {
                return Ok((png, w, h));
            };
            let png = resize_png_if_needed(&png, edge)?;
            return Ok((png, last.0, last.1));
        }
    };
    let pixels = resize_rgba(pixels, native, first, Filter::Lanczos3)?;
    let pixels = resize_rgba(pixels, first, last, Filter::Lanczos3)?;
    Ok((encode_rgba_to_png(&pixels, last.0, last.1)?, last.0, last.1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_driver_core::image_utils::{png_dimensions, RgbaFrame};
    use image::imageops::FilterType;

    /// Edges, gradients, noise and partial alpha, from a fixed seed.
    fn frame(width: u32, height: u32) -> RgbaFrame {
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let mut rgba = Vec::new();
        for y in 0..height {
            for x in 0..width {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                let noise = seed.to_le_bytes();
                rgba.extend_from_slice(&match (x / 16 + y / 16) % 4 {
                    0 => [255, 255, 255, 255],
                    1 => [0, 0, 0, 255],
                    2 => [(x % 256) as u8, (y % 256) as u8, 128, 255],
                    _ => [noise[0], noise[1], noise[2], noise[3]],
                });
            }
        }
        RgbaFrame {
            width,
            height,
            rgba,
        }
    }

    #[test]
    fn resized_pixels_equal_the_image_crate() {
        let sizes = [
            ((300, 200), (157, 105)),
            ((301, 199), (300, 198)),
            ((64, 300), (17, 80)),
            ((40, 30), (100, 75)),
            ((5, 3), (1, 1)),
            ((1, 90), (1, 45)),
        ];
        for (from, to) in sizes {
            for (filter, reference) in [
                (Filter::Lanczos3, FilterType::Lanczos3),
                (Filter::Triangle, FilterType::Triangle),
            ] {
                let frame = frame(from.0, from.1);
                let image = image::RgbaImage::from_raw(from.0, from.1, frame.rgba.clone()).unwrap();
                let expected = image::imageops::resize(&image, to.0, to.1, reference).into_raw();
                let actual = resize_rgba(frame.rgba, from, to, filter).unwrap();
                assert!(actual == expected, "{from:?} -> {to:?} {filter:?}");
            }
        }
    }

    #[test]
    fn rounding_equals_f32_round() {
        for bits in (0..256 * 4096).map(|step| step as f32 / 4096.0) {
            for value in [bits, bits.next_down(), bits.next_up(), -bits] {
                let expected = value.clamp(0.0, 255.0).round() as u8;
                assert_eq!(to_u8(value), expected, "{value}");
            }
        }
    }

    #[test]
    fn an_exact_png_resize_is_byte_identical_to_the_image_crate_s() {
        let png = CapturedImage::Rgba(frame(300, 200)).into_png().unwrap();
        let image = image::load_from_memory(&png).unwrap();
        let mut expected = std::io::Cursor::new(Vec::new());
        image
            .resize_exact(240, 170, FilterType::Lanczos3)
            .write_to(&mut expected, image::ImageFormat::Png)
            .unwrap();
        let actual = resize_png_exact(&png, (240, 170), Filter::Lanczos3).unwrap();
        assert!(actual.unwrap() == expected.into_inner());
    }

    /// The former delivery: encode, decode and resize once per limit.
    fn stepwise(image: CapturedImage, max_dim: u32, cap: Option<u32>) -> (Vec<u8>, u32, u32) {
        let (png, _, _) = image.encode(max_dim, ScreenshotEncoding::Png).unwrap();
        let png = match cap {
            Some(edge) => resize_png_if_needed(&png, edge).unwrap(),
            None => png,
        };
        let (w, h) = png_dimensions(&png).unwrap();
        (png, w, h)
    }

    #[test]
    fn the_delivered_png_is_byte_identical_to_the_stepwise_one() {
        let rgb = {
            let frame = frame(300, 200);
            let image = image::RgbaImage::from_raw(300, 200, frame.rgba).unwrap();
            let mut png = Vec::new();
            image::DynamicImage::ImageRgba8(image)
                .to_rgb8()
                .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
                .unwrap();
            CapturedImage::Png(png)
        };
        let rgba = CapturedImage::Rgba(frame(300, 200));
        let png = CapturedImage::Png(rgba.clone().into_png().unwrap());
        for image in [rgba, png, rgb] {
            for max_dim in [0, 120, 157, 299, 300, 900] {
                for cap in [None, Some(101), Some(150), Some(299), Some(900)] {
                    let expected = stepwise(image.clone(), max_dim, cap);
                    let actual = encode_png_capped(image.clone(), max_dim, |_, _| cap).unwrap();
                    assert!(actual == expected, "max_dim {max_dim}, cap {cap:?}");
                }
            }
        }
    }

    #[test]
    fn the_cap_sees_the_size_after_the_first_limit() {
        for (w, h) in [
            (2560, 1440),
            (1568, 861),
            (1199, 1701),
            (997, 13),
            (3, 2000),
        ] {
            for max_dim in [0, 1, 640, 1447, 1568] {
                let expected = {
                    // One color: only the size matters.
                    let rgba = vec![9; (w * h * 4) as usize];
                    let png = encode_rgba_to_png(&rgba, w, h).unwrap();
                    png_dimensions(&resize_png_if_needed(&png, max_dim).unwrap()).unwrap()
                };
                assert_eq!(
                    capped_size((w, h), max_dim).unwrap_or((w, h)),
                    expected,
                    "{w}x{h} at {max_dim}"
                );
            }
        }
    }
}

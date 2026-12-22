// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Lanczos3 resize of 8-bit pixels, bit-identical to
//! `image::imageops::resize(.., FilterType::Lanczos3)`.
//!
//! The `image` crate filters one pixel at a time, column by column, through a
//! full-size `f32` copy of the picture. This filters whole rows, keeps one
//! `f32` row per thread, and splits the output rows over the CPU cores. Every
//! output value sums the same products in the same order, so the result is the
//! same to the last bit. The tests compare both.

use std::sync::{Mutex, PoisonError};

/// Threads used for one resize; a screenshot gains little beyond this.
const MAX_THREADS: usize = 8;
/// Output rows below which one more thread costs more than it saves.
const MIN_ROWS_PER_THREAD: usize = 32;

/// The input span one output pixel reads, and the weight of each input.
struct Span {
    first: usize,
    weights: Vec<f32>,
}

fn sinc(t: f32) -> f32 {
    let a = t * std::f32::consts::PI;
    if t == 0.0 {
        1.0
    } else {
        a.sin() / a
    }
}

fn kernel(x: f32) -> f32 {
    if x.abs() < 3.0 {
        sinc(x) * sinc(x / 3.0)
    } else {
        0.0
    }
}

/// The spans for scaling `input` pixels to `output`, computed as `image` does.
fn spans(input: u32, output: u32) -> Vec<Span> {
    let ratio = input as f32 / output as f32;
    let scale = if ratio < 1.0 { 1.0 } else { ratio };
    let support = 3.0 * scale;
    (0..output)
        .map(|out| {
            let centre = (out as f32 + 0.5) * ratio;
            let first = ((centre - support).floor() as i64).clamp(0, i64::from(input) - 1);
            let end = ((centre + support).ceil() as i64).clamp(first + 1, i64::from(input));
            let centre = centre - 0.5;
            let mut weights: Vec<f32> = (first..end)
                .map(|i| kernel((i as f32 - centre) / scale))
                .collect();
            let mut sum = 0.0;
            for weight in &weights {
                sum += weight;
            }
            for weight in &mut weights {
                *weight /= sum;
            }
            Span {
                first: first as usize,
                weights,
            }
        })
        .collect()
}

/// `f32::round` to `u8` for a value clamped to `0..=255`, without the libm call.
#[inline(always)]
fn to_u8(value: f32) -> u8 {
    let value = value.clamp(0.0, 255.0);
    let whole = value as i32;
    (whole + i32::from(value - whole as f32 >= 0.5)) as u8
}

/// Resample the output rows described by `rows` into `out`.
#[inline(always)]
fn resample<const C: usize>(
    pixels: &[u8],
    stride: usize,
    columns: &[Span],
    rows: &[Span],
    out: &mut [u8],
) {
    let mut line = vec![0f32; stride];
    for (row, out) in rows.iter().zip(out.chunks_exact_mut(columns.len() * C)) {
        line.fill(0.0);
        let input = pixels[row.first * stride..].chunks_exact(stride);
        for (input, weight) in input.zip(&row.weights) {
            for (sum, value) in line.iter_mut().zip(input) {
                *sum += f32::from(*value) * weight;
            }
        }
        for (column, out) in columns.iter().zip(out.chunks_exact_mut(C)) {
            let mut sum = [0f32; C];
            let input = line[column.first * C..].chunks_exact(C);
            for (input, weight) in input.zip(&column.weights) {
                for channel in 0..C {
                    sum[channel] += input[channel] * weight;
                }
            }
            for channel in 0..C {
                out[channel] = to_u8(sum[channel]);
            }
        }
    }
}

/// Resize `width`x`height` pixels of `C` channels to `new_width`x`new_height`.
///
/// Panics unless `pixels` holds exactly `width * height * C` bytes and no
/// dimension is zero.
pub(crate) fn resize<const C: usize>(
    pixels: &[u8],
    (width, height): (u32, u32),
    (new_width, new_height): (u32, u32),
) -> Vec<u8> {
    let stride = width as usize * C;
    assert_eq!(pixels.len(), stride * height as usize);
    assert!(width > 0 && height > 0 && new_width > 0 && new_height > 0);
    let columns = spans(width, new_width);
    let rows = spans(height, new_height);
    let out_stride = new_width as usize * C;
    let mut out = vec![0u8; out_stride * new_height as usize];

    let threads = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .min(MAX_THREADS)
        .min(rows.len().div_ceil(MIN_ROWS_PER_THREAD));
    let share = rows.len().div_ceil(threads);
    {
        let parts = rows.chunks(share).zip(out.chunks_mut(share * out_stride));
        let parts = Mutex::new(parts);
        let work = || loop {
            let part = parts.lock().unwrap_or_else(PoisonError::into_inner).next();
            let Some((rows, out)) = part else { break };
            resample::<C>(pixels, stride, &columns, rows, out);
        };
        std::thread::scope(|scope| {
            for _ in 1..threads {
                // This thread also works, so a thread that does not start only
                // costs time.
                let _ = std::thread::Builder::new().spawn_scoped(scope, work);
            }
            work();
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::resize;
    use image::{imageops, ImageBuffer, Rgb, Rgba};

    /// Deterministic noise with hard edges, so ringing hits both clamps.
    fn noise(len: usize) -> Vec<u8> {
        let mut state = 0x9e37_79b9_u32;
        (0..len)
            .map(|i| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                match (i / 64) % 4 {
                    0 => 0,
                    1 => 255,
                    _ => state as u8,
                }
            })
            .collect()
    }

    #[test]
    fn matches_the_image_crate_bit_for_bit() {
        for ((w, h), (nw, nh)) in [
            ((1920, 1040), (1568, 849)),
            ((1000, 700), (333, 233)),
            ((641, 359), (640, 358)),
            ((300, 200), (77, 51)),
            ((40, 900), (10, 225)),
            ((900, 7), (100, 1)),
            ((5, 3), (4, 2)),
            ((1, 9), (1, 4)),
            ((60, 40), (90, 61)),
        ] {
            let rgba = noise((w * h * 4) as usize);
            let expected: ImageBuffer<Rgba<u8>, _> =
                ImageBuffer::from_raw(w, h, rgba.clone()).unwrap();
            let expected =
                imageops::resize(&expected, nw, nh, imageops::FilterType::Lanczos3).into_raw();
            assert!(
                resize::<4>(&rgba, (w, h), (nw, nh)) == expected,
                "RGBA {w}x{h} to {nw}x{nh}"
            );
            let rgb = noise((w * h * 3) as usize);
            let expected: ImageBuffer<Rgb<u8>, _> =
                ImageBuffer::from_raw(w, h, rgb.clone()).unwrap();
            let expected =
                imageops::resize(&expected, nw, nh, imageops::FilterType::Lanczos3).into_raw();
            assert!(
                resize::<3>(&rgb, (w, h), (nw, nh)) == expected,
                "RGB {w}x{h} to {nw}x{nh}"
            );
        }
    }
}

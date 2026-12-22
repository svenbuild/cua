// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Time what follows a window capture, from its BGRA pixels to the result. The
//! capture itself and the UI Automation walk are not part of it. It draws its
//! own picture (fixed seed) or takes a PNG file, so it needs no window and
//! opens none.
//!
//!   screenshot  `get_window_state`: the PNG at the default size limit, its
//!               base64 text and its registration for later clicks. A window
//!               within the limit needed no resize before either.
//!   zoom        `zoom`: a 400 px wide region as JPEG
//!   click       the size check of a click that names its `capture_id`
//!
//! `before` repeats the steps Windows took while every capture became a PNG of
//! the full window first. `after` calls today's code. Both take turns on the
//! same pixels, and each pair must give the same bytes.
//!
//! `cargo run -p platform-windows --release --example screenshot_bench -- [runs] [picture.png]`

#[cfg(not(target_os = "windows"))]
fn main() {}

#[cfg(target_os = "windows")]
fn main() {
    bench::main();
}

#[cfg(target_os = "windows")]
mod bench {
    use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
    use cua_driver_core::capture_runtime::{
        CapturePublication, CaptureService, CaptureTarget, EncodedScreenshotDimensions,
        NativeActionDimensions, ScreenshotToActionTransform,
    };
    use cua_driver_core::image_utils::{
        encode_bgra_to_png, frame_from_bgra, png_dimensions, CapturedImage, ScreenshotEncoding,
    };
    use cursor_overlay::capture_utils::crop_frame_to_jpeg;
    use std::time::Instant;

    /// The default `max_image_dimension`.
    const MAX_DIM: u32 = 1568;
    const ZOOM: (f64, f64, f64, f64) = (700.0, 300.0, 1100.0, 600.0);

    type Work = fn(&CaptureService, Vec<u8>, u32, u32) -> Vec<u8>;
    /// Name, the old steps, today's code.
    const CASES: [(&str, Work, Work); 3] = [
        ("screenshot", screenshot_before, screenshot_after),
        ("zoom", zoom_before, zoom_after),
        ("click", click_before, click_after),
    ];

    /// A desktop-like picture: panels, rows of small glyph-like marks, and one
    /// photo-like area.
    fn desktop(width: usize, height: usize) -> Vec<u8> {
        let mut state = 0x2545_f491_u32;
        let mut random = move || {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state
        };
        let mut bgra = vec![255u8; width * height * 4];
        let mut fill = |x0: usize, y0: usize, w: usize, h: usize, colour: [u8; 3]| {
            for y in y0..(y0 + h).min(height) {
                for x in x0..(x0 + w).min(width) {
                    bgra[(y * width + x) * 4..][..3].copy_from_slice(&colour);
                }
            }
        };
        fill(0, 0, width, height, [250, 249, 248]);
        fill(0, 0, width, 40, [60, 44, 32]);
        fill(0, 40, width / 6, height, [240, 236, 232]);
        for line in 0..height / 22 {
            let y = 52 + line * 22;
            let mut x = 12;
            while x < width - 40 {
                let word = 3 + random() as usize % 9;
                for _ in 0..word {
                    let shade = 40 + (random() % 60) as u8;
                    for stroke in 0..3 {
                        let (dx, dy) = (random() as usize % 6, random() as usize % 9);
                        fill(x + dx, y + dy, 1 + stroke % 2, 3, [shade; 3]);
                    }
                    x += 8;
                }
                x += 8;
                if random() % 9 == 0 {
                    break;
                }
            }
        }
        let (left, top) = (width * 6 / 10, height / 4);
        for y in top..height * 7 / 10 {
            for x in left..width * 9 / 10 {
                let wave = ((x as f32 * 0.013).sin() + (y as f32 * 0.021).cos()) * 50.0 + 120.0;
                let grain = (random() % 9) as f32;
                let pixel = &mut bgra[(y * width + x) * 4..][..3];
                pixel.copy_from_slice(&[
                    (wave + grain) as u8,
                    (wave * 0.8) as u8,
                    (200.0 - wave) as u8,
                ]);
            }
        }
        bgra
    }

    /// What `get_window_state` does with the PNG, the same before and after.
    fn deliver(service: &CaptureService, png: Vec<u8>, native: (u32, u32)) -> Vec<u8> {
        let text = BASE64.encode(&png);
        let (width, height) = png_dimensions(&png).unwrap();
        service
            .publish(CapturePublication {
                png_bytes: png,
                target: CaptureTarget::Window {
                    pid: 1,
                    window_id: 1,
                },
                encoded_dimensions: EncodedScreenshotDimensions::new(width, height).unwrap(),
                native_action_dimensions: NativeActionDimensions::new(native.0, native.1).unwrap(),
                screenshot_to_action: ScreenshotToActionTransform::identity(),
                session_id: "bench".into(),
                session_generation: 1,
            })
            .unwrap();
        text.into_bytes()
    }

    fn screenshot_before(
        service: &CaptureService,
        bgra: Vec<u8>,
        width: u32,
        height: u32,
    ) -> Vec<u8> {
        let native = encode_bgra_to_png(&bgra, width, height).unwrap();
        if width.max(height) <= MAX_DIM {
            return deliver(service, native, (width, height));
        }
        let scale = f64::from(MAX_DIM) / f64::from(width.max(height));
        let mut png = Vec::new();
        image::load_from_memory_with_format(&native, image::ImageFormat::Png)
            .unwrap()
            .resize(
                (f64::from(width) * scale).round() as u32,
                (f64::from(height) * scale).round() as u32,
                image::imageops::FilterType::Lanczos3,
            )
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        deliver(service, png, (width, height))
    }

    fn screenshot_after(
        service: &CaptureService,
        bgra: Vec<u8>,
        width: u32,
        height: u32,
    ) -> Vec<u8> {
        let (png, ..) = CapturedImage::Rgba(frame_from_bgra(bgra, width, height).unwrap())
            .encode(MAX_DIM, ScreenshotEncoding::Png)
            .unwrap();
        deliver(service, png, (width, height))
    }

    fn zoom_before(_: &CaptureService, bgra: Vec<u8>, width: u32, height: u32) -> Vec<u8> {
        let png = encode_bgra_to_png(&bgra, width, height).unwrap();
        let img = image::load_from_memory_with_format(&png, image::ImageFormat::Png).unwrap();
        // The padded crop of `crop_png_to_jpeg`, inside every test window.
        let (pad_x, pad_y) = ((ZOOM.2 - ZOOM.0) * 0.2, (ZOOM.3 - ZOOM.1) * 0.2);
        let (x, y) = ((ZOOM.0 - pad_x) as u32, (ZOOM.1 - pad_y) as u32);
        let (w, h) = ((ZOOM.2 + pad_x) as u32 - x, (ZOOM.3 + pad_y) as u32 - y);
        let out_h = (f64::from(h) * 500.0 / f64::from(w)).round() as u32;
        let mut jpeg = Vec::new();
        img.crop_imm(x, y, w, h)
            .resize_exact(500, out_h, image::imageops::FilterType::Lanczos3)
            .write_to(
                &mut std::io::Cursor::new(&mut jpeg),
                image::ImageFormat::Jpeg,
            )
            .unwrap();
        jpeg
    }

    fn zoom_after(_: &CaptureService, bgra: Vec<u8>, width: u32, height: u32) -> Vec<u8> {
        let frame = frame_from_bgra(bgra, width, height).unwrap();
        crop_frame_to_jpeg(frame, ZOOM.0, ZOOM.1, ZOOM.2, ZOOM.3, 500)
            .unwrap()
            .jpeg_bytes
    }

    fn click_before(_: &CaptureService, bgra: Vec<u8>, width: u32, height: u32) -> Vec<u8> {
        let size = png_dimensions(&encode_bgra_to_png(&bgra, width, height).unwrap()).unwrap();
        format!("{size:?}").into_bytes()
    }

    fn click_after(_: &CaptureService, bgra: Vec<u8>, width: u32, height: u32) -> Vec<u8> {
        let frame = frame_from_bgra(bgra, width, height).unwrap();
        format!("{:?}", (frame.width, frame.height)).into_bytes()
    }

    fn quantile(samples: &mut [f64], q: f64) -> f64 {
        samples.sort_by(f64::total_cmp);
        samples[((samples.len() - 1) as f64 * q).round() as usize]
    }

    pub fn main() {
        let runs: usize = std::env::args()
            .nth(1)
            .and_then(|runs| runs.parse().ok())
            .unwrap_or(15);
        let service = CaptureService::default();
        println!("window      case         median before, after    p95 before, after     saved");
        let pictures = match std::env::args().nth(2) {
            Some(path) => {
                let picture = image::open(path).unwrap().to_rgba8();
                let (width, height) = picture.dimensions();
                let mut bgra = picture.into_raw();
                bgra.chunks_exact_mut(4).for_each(|pixel| pixel.swap(0, 2));
                vec![(width, height, bgra)]
            }
            None => [(1280, 800), (1920, 1040), (2560, 1400), (3840, 2080)]
                .map(|(width, height)| (width, height, desktop(width as usize, height as usize)))
                .into(),
        };
        for (width, height, bgra) in pictures {
            for (name, before, after) in CASES {
                let mut samples = [Vec::new(), Vec::new()];
                for turn in 0..runs {
                    let mut results = [Vec::new(), Vec::new()];
                    for step in 0..2 {
                        let which = (turn + step) % 2;
                        let work = [before, after][which];
                        let pixels = bgra.clone();
                        let start = Instant::now();
                        results[which] = work(&service, pixels, width, height);
                        samples[which].push(start.elapsed().as_secs_f64() * 1e3);
                    }
                    assert!(results[0] == results[1], "the {name} result changed");
                }
                let [old, new] = &mut samples;
                let medians = (quantile(old, 0.5), quantile(new, 0.5));
                println!(
                    "{:<11} {name:<11} {:8.1} {:8.1} ms   {:8.1} {:8.1} ms   {:5.1} %",
                    format!("{width}x{height}"),
                    medians.0,
                    medians.1,
                    quantile(old, 0.95),
                    quantile(new, 0.95),
                    100.0 * (1.0 - medians.1 / medians.0),
                );
            }
        }
        println!("every result was byte-identical in {runs} of {runs} runs");
    }
}

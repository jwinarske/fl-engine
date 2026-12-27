#![allow(clippy::unwrap_used)]

use super::*;

/// The fixtures' pixels, straight alpha: `rgba.png` and `rgba.webp`,
/// 4x2.
const RGBA: [[u8; 4]; 8] = [
    [255, 0, 0, 255],
    [0, 255, 0, 255],
    [0, 0, 255, 255],
    [255, 255, 255, 255],
    [255, 0, 0, 128],
    [0, 0, 0, 0],
    [10, 20, 30, 255],
    [200, 100, 50, 64],
];

fn premultiplied(px: &[[u8; 4]]) -> Vec<u8> {
    let mut v: Vec<u8> = px.iter().flatten().copied().collect();
    premultiply(&mut v);
    v
}

fn pixel(f: &Frame, x: u32, y: u32) -> [u8; 4] {
    let i = ((y * f.width + x) * 4) as usize;
    f.pixels[i..i + 4].try_into().unwrap()
}

#[test]
fn formats_are_told_by_their_first_bytes() {
    assert_eq!(
        format_of(include_bytes!("../testdata/rgba.png")),
        Some(Format::Png)
    );
    assert_eq!(
        format_of(include_bytes!("../testdata/halves.jpg")),
        Some(Format::Jpeg)
    );
    assert_eq!(
        format_of(include_bytes!("../testdata/still.gif")),
        Some(Format::Gif)
    );
    assert_eq!(
        format_of(include_bytes!("../testdata/rgba.webp")),
        Some(Format::Webp)
    );
    assert_eq!(format_of(b"BM......"), None);
    assert_eq!(header(b""), Err(ImageError::Unknown));
}

#[test]
fn headers_are_read_without_decoding() {
    let h = header(include_bytes!("../testdata/rgba.png")).unwrap();
    assert_eq!((h.format, h.width, h.height), (Format::Png, 4, 2));
    let h = header(include_bytes!("../testdata/rgba.webp")).unwrap();
    assert_eq!((h.width, h.height), (4, 2));
    let h = header(include_bytes!("../testdata/still.gif")).unwrap();
    assert_eq!((h.width, h.height), (2, 2));
    let h = header(include_bytes!("../testdata/halves.jpg")).unwrap();
    assert_eq!((h.width, h.height), (16, 8));
    // As shown: a quarter turn swaps the axes.
    let h = header(include_bytes!("../testdata/halves-orient6.jpg")).unwrap();
    assert_eq!((h.width, h.height), (8, 16));
}

#[test]
fn png_and_webp_decode_exactly_premultiplied() {
    for bytes in [
        &include_bytes!("../testdata/rgba.png")[..],
        &include_bytes!("../testdata/rgba.webp")[..],
    ] {
        let f = decode(bytes, None, &Limits::default()).unwrap();
        assert_eq!((f.width, f.height), (4, 2));
        assert_eq!(f.pixels, premultiplied(&RGBA));
    }
    // Premultiplied as Skia rounds: 255 at alpha 128 is 128; 200 at 64 is 50.
    let f = decode(
        include_bytes!("../testdata/rgba.png"),
        None,
        &Limits::default(),
    )
    .unwrap();
    assert_eq!(pixel(&f, 0, 1), [128, 0, 0, 128]);
    assert_eq!(pixel(&f, 3, 1), [50, 25, 13, 64]);
}

#[test]
fn gray_and_palette_pngs_expand_to_rgba() {
    let f = decode(
        include_bytes!("../testdata/gray.png"),
        None,
        &Limits::default(),
    )
    .unwrap();
    assert_eq!(f.pixels, [0, 0, 0, 255, 200, 200, 200, 255]);
    // Palette entry 1 is transparent (tRNS).
    let f = decode(
        include_bytes!("../testdata/palette.png"),
        None,
        &Limits::default(),
    )
    .unwrap();
    assert_eq!(f.pixels, [255, 0, 0, 255, 0, 0, 0, 0]);
}

#[test]
fn a_gif_is_its_first_frame_with_its_delay() {
    let f = decode(
        include_bytes!("../testdata/still.gif"),
        None,
        &Limits::default(),
    )
    .unwrap();
    assert_eq!(
        f.pixels,
        [255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 0, 0, 0, 0]
    );
    assert_eq!(f.duration_ms, 50);
}

/// A frame smaller than the screen, offset into it: the rest transparent.
#[test]
fn a_gif_frame_sits_at_its_offset_on_the_screen() {
    let mut bytes = Vec::new();
    {
        let mut e = gif::Encoder::new(&mut bytes, 3, 2, &[255, 0, 0, 0, 0, 255]).unwrap();
        let mut f = gif::Frame::from_indexed_pixels(1, 1, vec![1], None);
        (f.left, f.top) = (2, 1);
        e.write_frame(&f).unwrap();
    }
    let f = decode(&bytes, None, &Limits::default()).unwrap();
    assert_eq!((f.width, f.height), (3, 2));
    assert_eq!(pixel(&f, 2, 1), [0, 0, 255, 255]);
    assert!(f.pixels[..20].iter().all(|b| *b == 0));
}

#[test]
fn jpegs_decode_and_turn_as_exif_says() {
    let near = |a: [u8; 4], b: [u8; 4]| a.iter().zip(b).all(|(x, y)| x.abs_diff(y) <= 8);
    let f = decode(
        include_bytes!("../testdata/halves.jpg"),
        None,
        &Limits::default(),
    )
    .unwrap();
    assert_eq!((f.width, f.height), (16, 8));
    assert!(
        near(pixel(&f, 1, 4), [255, 0, 0, 255]),
        "{:?}",
        pixel(&f, 1, 4)
    );
    assert!(
        near(pixel(&f, 14, 4), [0, 0, 255, 255]),
        "{:?}",
        pixel(&f, 14, 4)
    );
    // Orientation 6, a quarter turn clockwise: the left half is on top.
    let f = decode(
        include_bytes!("../testdata/halves-orient6.jpg"),
        None,
        &Limits::default(),
    )
    .unwrap();
    assert_eq!((f.width, f.height), (8, 16));
    assert!(
        near(pixel(&f, 4, 1), [255, 0, 0, 255]),
        "{:?}",
        pixel(&f, 4, 1)
    );
    assert!(
        near(pixel(&f, 4, 14), [0, 0, 255, 255]),
        "{:?}",
        pixel(&f, 4, 14)
    );
}

/// Each output pixel is the average of what it covers, whole pixels and
/// parts, at any ratio.
#[test]
fn shrinking_averages_the_area_each_pixel_covers() {
    // 3 to 2: the middle one is half in each.
    let px = [0, 0, 0, 255, 90, 90, 90, 255, 240, 240, 240, 255];
    let out = resize(&px, 3, 1, 2, 1).unwrap();
    assert_eq!(out, [30, 30, 30, 255, 190, 190, 190, 255]);

    let (sw, sh) = (37_usize, 23_usize);
    let src: Vec<u8> = (0..sw * sh * 4).map(|i| (i * 7919 % 251) as u8).collect();
    for (dw, dh) in [(37, 23), (36, 22), (20, 23), (13, 7), (5, 1), (1, 1)] {
        let out = resize(&src, sw as u32, sh as u32, dw as u32, dh as u32).unwrap();
        let (fx, fy) = (sw as f64 / dw as f64, sh as f64 / dh as f64);
        // How much of source pixel `i` output pixel `o` covers.
        let covers = |i: usize, o: usize, f: f64| {
            ((i + 1) as f64).min((o + 1) as f64 * f) - (i as f64).max(o as f64 * f)
        };
        for (i, got) in out.iter().enumerate() {
            let (x, y, c) = (i / 4 % dw, i / 4 / dw, i % 4);
            let mut sum = 0.0;
            for sy in 0..sh {
                for sx in 0..sw {
                    let area = covers(sx, x, fx).max(0.0) * covers(sy, y, fy).max(0.0);
                    sum += area * f64::from(src[(sy * sw + sx) * 4 + c]);
                }
            }
            let off = (f64::from(*got) - sum / (fx * fy)).abs();
            assert!(off < 1.0, "{dw}x{dh} at {x},{y},{c}: off by {off}");
        }
    }
}

/// One color stays that color however many pixels become one, more of them
/// than a weight has steps among them.
#[test]
fn shrinking_one_color_gives_it() {
    let px = [201, 30, 0, 255];
    for (from, to) in [(7, 3), (1000, 999), (40_000, 1), (40_000, 7), (65_535, 2)] {
        let src = px.repeat(from as usize);
        let want = px.repeat(to as usize);
        assert_eq!(resize(&src, from, 1, to, 1).unwrap(), want, "{from}");
        assert_eq!(resize(&src, 1, from, 1, to).unwrap(), want, "{from}");
    }
}

#[test]
fn a_jpeg_is_decoded_small_only_where_that_is_the_size_or_twice_it() {
    use zune_jpeg::zune_core::options::JpegScale::{Eighth, Half, Quarter};
    for (target, want) in [
        ((1800, 2064), None),
        ((901, 1032), None),
        ((900, 1032), Some(Half)),
        ((899, 1032), None),
        ((451, 100), None),
        ((450, 516), Some(Quarter)),
        ((449, 515), Some(Half)),
        ((225, 258), Some(Eighth)),
        ((224, 257), Some(Quarter)),
        ((112, 129), Some(Eighth)),
        ((113, 100), Some(Quarter)),
        ((1, 1), Some(Eighth)),
        // Wider and not as high.
        ((2000, 10), None),
    ] {
        assert_eq!(
            jpeg_scale((1800, 2064), target, Orientation(1)),
            want,
            "{target:?}"
        );
    }
    // One shown on its side: the target is of it as shown.
    for turn in 1..=8 {
        let on_its_side = turn >= 5;
        let scale = |target| jpeg_scale((1800, 2064), target, Orientation(turn));
        assert_eq!(scale((900, 1032)).is_some(), !on_its_side, "{turn}");
        assert_eq!(scale((1032, 900)).is_some(), on_its_side, "{turn}");
    }
    // A side the scale does not divide is rounded up, as the decoder does.
    assert_eq!(jpeg_scale((9, 9), (2, 2), Orientation(1)), Some(Eighth));
    assert_eq!(jpeg_scale((9, 9), (1, 1), Orientation(1)), Some(Eighth));
}

/// The bytes of `pixels` as one number, FNV-1a.
#[cfg(feature = "jpeg")]
fn sum_of(pixels: &[u8]) -> u64 {
    pixels.iter().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// At a half, a quarter and an eighth a photo is what libjpeg-turbo decodes
/// it to at that size (`djpeg -scale 1/2` and so on), which the whole of it
/// shrunk is not: so these are decoded small.
#[test]
fn a_jpeg_decoded_small_is_as_libjpeg_turbo_decodes_it_so() {
    let photo = include_bytes!("../testdata/photo.jpg");
    let limits = Limits::default();
    let whole = decode(photo, None, &limits).unwrap();
    for (side, sum) in [
        (32, 17_300_002_828_106_597_546),
        (16, 9_890_774_050_782_091_512),
        (8, 13_263_372_199_429_217_173),
    ] {
        let small = decode(photo, Some((side, side)), &limits).unwrap();
        assert_eq!(sum_of(&small.pixels), sum, "{side}");
        let shrunk = resize(&whole.pixels, 64, 64, side, side).unwrap();
        assert_ne!(small.pixels, shrunk, "{side}");
    }
}

/// Photos of sides that are no multiple of a block or of a vector, with their
/// chroma halved each way there is, one of them progressive: whole and small,
/// each is as libjpeg-turbo decodes it, with the decoder's SIMD code and
/// without. The ends of rows are where that code has the least room, and the
/// fuzz test starts from these too.
#[test]
fn jpegs_of_odd_sides_are_as_libjpeg_turbo_decodes_them() {
    let limits = Limits::default();
    let odd_422 = include_bytes!("../testdata/odd-422.jpg").as_slice();
    let odd_440 = include_bytes!("../testdata/odd-440.jpg").as_slice();
    let odd_420 = include_bytes!("../testdata/odd-420.jpg").as_slice();
    let progressive = include_bytes!("../testdata/odd-progressive.jpg").as_slice();
    for (photo, size, sum) in [
        (odd_422, (33, 31), 11_919_604_600_918_341_969),
        (odd_422, (17, 16), 10_056_150_874_563_402_037),
        (odd_422, (5, 4), 17_824_348_545_940_102_270),
        (odd_440, (35, 37), 6_239_185_087_256_719_546),
        (odd_440, (18, 19), 4_397_652_086_597_165_433),
        (odd_440, (5, 5), 17_359_663_893_644_155_464),
        (odd_420, (67, 35), 11_354_671_165_924_037_919),
        (odd_420, (34, 18), 4_080_931_736_497_595_614),
        (odd_420, (9, 5), 13_851_784_061_663_032_447),
        (progressive, (45, 50), 7_079_408_302_405_953_255),
        (progressive, (23, 25), 16_613_099_158_437_006_757),
        (progressive, (6, 7), 15_184_732_175_371_347_194),
    ] {
        let f = decode(photo, Some(size), &limits).unwrap();
        assert_eq!((f.width, f.height), size);
        assert_eq!(sum_of(&f.pixels), sum, "{size:?}");
    }
}

/// What the decoder does not decode small is decoded whole and shrunk, and
/// what it does not decode at all is refused as it is whole, not given blank.
#[test]
fn a_jpeg_not_decoded_small_is_taken_as_it_is_whole() {
    let limits = Limits::default();
    let lossless = include_bytes!("../testdata/lossless.jpg");
    let whole = decode(lossless, None, &limits).unwrap();
    let small = decode(lossless, Some((8, 8)), &limits).unwrap();
    let shrunk = resize(&whole.pixels, 64, 64, 8, 8).unwrap();
    assert_eq!(small.pixels, shrunk);

    let rgb = include_bytes!("../testdata/rgb.jpg");
    let whole = decode(rgb, None, &limits);
    let small = decode(rgb, Some((8, 8)), &limits);
    match (whole, small) {
        (Err(whole), Err(small)) => assert_eq!(whole, small),
        (whole, small) => panic!("{whole:?} {small:?}"),
    }
}

/// A side past what [`shrink`] holds a line of is averaged without one, and
/// takes no more memory than the image and what it becomes.
#[test]
fn a_very_long_image_is_shrunk_too() {
    let long = 200_001;
    let src: Vec<u8> = (0..long)
        .flat_map(|x| [if x < long / 2 { 10 } else { 200 }, 7, 0, 255])
        .collect();
    for (w, h, dw, dh) in [
        (long, 1, 4, 1),
        (long, 1, long - 1, 1),
        (1, long, 1, 4),
        (long, 1, 1, 1),
    ] {
        let out = resize(&src, w as u32, h as u32, dw as u32, dh as u32).unwrap();
        assert_eq!(out.len(), dw * dh * 4);
        assert!(out.chunks_exact(4).all(|px| px[1..] == [7, 0, 255]));
        if dw * dh == 1 {
            assert_eq!(out[0], 105);
        } else {
            assert_eq!((out[0], out[out.len() - 4]), (10, 200));
        }
    }
}

/// Decoded small a photo is as the whole of it shrunk, near enough, at sizes
/// on either side of the decoder's own.
#[test]
fn a_jpeg_decoded_small_is_the_whole_of_it_shrunk() {
    let photo = include_bytes!("../testdata/photo.jpg");
    let limits = Limits::default();
    let whole = decode(photo, None, &limits).unwrap();
    for (w, h) in [
        (32, 32),
        (16, 16),
        (15, 9),
        (10, 10),
        (8, 8),
        (4, 3),
        (1, 1),
    ] {
        assert!(
            jpeg_scale((64, 64), (w, h), Orientation(1)).is_some(),
            "{w}x{h}"
        );
        let small = decode(photo, Some((w, h)), &limits).unwrap();
        assert_eq!((small.width, small.height), (w, h));
        let shrunk = resize(&whole.pixels, 64, 64, w, h).unwrap();
        let apart = small.pixels.iter().zip(&shrunk);
        let sum: u32 = apart.map(|(a, b)| u32::from(a.abs_diff(*b))).sum();
        let mean = f64::from(sum) / small.pixels.len() as f64;
        assert!(mean < 3.0, "{w}x{h}: {mean} apart");
    }
}

/// A photo lying on its side stands up when it is decoded small too.
#[test]
fn a_turned_jpeg_decoded_small_stands_up() {
    // 16 by 8 stored, a quarter turn to be shown: 8 by 16.
    let turned = include_bytes!("../testdata/halves-orient6.jpg");
    for (w, h) in [(4, 8), (2, 4), (1, 2), (3, 5)] {
        let f = decode(turned, Some((w, h)), &Limits::default()).unwrap();
        assert_eq!((f.width, f.height), (w, h));
        let (top, bottom) = (pixel(&f, 0, 0), pixel(&f, 0, h - 1));
        assert!(top[0] > 200 && top[2] < 60, "{w}x{h}: {top:?}");
        assert!(bottom[2] > 200 && bottom[0] < 60, "{w}x{h}: {bottom:?}");
    }
}

/// This file cut short is decoded small or refused, as it is whole. One
/// damaged otherwise may be decoded small where it is refused whole.
#[test]
fn a_jpeg_cut_short_is_taken_small_where_it_is_whole() {
    let photo = include_bytes!("../testdata/photo.jpg");
    let limits = Limits::default();
    for n in (0..photo.len()).step_by(7) {
        let whole = decode(&photo[..n], None, &limits);
        let small = decode(&photo[..n], Some((8, 8)), &limits);
        assert_eq!(whole.is_ok(), small.is_ok(), "{n} bytes: {small:?}");
        if let (Err(whole), Err(small)) = (whole, small) {
            assert_eq!(whole, small, "{n} bytes");
        }
    }
}

#[test]
fn every_orientation_moves_the_corner_where_exif_says() {
    // 2x1: the stored left pixel marked. Where it is shown, per tag.
    let stored = vec![255, 255, 255, 255, 0, 0, 0, 255];
    let want = [
        (1, (2, 1), 0),
        (2, (2, 1), 1),
        (3, (2, 1), 1),
        (4, (2, 1), 0),
        (5, (1, 2), 0),
        (6, (1, 2), 0),
        (7, (1, 2), 1),
        (8, (1, 2), 1),
    ];
    for (o, size, at) in want {
        let (p, w, h) = orient(stored.clone(), 2, 1, Orientation(o)).unwrap();
        assert_eq!((w, h), size, "orientation {o}");
        assert_eq!(p[at * 4], 255, "orientation {o}");
    }
}

#[test]
fn exif_orientation_is_read_in_either_byte_order() {
    // One IFD entry: tag 0x0112, SHORT, count 1, value 6.
    let le = b"Exif\0\0II\x2a\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0";
    let be = b"Exif\0\0MM\0\x2a\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01\0\x06\0\0";
    assert_eq!(orientation(Some(le)), Orientation(6));
    assert_eq!(orientation(Some(be)), Orientation(6));
    assert_eq!(orientation(Some(b"Exif\0\0junk")), Orientation(1));
    assert_eq!(orientation(None), Orientation(1));
}

/// §15: a header over the limit is refused before a buffer exists. This
/// GIF is a few dozen bytes, one 1x1 frame, and claims a 65535x65535
/// screen, 4 Gpx.
#[test]
fn a_header_over_the_pixel_limit_is_refused() {
    let mut bomb = Vec::new();
    {
        let mut e = gif::Encoder::new(&mut bomb, 65535, 65535, &[0, 0, 0, 255, 255, 255]).unwrap();
        e.write_frame(&gif::Frame::from_indexed_pixels(1, 1, vec![0], None))
            .unwrap();
    }
    assert!(bomb.len() < 64);
    assert_eq!(
        decode(&bomb, None, &Limits::default()),
        Err(ImageError::TooLarge {
            width: 65535,
            height: 65535,
            limit: DEFAULT_MAX_PIXELS
        })
    );
    // At the limit is allowed; one pixel over is not.
    let png = include_bytes!("../testdata/rgba.png");
    assert!(decode(
        png,
        None,
        &Limits {
            max_pixels: 8,
            ..Limits::default()
        }
    )
    .is_ok());
    assert!(matches!(
        decode(
            png,
            None,
            &Limits {
                max_pixels: 7,
                ..Limits::default()
            }
        ),
        Err(ImageError::TooLarge { .. })
    ));
    // A target size over the limit too.
    assert!(matches!(
        decode(png, Some((100_000, 100_000)), &Limits::default()),
        Err(ImageError::TooLarge { .. })
    ));
    assert!(Limits::default().check(u32::MAX, u32::MAX).is_err());
}

#[test]
fn truncated_data_is_an_error_not_a_panic() {
    for bytes in [
        &include_bytes!("../testdata/rgba.png")[..],
        &include_bytes!("../testdata/halves.jpg")[..],
        &include_bytes!("../testdata/still.gif")[..],
        &include_bytes!("../testdata/rgba.webp")[..],
    ] {
        for n in [4, 12, bytes.len() / 2, bytes.len() - 1] {
            // Some decoders fill a short tail rather than fail; either is
            // fine, so long as it returns.
            let _ = decode(&bytes[..n], None, &Limits::default());
        }
    }
}

#[test]
fn resizing_averages_down_and_interpolates_up() {
    // 2x1 black and white, down to 1x1: the mean.
    let px = [0, 0, 0, 255, 255, 255, 255, 255];
    assert_eq!(resize(&px, 2, 1, 1, 1).unwrap(), [128, 128, 128, 255]);
    // Up to 4x1: the outer pixels hold, the inner blend.
    let up = resize(&px, 2, 1, 4, 1).unwrap();
    assert_eq!(&up[..4], [0, 0, 0, 255]);
    assert_eq!(&up[12..], [255, 255, 255, 255]);
    assert_eq!(up[4], 64);
    // Through decode, a target size is the frame's.
    let f = decode(
        include_bytes!("../testdata/rgba.png"),
        Some((2, 1)),
        &Limits::default(),
    )
    .unwrap();
    assert_eq!((f.width, f.height, f.pixels.len()), (2, 1, 8));
}

#[test]
fn the_worker_answers_every_job_and_survives_a_bad_one() {
    let (tx, rx) = std::sync::mpsc::channel();
    let w = Worker::spawn(move |d| {
        // Decoded on the worker, whose thread calls the sink.
        let on = std::thread::current().name().map(str::to_owned);
        let _ = tx.send((d, on));
    })
    .unwrap();
    let job = |id, bytes: &[u8]| Job {
        id,
        tag: 1,
        bytes: bytes.into(),
        source: Source::Encoded,
        target: None,
        layout: None,
        limits: Limits::default(),
    };
    assert!(w.submit(job(1, b"not an image")));
    assert!(w.submit(job(2, include_bytes!("../testdata/rgba.png"))));
    let (a, on) = rx.recv().unwrap();
    assert_eq!(on.as_deref(), Some("fl-image"));
    let (b, _) = rx.recv().unwrap();
    assert_eq!((a.id, a.result), (1, Err(ImageError::Unknown)));
    assert_eq!(b.id, 2);
    assert_eq!(b.result.unwrap().width, 4);
}

#[test]
fn retired_jobs_are_dropped_unstarted() {
    let (tx, rx) = std::sync::mpsc::channel();
    let (gate_tx, gate_rx) = std::sync::mpsc::channel::<()>();
    let (busy_tx, busy_rx) = std::sync::mpsc::channel::<()>();
    let gate = std::sync::Mutex::new((gate_rx, busy_tx));
    let w = Worker::spawn(move |d| {
        // Hold the worker on its first result until the test retires.
        if d.id == 0 {
            let g = gate.lock().unwrap();
            let _ = g.1.send(());
            let _ = g.0.recv();
        }
        let _ = tx.send(d.id);
    })
    .unwrap();
    let job = |id, tag| Job {
        id,
        tag,
        bytes: include_bytes!("../testdata/gray.png")[..].into(),
        source: Source::Encoded,
        target: None,
        layout: None,
        limits: Limits::default(),
    };
    w.submit(job(0, 1));
    w.submit(job(1, 1));
    w.submit(job(2, 2));
    busy_rx.recv().unwrap();
    w.retire(1);
    gate_tx.send(()).unwrap();
    drop(w);
    let ids: Vec<u64> = rx.iter().collect();
    assert_eq!(ids, [0, 2]);
}

#[test]
fn raw_pixels_keep_their_bytes_by_row_and_swap_bgra() {
    // 1x2, rows 8 bytes apart: the padding is skipped.
    let bytes = [1, 2, 3, 4, 9, 9, 9, 9, 5, 6, 7, 8];
    let raw = Raw {
        width: 1,
        height: 2,
        row_bytes: 8,
        pixels: RawPixels::Rgba8888,
    };
    let f = from_raw(&bytes, &raw, None, &Limits::default()).unwrap();
    assert_eq!(f.pixels, [1, 2, 3, 4, 5, 6, 7, 8]);
    let f = from_raw(
        &bytes,
        &Raw {
            pixels: RawPixels::Bgra8888,
            ..raw
        },
        None,
        &Limits::default(),
    )
    .unwrap();
    assert_eq!(f.pixels, [3, 2, 1, 4, 7, 6, 5, 8]);
    // Too few bytes, a short row, over the limit: refused.
    assert!(from_raw(&bytes[..11], &raw, None, &Limits::default()).is_err());
    assert!(from_raw(
        &bytes,
        &Raw {
            row_bytes: 3,
            ..raw
        },
        None,
        &Limits::default()
    )
    .is_err());
    assert!(from_raw(
        &bytes,
        &raw,
        None,
        &Limits {
            max_pixels: 1,
            ..Limits::default()
        }
    )
    .is_err());
    let huge = Raw {
        width: u32::MAX,
        height: u32::MAX,
        row_bytes: usize::MAX,
        pixels: RawPixels::Rgba8888,
    };
    assert!(from_raw(&bytes, &huge, None, &Limits::default()).is_err());
}

/// Palette: 0 red, 1 green, 2 blue, 3 transparent.
const PALETTE: [u8; 12] = [255, 0, 0, 0, 255, 0, 0, 0, 255, 0, 0, 0];

/// A GIF on a `w`x`h` screen: each frame its rect (left, top, width,
/// height), one palette index filling it, its disposal and delay.
fn animated_gif(
    (w, h): (u16, u16),
    repeat: Option<gif::Repeat>,
    frames: &[([u16; 4], u8, gif::DisposalMethod, u16)],
) -> Vec<u8> {
    let mut bytes = Vec::new();
    {
        let mut e = gif::Encoder::new(&mut bytes, w, h, &PALETTE).unwrap();
        if let Some(r) = repeat {
            e.set_repeat(r).unwrap();
        }
        for &([l, t, fw, fh], index, dispose, delay) in frames {
            let n = usize::from(fw) * usize::from(fh);
            let mut f = gif::Frame::from_indexed_pixels(fw, fh, vec![index; n], Some(3));
            (f.left, f.top, f.dispose, f.delay) = (l, t, dispose, delay);
            e.write_frame(&f).unwrap();
        }
    }
    bytes
}

fn frames_of(bytes: Vec<u8>) -> Frames {
    Frames::new(Arc::from(bytes), Limits::default()).unwrap()
}

/// Every pixel of a frame, as palette colors: R, G, B, or . transparent.
fn colors(f: &Frame) -> String {
    f.pixels
        .chunks_exact(4)
        .map(|p| match p {
            [255, 0, 0, 255] => 'R',
            [0, 255, 0, 255] => 'G',
            [0, 0, 255, 255] => 'B',
            [0, 0, 0, 0] => '.',
            _ => '?',
        })
        .collect()
}

use gif::DisposalMethod::{Any, Background, Keep, Previous};
use std::sync::Arc;

#[test]
fn a_gif_animation_counts_its_frames_and_loops() {
    let one = [([0, 0, 1, 1], 0, Any, 1)];
    let two = [one[0], one[0]];
    for (repeat, want) in [
        (None, 0),
        (Some(gif::Repeat::Infinite), -1),
        (Some(gif::Repeat::Finite(2)), 2),
    ] {
        let f = frames_of(animated_gif((1, 1), repeat, &two));
        assert_eq!((f.frame_count(), f.repetition_count()), (2, want));
    }
    assert_eq!(frames_of(animated_gif((1, 1), None, &one)).frame_count(), 1);
    let still = frames_of(include_bytes!("../testdata/rgba.png").to_vec());
    assert_eq!((still.frame_count(), still.repetition_count()), (1, 0));
}

/// Each disposal method, on a 3x1 screen, as MultiFrameCodec composes
/// them; then the first frame again, on a clear canvas.
#[test]
fn gif_frames_are_composed_after_each_disposal() {
    let mut f = frames_of(animated_gif(
        (3, 1),
        None,
        &[
            ([0, 0, 1, 1], 0, Keep, 10),
            ([1, 0, 1, 1], 1, Background, 20),
            ([2, 0, 1, 1], 2, Previous, 30),
            ([0, 0, 3, 1], 3, Any, 40),
            ([1, 0, 1, 1], 2, Any, 5),
        ],
    ));
    let mut seen = Vec::new();
    for _ in 0..6 {
        let frame = f.next_frame().unwrap();
        seen.push((colors(&frame), frame.duration_ms));
    }
    let want = [
        ("R..", 100),
        // Keep: green on red.
        ("RG.", 200),
        // Background cleared green's square; blue drawn.
        ("R.B", 300),
        // Previous restored to before blue; the frame is all transparent.
        ("R..", 400),
        ("RB.", 50),
        // The first frame again, on a clear canvas.
        ("R..", 100),
    ];
    let want: Vec<(String, u32)> = want.iter().map(|(c, d)| ((*c).to_owned(), *d)).collect();
    assert_eq!(seen, want);
}

/// Restoring to the previous frame before any: transparent, as Skia's
/// required frame is none.
#[test]
fn a_first_frame_restoring_to_previous_restores_to_nothing() {
    let mut f = frames_of(animated_gif(
        (2, 1),
        None,
        &[([0, 0, 1, 1], 0, Previous, 1), ([1, 0, 1, 1], 1, Any, 1)],
    ));
    assert_eq!(colors(&f.next_frame().unwrap()), "R.");
    assert_eq!(colors(&f.next_frame().unwrap()), ".G");
}

/// A frame past the screen is clipped to it, not an error.
#[test]
fn a_gif_frame_past_the_screen_is_clipped() {
    let mut f = frames_of(animated_gif(
        (2, 1),
        None,
        &[([1, 0, 3, 2], 0, Any, 1), ([0, 0, 1, 1], 1, Any, 1)],
    ));
    assert_eq!(colors(&f.next_frame().unwrap()), ".R");
    assert_eq!(colors(&f.next_frame().unwrap()), "GR");
}

/// The frame limit, crossed: refused when counted, before any frame.
#[test]
fn an_animation_over_the_frame_limit_is_refused() {
    let bytes: Arc<[u8]> = Arc::from(animated_gif((1, 1), None, &[([0, 0, 1, 1], 0, Any, 1); 5]));
    let at = Limits {
        max_frames: 5,
        ..Limits::default()
    };
    assert_eq!(
        Frames::new(Arc::clone(&bytes), at).unwrap().frame_count(),
        5
    );
    let under = Limits {
        max_frames: 4,
        ..Limits::default()
    };
    assert!(matches!(
        Frames::new(bytes, under),
        Err(ImageError::TooManyFrames { limit: 4, .. })
    ));
}

/// A frame's own size, crossed: a 1x1 screen with a 3x3 frame, under a
/// 4-pixel limit, is that frame's error, and the next call starts over.
#[test]
fn a_frame_over_the_pixel_limit_is_refused() {
    let bytes: Arc<[u8]> = Arc::from(animated_gif(
        (1, 1),
        None,
        &[([0, 0, 1, 1], 0, Any, 1), ([0, 0, 3, 3], 1, Any, 1)],
    ));
    let limits = Limits {
        max_pixels: 4,
        ..Limits::default()
    };
    let mut f = Frames::new(bytes, limits).unwrap();
    assert_eq!(colors(&f.next_frame().unwrap()), "R");
    assert!(matches!(
        f.next_frame(),
        Err(ImageError::TooLarge { width: 3, .. })
    ));
    assert_eq!(colors(&f.next_frame().unwrap()), "R");
    // The first frame decoded alone holds its frame to the limit too.
    let big = animated_gif((1, 1), None, &[([0, 0, 3, 3], 1, Any, 1)]);
    assert!(matches!(
        decode(&big, None, &limits),
        Err(ImageError::TooLarge { .. })
    ));
}

/// 100,000 frames: counted, and decoded one at a time, each the size of
/// the screen (§15).
#[test]
fn a_hundred_thousand_tiny_frames_cost_one_frame() {
    let frames = vec![([0, 0, 1, 1], 1, Any, 1); 100_000];
    let mut f = frames_of(animated_gif((1, 1), Some(gif::Repeat::Infinite), &frames));
    assert_eq!(f.frame_count(), 100_000);
    for _ in 0..1000 {
        let frame = f.next_frame().unwrap();
        assert_eq!(frame.pixels.len(), 4);
    }
}

/// An animated WebP: frames composed as Skia composes them, the loop
/// count n played n times. testdata/anim.webp is
/// Pillow's: red, half-transparent green, blue; 100, 200, 300 ms; loop 3.
#[test]
fn an_animated_webp_gives_its_frames_and_loops() {
    let mut f = frames_of(include_bytes!("../testdata/anim.webp").to_vec());
    assert_eq!((f.frame_count(), f.repetition_count()), (3, 2));
    let mut seen = Vec::new();
    for _ in 0..4 {
        let frame = f.next_frame().unwrap();
        assert_eq!((frame.width, frame.height), (4, 4));
        seen.push((pixel(&frame, 1, 1), frame.duration_ms));
    }
    // Blue is blended over green, opaque: copied, as Skia does, not
    // rounded to 254 as image-webp's own blend would.
    assert_eq!(
        seen,
        [
            ([255, 0, 0, 255], 100),
            ([0, 128, 0, 128], 200),
            ([0, 0, 255, 255], 300),
            ([255, 0, 0, 255], 100),
        ]
    );
}

/// A truncated animation: counted as far as it parses; a frame cut short
/// is that frame's error, not a panic.
#[test]
fn a_truncated_animation_is_an_error_not_a_panic() {
    let bytes = animated_gif((2, 2), None, &[([0, 0, 2, 2], 0, Any, 1); 3]);
    for cut in 13..bytes.len() {
        if let Ok(mut f) = Frames::new(Arc::from(&bytes[..cut]), Limits::default()) {
            for _ in 0..4 {
                let _ = f.next_frame();
            }
        }
    }
}

/// The worker decodes an animation's frames in turn, the frames shared
/// with the caller.
#[test]
fn the_worker_gives_an_animations_frames_in_turn() {
    let frames = Arc::new(std::sync::Mutex::new(frames_of(animated_gif(
        (1, 1),
        None,
        &[([0, 0, 1, 1], 0, Any, 1), ([0, 0, 1, 1], 1, Any, 2)],
    ))));
    let (tx, rx) = std::sync::mpsc::channel();
    let w = Worker::spawn(move |d| tx.send(d).unwrap()).unwrap();
    for id in 0..3 {
        assert!(w.submit(Job {
            id,
            tag: 0,
            bytes: Arc::from(&[][..]),
            source: Source::Next(Arc::clone(&frames)),
            target: None,
            layout: None,
            limits: Limits::default(),
        }));
    }
    let got: Vec<u32> = (0..3)
        .map(|_| rx.recv().unwrap().result.unwrap().duration_ms)
        .collect();
    assert_eq!(got, [10, 20, 10]);
}

/// A photo decodes to the same pixels with the decoder's SIMD code and
/// without it (`jpeg-simd`): this sum holds for a build of each, on x86_64
/// and on arm64, which CI makes. The
/// photo's chroma is at half size each way, so the upsampling and the
/// color conversion are among what it takes. A decoder that is moved to
/// another version may give other pixels: the sum is then read again. These
/// are libjpeg-turbo's, which the stock engine decodes with, byte for byte.
#[cfg(feature = "jpeg")]
#[test]
fn a_jpeg_decodes_to_the_same_pixels_with_and_without_simd() {
    let f = decode(
        include_bytes!("../testdata/photo.jpg"),
        None,
        &Limits::default(),
    )
    .unwrap();
    assert_eq!((f.width, f.height), (64, 64));
    let sum = sum_of(&f.pixels);
    assert_eq!(sum, 17_543_379_179_381_043_939);
}

/// With several threads a job held up does not hold the ones behind it:
/// their results come first, each on the thread that decoded it, and the
/// held one's when it is let go.
#[test]
fn a_pool_answers_as_jobs_finish_not_as_they_were_queued() {
    let (tx, rx) = std::sync::mpsc::channel();
    let (gate_tx, gate_rx) = std::sync::mpsc::channel::<()>();
    let gate = std::sync::Mutex::new(gate_rx);
    let w = Worker::spawn_pool(2, move |d| {
        // The first job's thread waits here; the other thread goes on.
        if d.id == 0 {
            let _ = gate.lock().unwrap().recv();
        }
        let _ = tx.send(d.id);
    })
    .unwrap();
    // Dropped before the worker if an assertion fails, which lets the
    // held thread go: the worker's drop waits for it.
    let gate_tx = gate_tx;
    let wait = std::time::Duration::from_secs(60);
    assert_eq!(w.threads(), 2);
    let job = |id| Job {
        id,
        tag: 0,
        bytes: include_bytes!("../testdata/gray.png")[..].into(),
        source: Source::Encoded,
        target: None,
        layout: None,
        limits: Limits::default(),
    };
    for id in 0..4 {
        assert!(w.submit(job(id)));
    }
    // A pool that decoded in a row would never answer these: a failure
    // then, and not a wait without end.
    let mut first: Vec<u64> = (0..3)
        .map(|_| rx.recv_timeout(wait).expect("held behind the first job"))
        .collect();
    first.sort_unstable();
    assert_eq!(first, [1, 2, 3]);
    gate_tx.send(()).unwrap();
    assert_eq!(rx.recv_timeout(wait), Ok(0));
}

/// An animation's frames are decoded in the order they were asked for
/// whatever the threads, by the first of them, and other jobs go on
/// meanwhile.
#[test]
fn a_pool_gives_an_animations_frames_in_turn() {
    let frames = Arc::new(std::sync::Mutex::new(frames_of(animated_gif(
        (1, 1),
        None,
        &[([0, 0, 1, 1], 0, Any, 1), ([0, 0, 1, 1], 1, Any, 2)],
    ))));
    let (tx, rx) = std::sync::mpsc::channel();
    let w = Worker::spawn_pool(4, move |d| {
        let on = std::thread::current().name().map(str::to_owned);
        tx.send((d, on)).unwrap();
    })
    .unwrap();
    for id in 0..40 {
        let frame = id % 2 == 0;
        assert!(w.submit(Job {
            id,
            tag: 0,
            bytes: if frame {
                Arc::from(&[][..])
            } else {
                include_bytes!("../testdata/gray.png")[..].into()
            },
            source: if frame {
                Source::Next(Arc::clone(&frames))
            } else {
                Source::Encoded
            },
            target: None,
            layout: None,
            limits: Limits::default(),
        }));
    }
    let mut got: Vec<(u64, u32, Option<String>)> = (0..40)
        .map(|_| {
            let (d, on) = rx.recv().unwrap();
            (d.id, d.result.unwrap().duration_ms, on)
        })
        .collect();
    got.sort();
    for (n, (id, duration, on)) in got.iter().filter(|g| g.0 % 2 == 0).enumerate() {
        assert_eq!(*duration, if n % 2 == 0 { 10 } else { 20 }, "job {id}");
        assert_eq!(on.as_deref(), Some("fl-image"), "job {id}");
    }
}

/// An image over [`ALONE_PIXELS`] is decoded with no other decode in
/// flight, whatever the threads, and is not kept waiting by the smaller
/// ones queued behind it; those are decoded several at once.
#[test]
fn a_pool_decodes_a_large_image_alone() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    const LARGE: u64 = 6;
    let (width, height) = (4096u32, 2049u32);
    assert!(u64::from(width) * u64::from(height) > ALONE_PIXELS);
    let large: Arc<[u8]> = vec![9u8; width as usize * height as usize * 4].into();
    // In the sink a job is still in flight: how many are, and the most
    // there were with the large one and without it.
    let active = Arc::new(AtomicUsize::new(0));
    let beside_large = Arc::new(AtomicUsize::new(0));
    let most = Arc::new(AtomicUsize::new(0));
    let (tx, rx) = std::sync::mpsc::channel();
    let w = {
        let (active, beside_large, most) = (
            Arc::clone(&active),
            Arc::clone(&beside_large),
            Arc::clone(&most),
        );
        Worker::spawn_pool(4, move |d| {
            let now = active.fetch_add(1, Ordering::AcqRel) + 1;
            if d.id == LARGE {
                // Long enough for another thread to begin one if it could.
                std::thread::sleep(std::time::Duration::from_millis(100));
                beside_large.fetch_max(active.load(Ordering::Acquire), Ordering::AcqRel);
            } else {
                std::thread::sleep(std::time::Duration::from_millis(20));
                most.fetch_max(now, Ordering::AcqRel);
            }
            active.fetch_sub(1, Ordering::AcqRel);
            let _ = tx.send((d.id, d.result.map(|f| f.width)));
        })
        .unwrap()
    };
    for id in 0..13 {
        let job = if id == LARGE {
            Job {
                id,
                tag: 0,
                bytes: Arc::clone(&large),
                source: Source::Raw(Raw {
                    width,
                    height,
                    row_bytes: width as usize * 4,
                    pixels: RawPixels::Rgba8888,
                }),
                target: None,
                layout: None,
                limits: Limits::default(),
            }
        } else {
            Job {
                id,
                tag: 0,
                bytes: include_bytes!("../testdata/gray.png")[..].into(),
                source: Source::Encoded,
                target: None,
                layout: None,
                limits: Limits::default(),
            }
        };
        assert!(w.submit(job));
    }
    let wait = std::time::Duration::from_secs(60);
    let got: Vec<(u64, Result<u32, ImageError>)> = (0..13)
        .map(|_| rx.recv_timeout(wait).expect("every job answered"))
        .collect();
    assert!(
        got.iter().all(|(id, r)| r.is_ok() || *id != LARGE),
        "{got:?}"
    );
    assert_eq!(
        got.iter().find(|g| g.0 == LARGE).map(|g| g.1.clone()),
        Some(Ok(width))
    );
    // Alone, itself the one in flight.
    assert_eq!(beside_large.load(Ordering::Acquire), 1);
    // Not last: the six queued behind it waited for it.
    let at = got.iter().position(|g| g.0 == LARGE).unwrap();
    assert!(at <= 6, "answered {at} of 13: {got:?}");
    // And the small ones went several at once.
    assert!(most.load(Ordering::Acquire) > 1);
}

/// A pool has at least one thread and at most [`MAX_DECODE_THREADS`],
/// and finishes what is queued when it is dropped.
#[test]
fn a_pool_is_held_to_its_limits_and_finishes_what_is_queued() {
    let done = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    for (asked, has) in [(0, 1), (3, 3), (usize::MAX, MAX_DECODE_THREADS)] {
        let count = Arc::clone(&done);
        let w = Worker::spawn_pool(asked, move |_| {
            count.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        })
        .unwrap();
        assert_eq!(w.threads(), has);
        for id in 0..16 {
            assert!(w.submit(Job {
                id,
                tag: 0,
                bytes: include_bytes!("../testdata/gray.png")[..].into(),
                source: Source::Encoded,
                target: None,
                layout: None,
                limits: Limits::default(),
            }));
        }
    }
    assert_eq!(done.load(std::sync::atomic::Ordering::Acquire), 48);
}

/// A reservation the allocator refuses is `OutOfMemory`, not an abort
/// (§15): the size past any heap, and a size past `usize`.
#[test]
fn a_failed_reservation_is_out_of_memory() {
    assert_eq!(buffer(usize::MAX), Err(ImageError::OutOfMemory));
    assert_eq!(
        buffer(isize::MAX as usize - 4),
        Err(ImageError::OutOfMemory)
    );
}

/// A PNG header read is held to 16 MiB of ancillary data (§15): a text
/// chunk past it, read on the UI thread, is refused; one within it read.
#[test]
fn a_png_header_past_its_byte_limit_is_refused() {
    let png_with_text = |len: usize| {
        let mut bytes = Vec::new();
        {
            let mut e = png::Encoder::new(&mut bytes, 1, 1);
            e.set_color(png::ColorType::Rgba);
            e.add_text_chunk("Comment".into(), "x".repeat(len)).unwrap();
            let mut w = e.write_header().unwrap();
            w.write_image_data(&[0, 0, 0, 0]).unwrap();
        }
        bytes
    };
    assert!(header(&png_with_text(1 << 20)).is_ok());
    assert!(matches!(
        header(&png_with_text(HEADER_BYTES + (1 << 20))),
        Err(ImageError::Decode(e)) if e.contains("limits are exceeded")
    ));
}

/// Float pixels are kept as they are, values past one and below zero
/// included, and converted as a `TargetPixelFormat` asks: to bytes clamped
/// for `dontCare`, to a single channel's red, and from bytes to floats.
#[test]
fn float_pixels_are_kept_and_converted_as_asked() {
    let texel = [2.5f32, -1.0, 0.25, 1.0];
    let bytes: Vec<u8> = texel.iter().flat_map(|v| v.to_le_bytes()).collect();
    let raw = Raw {
        width: 1,
        height: 1,
        row_bytes: 16,
        pixels: RawPixels::RgbaFloat32,
    };
    let f = from_raw(&bytes, &raw, None, &Limits::default()).unwrap();
    assert_eq!(f.layout, Layout::Rgba32Float);
    assert_eq!(f.pixels, bytes);

    let kept = converted(f.clone(), Some(Layout::Rgba32Float)).unwrap();
    assert_eq!(kept.pixels, bytes);
    let rgba8 = converted(f.clone(), None).unwrap();
    assert_eq!(
        (rgba8.layout, rgba8.pixels),
        (Layout::Rgba8, vec![255, 0, 64, 255])
    );
    let red = converted(f, Some(Layout::R32Float)).unwrap();
    assert_eq!(red.pixels, 2.5f32.to_le_bytes());

    let bytes8 = [255u8, 0, 51, 255];
    let raw8 = Raw {
        width: 1,
        height: 1,
        row_bytes: 4,
        pixels: RawPixels::Rgba8888,
    };
    let f = from_raw(&bytes8, &raw8, None, &Limits::default()).unwrap();
    let float = converted(f, Some(Layout::Rgba32Float)).unwrap();
    let got: Vec<f32> = float
        .pixels
        .chunks_exact(4)
        .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .collect();
    assert_eq!(got, [1.0, 0.0, 0.2, 1.0]);
}

/// Float pixels are not resized: refused with why, not resampled as bytes.
#[test]
fn float_pixels_at_another_size_are_refused() {
    let raw = Raw {
        width: 2,
        height: 2,
        row_bytes: 8,
        pixels: RawPixels::RFloat32,
    };
    let e = from_raw(&[0; 16], &raw, Some((4, 4)), &Limits::default()).unwrap_err();
    assert!(e.to_string().contains("float"), "{e}");
}

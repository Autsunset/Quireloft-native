use quireloft_raster::TiffDocument;
use std::io::Cursor;
use tiff::encoder::{colortype::Gray16, TiffEncoder};

#[test]
fn multipage_fax_matches_reference_pixels_after_seeking_backwards() {
    let bytes = include_bytes!("../../验收样本/两页扫描件.tiff");
    let mut doc = TiffDocument::new(bytes.to_vec()).unwrap();
    assert_eq!(doc.pages(), 2);
    for (page, expected) in [(1, 3414136148), (0, 3052291212), (1, 3414136148)] {
        let mut bitmap = doc.render(page).unwrap();
        assert_eq!((bitmap.width, bitmap.height), (640, 800));
        let hash = bitmap.pixels().iter().fold(0x811c9dc5u32, |n, &b| {
            (n ^ u32::from(b)).wrapping_mul(0x01000193)
        });
        assert_eq!(hash, expected);
    }
    assert!(doc.render(2).is_err());
    assert!(TiffDocument::new(vec![0; 12]).is_err());
}

#[test]
fn odd_width_group_three_preserves_row_padding_and_polarity() {
    let mut doc = TiffDocument::new(include_bytes!("fixtures/fax3.tif").to_vec()).unwrap();
    let pixels = doc.render(0).unwrap().pixels();
    for y in 0..5 {
        for x in 0..13 {
            let gray = if (x + 2 * y) % 5 < 2 { 255 } else { 0 };
            assert_eq!(&pixels[(y * 13 + x) * 4..][..4], &[gray, gray, gray, 255]);
        }
    }
}

#[test]
fn planar_rgb_and_orientation_apply_to_each_color_channel() {
    let mut doc = TiffDocument::new(include_bytes!("fixtures/planar.tif").to_vec()).unwrap();
    let mut bitmap = doc.render(0).unwrap();
    assert_eq!((bitmap.width, bitmap.height), (2, 3));
    let expected: Vec<u8> = [40, 10, 50, 20, 60, 30]
        .into_iter()
        .flat_map(|v| [v, v + 1, v + 2, 255])
        .collect();
    assert_eq!(bitmap.pixels(), expected);
}

#[test]
fn indexed_palette_can_be_read_repeatedly() {
    let mut doc = TiffDocument::new(include_bytes!("fixtures/palette.tif").to_vec()).unwrap();
    for _ in 0..2 {
        assert_eq!(
            doc.render(0).unwrap().pixels(),
            [255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255]
        );
    }
}

#[test]
fn sixteen_bit_grayscale_scales_to_display_range() {
    let mut bytes = Cursor::new(Vec::new());
    TiffEncoder::new(&mut bytes)
        .unwrap()
        .write_image::<Gray16>(3, 1, &[0, 32768, 65535])
        .unwrap();
    let mut doc = TiffDocument::new(bytes.into_inner()).unwrap();
    assert_eq!(
        doc.render(0).unwrap().pixels(),
        [0, 0, 0, 255, 128, 128, 128, 255, 255, 255, 255, 255]
    );
}

use quireloft_raster::TiffDocument;
use serde_json::Value;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
const IJ: &[u8] = include_bytes!("../../验收样本/浮点标定堆栈.tif");
const OME: &[u8] = include_bytes!("../../验收样本/双通道荧光标样.ome.tif");
#[test]
fn imagej_raw_measurement_and_calibration() {
    let mut d = TiffDocument::new(IJ.to_vec()).unwrap();
    let info: Value = serde_json::from_str(&d.info().unwrap()).unwrap();
    let s = &info["series"][0];
    assert_eq!(s["c"], 2);
    assert_eq!(s["z"], 3);
    assert_eq!(s["t"], 2);
    assert_eq!(s["calibration"]["x"]["value"], 0.25);
    assert_eq!(s["calibration"]["x"]["unit"], "µm");
    let packet = d.plane(0, 1, 2, 1).unwrap();
    assert_eq!(packet[8], 4);
    let raw: Vec<_> = packet[12..]
        .chunks_exact(4)
        .map(|b| f32::from_le_bytes(b.try_into().unwrap()))
        .collect();
    assert!(raw[47].is_nan());
    let roi: Vec<_> = (3..5)
        .flat_map(|y| raw[y * 48 + 2..y * 48 + 6].iter().copied())
        .collect();
    assert_eq!(roi.iter().sum::<f32>() / 8., 1200.125);
    assert_eq!(roi[0], 1199.5);
    assert_eq!(roi[7], 1200.75);
}

#[test]
fn preview_range_ignores_nonfinite_samples_and_handles_flat_images() {
    use std::io::Cursor;
    use tiff::encoder::{colortype::Gray32Float, TiffEncoder};

    for (samples, expected) in [
        ([f32::NAN, -3.5, 900., f32::INFINITY], [-3.5, 900.]),
        (
            [f32::INFINITY, f32::NAN, f32::NEG_INFINITY, f32::NAN],
            [0., 1.],
        ),
        ([-16., -16., -16., -16.], [-16., -15.]),
    ] {
        let mut out = Cursor::new(Vec::new());
        TiffEncoder::new(&mut out)
            .unwrap()
            .write_image::<Gray32Float>(2, 2, &samples)
            .unwrap();
        let mut doc = TiffDocument::new(out.into_inner()).unwrap();
        let raw = doc.plane(0, 0, 0, 0).unwrap();
        let preview = doc.preview_plane(0, 0, 0, 0).unwrap();
        let (plane, range) = preview.split_at(raw.len());
        assert_eq!(plane, raw);
        assert_eq!(range.len(), 16);
        assert_eq!(
            [0, 8].map(|i| f64::from_le_bytes(range[i..i + 8].try_into().unwrap())),
            expected
        );
    }
}
#[test]
fn ome_ifd_order_and_channel_metadata() {
    let mut d = TiffDocument::new(OME.to_vec()).unwrap();
    let info: Value = serde_json::from_str(&d.info().unwrap()).unwrap();
    let s = &info["series"][0];
    assert_eq!(s["channels"][0]["name"], "Green");
    assert_eq!(s["channels"][1]["color"], serde_json::json!([255, 0, 255]));
    for t in 0..2 {
        for z in 0..3 {
            for c in 0..2 {
                let data = d.plane(0, c, z, t).unwrap();
                assert_eq!(
                    u16::from_le_bytes([data[12], data[13]]) as usize,
                    1000 * t + 100 * z + 10 * c
                );
            }
        }
    }
    assert_eq!(s["positions"]["11"]["z"]["value"], 5.0);
    assert!(d.plane(0, 2, 0, 0).is_err());
}
#[test]
fn reads_only_selected_range_above_four_gib() {
    let header = include_bytes!("fixtures/virtual-header.bin");
    let first = header.len() as u64;
    let stride = 512u64 * 512 * 2;
    let size = first + 8200 * stride;
    let total = Arc::new(AtomicUsize::new(0));
    let log = total.clone();
    let mut d = TiffDocument::from_ranges(size, move |start, out| {
        log.fetch_add(out.len(), Ordering::Relaxed);
        for (i, b) in out.iter_mut().enumerate() {
            let p = start + i as u64;
            *b = if p < first {
                header[p as usize]
            } else {
                let delta = p - first;
                ((delta / stride) as u16).to_le_bytes()[(delta % 2) as usize]
            };
        }
        Ok(())
    })
    .unwrap();
    assert_eq!(d.pages(), 8200);
    let frame = d.plane(0, 0, 8199, 0).unwrap();
    assert_eq!(u16::from_le_bytes([frame[12], frame[13]]), 8199);
    assert!(total.load(Ordering::Relaxed) < 1024 * 1024);
}
#[test]
fn bigtiff_big_endian_float_strip_above_four_gib() {
    let header = include_bytes!("fixtures/bigtiff-header.bin");
    let start = (1u64 << 32) + 128;
    let pixels = [-0.5f32, 4097.125].map(f32::to_be_bytes).concat();
    let mut d = TiffDocument::from_ranges(start + 8, move |a, out| {
        for (i, v) in out.iter_mut().enumerate() {
            let p = a + i as u64;
            *v = if p >= start {
                pixels[(p - start) as usize]
            } else {
                header.get(p as usize).copied().unwrap_or(0)
            };
        }
        Ok(())
    })
    .unwrap();
    let packet = d.plane(0, 0, 0, 0).unwrap();
    assert_eq!(
        &packet[12..],
        [-0.5f32, 4097.125].map(f32::to_le_bytes).concat()
    );
}
#[test]
fn white_is_zero_does_not_change_scientific_samples() {
    for (bytes, kind) in [
        (include_bytes!("fixtures/signed-white.tif").as_slice(), 3),
        (include_bytes!("fixtures/half-white.tif").as_slice(), 5),
    ] {
        let mut d = TiffDocument::new(bytes.to_vec()).unwrap();
        let p = d.plane(0, 0, 0, 0).unwrap();
        assert_eq!(&p[8..10], &[kind, 1]);
        if kind == 3 {
            assert_eq!(i16::from_le_bytes([p[12], p[13]]), -1)
        } else {
            assert_eq!(f32::from_le_bytes(p[12..16].try_into().unwrap()), -1.5)
        }
    }
}

#[test]
fn maps_multiple_series_and_leaves_external_planes_unavailable() {
    use std::io::Cursor;
    use tiff::encoder::{colortype::Gray16, TiffEncoder};
    use tiff::tags::Tag;
    let xml = r#"<OME xmlns="http://www.openmicroscopy.org/Schemas/OME/2016-06" UUID="urn:uuid:local"><Image Name="First"><Pixels DimensionOrder="XYZCT" Type="uint16" SizeX="1" SizeY="1" SizeC="1" SizeZ="2" SizeT="1"><TiffData IFD="1"/><TiffData IFD="0" FirstZ="1"><UUID FileName="other.ome.tif">urn:uuid:other</UUID></TiffData></Pixels></Image><Image Name="Second"><Pixels DimensionOrder="XYCZT" Type="uint16" SizeX="1" SizeY="1" SizeC="1" SizeZ="1" SizeT="1"><TiffData IFD="0"/></Pixels></Image></OME>"#;
    let mut out = Cursor::new(Vec::new());
    {
        let mut enc = TiffEncoder::new(&mut out).unwrap();
        let mut first = enc.new_image::<Gray16>(1, 1).unwrap();
        first
            .encoder()
            .write_tag(Tag::ImageDescription, xml)
            .unwrap();
        first.write_data(&[17]).unwrap();
        enc.write_image::<Gray16>(1, 1, &[23]).unwrap();
    }
    let mut doc = TiffDocument::new(out.into_inner()).unwrap();
    assert_eq!(&doc.plane(0, 0, 0, 0).unwrap()[12..], &23u16.to_le_bytes());
    assert!(doc.plane(0, 0, 1, 0).unwrap_err().contains("companion"));
    assert_eq!(&doc.plane(1, 0, 0, 0).unwrap()[12..], &17u16.to_le_bytes());
}

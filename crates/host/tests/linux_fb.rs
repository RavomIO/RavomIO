//! Linux framebuffer and evdev tests.
#![cfg(target_os = "linux")]

use ravomio_ui::{Canvas, Color, DamageList, IRect, PalEvent, Rgb565, render_strips};

#[test]
fn evdev_mapper_translates_touch_and_keys() {
    use ravomio_host::linux_fb::{EvdevMapper, RawInputEvent};
    let mut mapper = EvdevMapper::new();
    assert_eq!(
        mapper.map_event(RawInputEvent {
            event_type: EvdevMapper::EV_ABS,
            code: EvdevMapper::ABS_X,
            value: 120,
        }),
        None
    );
    assert_eq!(
        mapper.map_event(RawInputEvent {
            event_type: EvdevMapper::EV_ABS,
            code: EvdevMapper::ABS_Y,
            value: 45,
        }),
        None
    );
    assert_eq!(
        mapper.map_event(RawInputEvent {
            event_type: EvdevMapper::EV_SYN,
            code: 0,
            value: 0,
        }),
        Some(PalEvent::PointerMove { x: 120, y: 45 })
    );
    assert_eq!(
        mapper.map_event(RawInputEvent {
            event_type: EvdevMapper::EV_KEY,
            code: EvdevMapper::BTN_TOUCH,
            value: 1,
        }),
        Some(PalEvent::PointerDown { x: 120, y: 45 })
    );
    assert_eq!(
        mapper.map_event(RawInputEvent {
            event_type: EvdevMapper::EV_KEY,
            code: EvdevMapper::KEY_DOWN,
            value: 1,
        }),
        Some(PalEvent::FocusNext)
    );
}

#[test]
fn linux_fb_sink_writes_exact_dirty_bytes_and_decodes_evdev() {
    use ravomio_host::linux_fb::{FbInfo, LinuxFbSink, RawInputEvent};
    use std::fs;

    let path = std::env::temp_dir().join("ravomio_ui_test_fb0.bin");
    // 16x8 RGB565 framebuffer = 256 bytes
    fs::write(&path, vec![0u8; 16 * 8 * 2]).unwrap();

    let info = FbInfo {
        width: 16,
        height: 8,
        bits_per_pixel: 16,
        stride_bytes: 32,
    };
    let mut sink = LinuxFbSink::open_with_info(&path, info).unwrap();
    let mut strip = [Rgb565::BLACK; 64];
    let mut dmg = DamageList::<4>::with_bounds(info.bounds());
    let dirty = IRect::new(2, 1, 4, 2);
    dmg.push(dirty);

    let stats = render_strips(&dmg, Color::BLACK, &mut strip, &mut sink, |c| {
        c.fill_rect(dirty, Color::WHITE);
    })
    .unwrap();
    assert_eq!(stats.bytes, 16); // 4 * 2 * 2 B

    let raw = fs::read(&path).unwrap();
    let _ = fs::remove_file(&path);

    for y in 0..8usize {
        for x in 0..16usize {
            let off = y * 32 + x * 2;
            let px = u16::from_le_bytes([raw[off], raw[off + 1]]);
            let expected = if dirty.contains(x as i32, y as i32) {
                Rgb565::WHITE.0
            } else {
                0
            };
            assert_eq!(px, expected, "fb0 pixel mismatch at ({x}, {y})");
        }
    }

    // Verify 64-bit Linux input_event decoding (EV_KEY=1, KEY_ENTER=28, value=1)
    let mut ev64 = [0u8; 24];
    ev64[16..18].copy_from_slice(&1u16.to_le_bytes());
    ev64[18..20].copy_from_slice(&28u16.to_le_bytes());
    ev64[20..24].copy_from_slice(&1i32.to_le_bytes());
    assert_eq!(
        RawInputEvent::from_le_bytes(&ev64),
        Some(RawInputEvent {
            event_type: 1,
            code: 28,
            value: 1,
        })
    );
}

#[test]
fn linux_fb_sink_preserves_stride_padding_sentinel_and_supports_visible_offset_and_clip() {
    use ravomio_host::linux_fb::{FbInfo, LinuxFbSink};
    use ravomio_ui::DisplaySink;
    use std::fs;

    let path = std::env::temp_dir().join("ravomio_ui_test_fb0_layout_rgb565.bin");
    // Backing buffer: stride = 20 bytes (10 px wide), 6 rows total = 120 bytes.
    // Visible viewport: 4x3 starting at offset (2, 1).
    let stride = 20usize;
    let total_rows = 6usize;
    let sentinel = 0xA5u8;
    fs::write(&path, vec![sentinel; stride * total_rows]).unwrap();

    let info = FbInfo {
        width: 4,
        height: 3,
        bits_per_pixel: 16,
        stride_bytes: stride,
    };
    let mut sink = LinuxFbSink::open_with_info(&path, info)
        .unwrap()
        .with_visible_offset(2, 1);

    // Rect extends past right (x=6 > 4) and bottom (y=4 > 3) to exercise clipping.
    let rect = IRect::new(2, 1, 4, 3);
    let pixels = vec![Rgb565::WHITE; (rect.width() * rect.height()) as usize];
    sink.flush(rect, &pixels).unwrap();

    let raw = fs::read(&path).unwrap();
    let _ = fs::remove_file(&path);

    for row in 0..total_rows {
        for byte_x in 0..stride {
            let off = row * stride + byte_x;
            // Clipped region in viewport is x=[2..4), y=[1..3).
            // With visible offset (2, 1), backing coordinates are x=[4..6), y=[2..4).
            let in_written = (2..4).contains(&row) && (8..12).contains(&byte_x);
            let expected = if in_written { 0xFF } else { sentinel };
            assert_eq!(
                raw[off], expected,
                "rgb565 byte mismatch at row={row}, byte_x={byte_x}"
            );
        }
    }
}

#[test]
fn linux_fb_sink_xrgb8888_respects_padding_and_visible_offset() {
    use ravomio_host::linux_fb::{FbInfo, LinuxFbSink};
    use ravomio_ui::{DisplaySink, Xrgb8888};
    use std::fs;

    let path = std::env::temp_dir().join("ravomio_ui_test_fb0_layout_xrgb8888.bin");
    // Backing buffer: stride = 24 bytes (6 px wide, 8 bytes padding after 4 px visible), 4 rows.
    let stride = 24usize;
    let total_rows = 4usize;
    let sentinel = 0x5Au8;
    fs::write(&path, vec![sentinel; stride * total_rows]).unwrap();

    let info = FbInfo {
        width: 4,
        height: 2,
        bits_per_pixel: 32,
        stride_bytes: stride,
    };
    let mut sink = LinuxFbSink::open_with_info(&path, info)
        .unwrap()
        .with_visible_offset(1, 1);

    let px = Xrgb8888(0x0011_2233);
    let rect = IRect::new(0, 0, 2, 1);
    sink.flush(rect, &[px, px]).unwrap();

    let raw = fs::read(&path).unwrap();
    let _ = fs::remove_file(&path);

    let expected_px = px.0.to_le_bytes();
    for row in 0..total_rows {
        for byte_x in 0..stride {
            let off = row * stride + byte_x;
            // Visible offset (1, 1) -> row 1, x=[1..3) -> bytes [4..12)
            let expected = if row == 1 && (4..12).contains(&byte_x) {
                expected_px[(byte_x - 4) % 4]
            } else {
                sentinel
            };
            assert_eq!(
                raw[off], expected,
                "xrgb8888 byte mismatch at row={row}, byte_x={byte_x}"
            );
        }
    }
}

#[test]
fn linux_fb_sink_rejects_invalid_bpp_stride_and_short_file() {
    use ravomio_host::linux_fb::{FbInfo, LinuxFbSink};
    use ravomio_ui::{DisplaySink, Xrgb8888};
    use std::fs;
    use std::io::ErrorKind;

    let path = std::env::temp_dir().join("ravomio_ui_test_fb0_errors.bin");
    fs::write(&path, vec![0u8; 16]).unwrap();

    // Unsupported bpp (24-bit) rejected for both Rgb565 and Xrgb8888.
    let info_24 = FbInfo {
        width: 4,
        height: 2,
        bits_per_pixel: 24,
        stride_bytes: 12,
    };
    let mut sink = LinuxFbSink::open_with_info(&path, info_24).unwrap();
    let rect = IRect::new(0, 0, 1, 1);
    assert_eq!(
        DisplaySink::<Rgb565>::flush(&mut sink, rect, &[Rgb565::WHITE])
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidInput
    );
    assert_eq!(
        DisplaySink::<Xrgb8888>::flush(&mut sink, rect, &[Xrgb8888(0)])
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidInput
    );

    // Stride smaller than visible row width rejected.
    let bad_stride = FbInfo {
        width: 4,
        height: 2,
        bits_per_pixel: 16,
        stride_bytes: 6,
    };
    let mut sink = LinuxFbSink::open_with_info(&path, bad_stride).unwrap();
    assert_eq!(
        DisplaySink::<Rgb565>::flush(&mut sink, rect, &[Rgb565::WHITE])
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidInput
    );

    // Backing file shorter than target write range rejected with UnexpectedEof.
    let short_info = FbInfo {
        width: 4,
        height: 4,
        bits_per_pixel: 16,
        stride_bytes: 8,
    };
    let mut sink = LinuxFbSink::open_with_info(&path, short_info).unwrap();
    let full = IRect::new(0, 0, 4, 4);
    assert_eq!(
        DisplaySink::<Rgb565>::flush(&mut sink, full, &[Rgb565::WHITE; 16])
            .unwrap_err()
            .kind(),
        ErrorKind::UnexpectedEof
    );

    let _ = fs::remove_file(&path);
}

#[test]
fn evdev_mapper_handles_disconnect_syn_dropped_and_reconnect() {
    use ravomio_host::linux_fb::{EvdevMapper, RawInputEvent};
    let mut mapper = EvdevMapper::new();

    // Move and press on first device (e.g. 0..120).
    assert_eq!(
        mapper.map_event(RawInputEvent {
            event_type: EvdevMapper::EV_ABS,
            code: EvdevMapper::ABS_X,
            value: 100,
        }),
        None
    );
    assert_eq!(
        mapper.map_event(RawInputEvent {
            event_type: EvdevMapper::EV_ABS,
            code: EvdevMapper::ABS_Y,
            value: 50,
        }),
        None
    );
    assert_eq!(
        mapper.map_event(RawInputEvent {
            event_type: EvdevMapper::EV_SYN,
            code: EvdevMapper::SYN_REPORT,
            value: 0,
        }),
        Some(PalEvent::PointerMove { x: 100, y: 50 })
    );
    assert_eq!(
        mapper.map_event(RawInputEvent {
            event_type: EvdevMapper::EV_KEY,
            code: EvdevMapper::BTN_TOUCH,
            value: 1,
        }),
        Some(PalEvent::PointerDown { x: 100, y: 50 })
    );
    // Duplicate press while already down is ignored.
    assert_eq!(
        mapper.map_event(RawInputEvent {
            event_type: EvdevMapper::EV_KEY,
            code: EvdevMapper::BTN_TOUCH,
            value: 1,
        }),
        None
    );

    // Partial move followed by SYN_DROPPED discards the uncommitted move and releases pointer.
    assert_eq!(
        mapper.map_event(RawInputEvent {
            event_type: EvdevMapper::EV_ABS,
            code: EvdevMapper::ABS_X,
            value: 200,
        }),
        None
    );
    assert_eq!(
        mapper.map_event(RawInputEvent {
            event_type: EvdevMapper::EV_SYN,
            code: EvdevMapper::SYN_DROPPED,
            value: 0,
        }),
        Some(PalEvent::PointerUp { x: 200, y: 50 })
    );
    // Subsequent SYN_REPORT without new ABS events does not emit a stale move.
    assert_eq!(
        mapper.map_event(RawInputEvent {
            event_type: EvdevMapper::EV_SYN,
            code: EvdevMapper::SYN_REPORT,
            value: 0,
        }),
        None
    );
    // Stray release after lost sync does not emit a ghost PointerUp.
    assert_eq!(
        mapper.map_event(RawInputEvent {
            event_type: EvdevMapper::EV_KEY,
            code: EvdevMapper::BTN_TOUCH,
            value: 0,
        }),
        None
    );

    // Reconnect: reset clears state; holding touch then calling reset releases cleanly.
    assert_eq!(mapper.reset(), None);
    assert_eq!(
        mapper.map_event(RawInputEvent {
            event_type: EvdevMapper::EV_ABS,
            code: EvdevMapper::ABS_X,
            value: 480,
        }),
        None
    );
    assert_eq!(
        mapper.map_event(RawInputEvent {
            event_type: EvdevMapper::EV_ABS,
            code: EvdevMapper::ABS_Y,
            value: 320,
        }),
        None
    );
    assert_eq!(
        mapper.map_event(RawInputEvent {
            event_type: EvdevMapper::EV_SYN,
            code: EvdevMapper::SYN_REPORT,
            value: 0,
        }),
        Some(PalEvent::PointerMove { x: 480, y: 320 })
    );
    assert_eq!(
        mapper.map_event(RawInputEvent {
            event_type: EvdevMapper::EV_KEY,
            code: EvdevMapper::BTN_TOUCH,
            value: 1,
        }),
        Some(PalEvent::PointerDown { x: 480, y: 320 })
    );
    assert_eq!(mapper.reset(), Some(PalEvent::PointerUp { x: 480, y: 320 }));
    assert_eq!(mapper.reset(), None);
}

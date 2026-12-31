//! Minimal reproducible example of cross-thread sensor snapshot consistency
//! across multi-strip display rendering (Issue #91).
//!
//! Run with:
//! ```sh
//! cargo run -p ravomio-host --example sensor_snapshot
//! ```

use ravomio_host::sensor_snapshot::snapshot_channel;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ImuFrame {
    temp_c_x10: i32,
    pressure_hpa: i32,
}

fn main() {
    let (writer, mut reader) = snapshot_channel(ImuFrame {
        temp_c_x10: 250,
        pressure_hpa: 1013,
    });

    // Frame 1: lock snapshot at frame start.
    let f1 = reader.lock_frame();
    println!(
        "frame 1 strip 0 -> version={} temp_c_x10={} pressure_hpa={}",
        f1.version, f1.value.temp_c_x10, f1.value.pressure_hpa
    );

    // Simulate background sensor thread updating readings mid-frame.
    let next_ver = writer.publish(ImuFrame {
        temp_c_x10: 265,
        pressure_hpa: 1009,
    });
    println!("(mid-frame publish -> version={next_ver})");

    // Strip 1 of frame 1 must still read the locked old snapshot.
    let f1_strip1 = reader.current();
    println!(
        "frame 1 strip 1 -> version={} temp_c_x10={} pressure_hpa={}",
        f1_strip1.version, f1_strip1.value.temp_c_x10, f1_strip1.value.pressure_hpa
    );
    assert_eq!(f1, f1_strip1);

    // Frame 2: lock once at frame start and see the new snapshot across all strips.
    let f2 = reader.lock_frame();
    println!(
        "frame 2 strip 0 -> version={} temp_c_x10={} pressure_hpa={}",
        f2.version, f2.value.temp_c_x10, f2.value.pressure_hpa
    );
    let f2_strip1 = reader.current();
    println!(
        "frame 2 strip 1 -> version={} temp_c_x10={} pressure_hpa={}",
        f2_strip1.version, f2_strip1.value.temp_c_x10, f2_strip1.value.pressure_hpa
    );
    assert_eq!(f2.version, next_ver);
    assert_eq!(f2, f2_strip1);

    println!("OK: snapshot consistency verified across strips and frames.");
}

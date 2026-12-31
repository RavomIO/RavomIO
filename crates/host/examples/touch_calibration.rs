//! Minimal reproducible touch calibration wizard & error report example (host-simulated).
//!
//! Run:
//!   cargo run -p ravomio-host --example touch_calibration

use ravomio_host::touch_calibration::{CalibrationState, CalibrationWizard, TouchSample};

fn main() {
    let mut wizard = CalibrationWizard::five_point(284, 240);
    while let Some((sx, sy)) = wizard.next_target() {
        // Simulated raw ADC readings with scale + offset.
        let raw_x = sx * 12 + 180;
        let raw_y = sy * 15 + 120;
        wizard.record_raw(raw_x, raw_y);
    }

    let holdout = [
        TouchSample {
            raw_x: 100 * 12 + 180,
            raw_y: 80 * 15 + 120,
            screen_x: 100,
            screen_y: 80,
        },
        TouchSample {
            raw_x: 210 * 12 + 180,
            raw_y: 190 * 15 + 120,
            screen_x: 210,
            screen_y: 190,
        },
    ];

    let report = wizard.finish(&holdout).expect("valid 5-point fit");
    println!("{}", report.format_summary());
    println!("{}", report.params.export_rust_const("TOUCH_CAL_Q16"));

    // Verify invalid collinear update preserves previous valid parameters.
    let mut state = CalibrationState::new(report.params);
    let collinear = [
        TouchSample {
            raw_x: 10,
            raw_y: 10,
            screen_x: 1,
            screen_y: 1,
        },
        TouchSample {
            raw_x: 20,
            raw_y: 20,
            screen_x: 2,
            screen_y: 2,
        },
        TouchSample {
            raw_x: 30,
            raw_y: 30,
            screen_x: 3,
            screen_y: 3,
        },
    ];
    let err = state.update_from_samples(&collinear).unwrap_err();
    println!("fallback check: err={err}, preserved={}", state.active() == report.params);
}

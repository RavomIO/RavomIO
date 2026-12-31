use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use ravomio_host::golden::{CheckOutcome, GoldenError, GoldenMode, GoldenProfile, GoldenStore};

static SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "ravomio_golden_{label}_{}_{n}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn missing_and_mismatch_fail_without_mutating_baseline() {
    let root = temp_dir("missing_mismatch");
    let baselines = root.join("baselines");
    let review = root.join("review");
    let profile = GoldenProfile::new("assets-v1", "software", "xrgb8888");

    let img_a = vec![0x0011_2233u32; 4 * 4];
    let mut img_b = img_a.clone();
    img_b[0] = 0x00FF_0000;

    // 1. Missing baseline fails in Compare mode and writes candidate PNG.
    let mut cmp = GoldenStore::new(&baselines, &review, GoldenMode::Compare).with_ci(false);
    let err = cmp.check(&profile, "home", 4, 4, &img_a).unwrap_err();
    assert!(matches!(err, GoldenError::MissingBaseline { .. }));
    assert!(!cmp.baseline_path(&profile, "home").exists());
    assert_eq!(cmp.pending().len(), 1);
    assert!(cmp.pending()[0].actual_png.exists());
    assert!(cmp.format_pending_report().contains("assets-v1/software/xrgb8888/home"));

    // 2. Explicit approve writes baseline.
    let mut appr = GoldenStore::new(&baselines, &review, GoldenMode::Approve).with_ci(false);
    let ok = appr.check(&profile, "home", 4, 4, &img_a).unwrap();
    assert!(matches!(ok, CheckOutcome::Approved { .. }));
    let golden_path = appr.baseline_path(&profile, "home");
    let original_bytes = fs::read(&golden_path).unwrap();

    // 3. Matching check passes.
    let mut cmp2 = GoldenStore::new(&baselines, &review, GoldenMode::Compare).with_ci(false);
    assert!(matches!(
        cmp2.check(&profile, "home", 4, 4, &img_a).unwrap(),
        CheckOutcome::Matched { .. }
    ));
    assert!(cmp2.pending().is_empty());

    // 4. Mismatch fails, preserves old baseline, and writes candidate + diff PNGs.
    let err = cmp2.check(&profile, "home", 4, 4, &img_b).unwrap_err();
    match err {
        GoldenError::Mismatch {
            actual_png,
            diff_png,
            ..
        } => {
            assert!(actual_png.exists());
            assert!(diff_png.unwrap().exists());
        }
        other => panic!("expected Mismatch, got {other:?}"),
    }
    assert_eq!(fs::read(&golden_path).unwrap(), original_bytes);
    assert_eq!(cmp2.pending().len(), 1);
    let report = cmp2.format_pending_report();
    assert!(report.contains("Pending golden approvals (1):"));
    assert!(report.contains("diff:"));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn ci_forbids_overwrite_even_in_approve_mode() {
    let root = temp_dir("ci_guard");
    let baselines = root.join("baselines");
    let review = root.join("review");
    let profile = GoldenProfile::new("assets-v1", "software", "rgb565");
    let img = vec![0x00AA_BBCCu32; 2 * 2];

    let mut store = GoldenStore::new(&baselines, &review, GoldenMode::Approve).with_ci(true);
    let err = store.check(&profile, "button", 2, 2, &img).unwrap_err();
    assert!(matches!(err, GoldenError::CiOverwriteForbidden { .. }));
    assert!(!store.baseline_path(&profile, "button").exists());

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn scoped_approval_profile_isolation_and_portable_sharing() {
    let root = temp_dir("isolation");
    let baselines = root.join("baselines");
    let review = root.join("review");

    let sw = GoldenProfile::new("v2", "software", "xrgb8888");
    let fb = GoldenProfile::new("v2", "linux_fb", "xrgb8888");
    let portable = GoldenProfile::portable("v2", "mono1");

    let img_v1 = vec![0x0010_2030u32; 3 * 3];
    let img_v2 = vec![0x0040_5060u32; 3 * 3];

    // Seed both profiles with img_v1.
    let mut seed = GoldenStore::new(&baselines, &review, GoldenMode::Approve).with_ci(false);
    seed.check(&sw, "card", 3, 3, &img_v1).unwrap();
    seed.check(&fb, "card", 3, 3, &img_v1).unwrap();
    seed.check(&portable, "glyph", 3, 3, &img_v1).unwrap();

    let fb_before = fs::read(seed.baseline_path(&fb, "card")).unwrap();

    // Approve ONLY sw/card.
    let sw_id = GoldenStore::item_id(&sw, "card");
    let mut scoped = GoldenStore::new(&baselines, &review, GoldenMode::Approve)
        .with_ci(false)
        .with_approve_filter([sw_id]);
    assert!(matches!(
        scoped.check(&sw, "card", 3, 3, &img_v2).unwrap(),
        CheckOutcome::Approved { .. }
    ));
    // fb/card is not in the allowlist, so it fails and stays untouched.
    assert!(scoped.check(&fb, "card", 3, 3, &img_v2).is_err());
    assert_eq!(fs::read(scoped.baseline_path(&fb, "card")).unwrap(), fb_before);

    // Portable profile uses a backend-independent relative directory.
    assert_eq!(portable.rel_dir(), PathBuf::from("v2/portable/mono1"));

    // Directory move stability: copy baselines to a new location and verify checks pass.
    let moved_baselines = root.join("moved_baselines");
    let moved_review = root.join("moved_review");
    fs::create_dir_all(moved_baselines.join(sw.rel_dir())).unwrap();
    fs::copy(
        scoped.baseline_path(&sw, "card"),
        moved_baselines.join(sw.rel_dir()).join("card.rvg"),
    )
    .unwrap();
    let mut moved =
        GoldenStore::new(&moved_baselines, &moved_review, GoldenMode::Compare).with_ci(false);
    assert!(matches!(
        moved.check(&sw, "card", 3, 3, &img_v2).unwrap(),
        CheckOutcome::Matched { .. }
    ));

    let _ = fs::remove_dir_all(&root);
}

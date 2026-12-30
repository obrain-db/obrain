//! Integration contract for the five cognitive bench receipt destinations.

mod report_receipt;

use std::ffi::OsStr;

#[test]
fn report_destination_contract() {
    // All five historical names and their default are unchanged.
    for name in [
        "feedback-baseline.json",
        "feedback-scaling.json",
        "reward-path-baseline.json",
        "synapse-lock-contention.json",
        "synapse-reinforce-micro.json",
    ] {
        assert_eq!(
            report_receipt::path_in(None, name).unwrap(),
            std::path::Path::new("/tmp").join(name)
        );
    }
    let temp = tempfile::tempdir().unwrap();
    let dir = Some(temp.path().as_os_str());
    let json = serde_json::json!({"plan":"69e59065","step":3,"scenarios":{"test":1}});
    let name = "feedback-baseline.json";
    let p = report_receipt::write_in(dir, name, &json).unwrap();
    assert_eq!(p, temp.path().join(name));
    assert_eq!(
        std::fs::read_to_string(&p).unwrap(),
        serde_json::to_string_pretty(&json).unwrap()
    );
    assert_eq!(
        report_receipt::write_in(dir, name, &json)
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::AlreadyExists
    );
    assert!(report_receipt::path_in(Some(OsStr::new("")), name).is_err());
    assert!(report_receipt::path_in(dir, "../old.json").is_err());
    let absent = temp.path().join("not-created");
    assert!(report_receipt::write_in(Some(absent.as_os_str()), name, &json).is_err());
    // Keep the environment-dependent entry point type checked without
    // changing the process-wide environment or writing a historical file.
    let _: fn(&str, &serde_json::Value) -> std::path::PathBuf = report_receipt::write_report;
}

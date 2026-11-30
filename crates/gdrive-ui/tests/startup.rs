// QML registration links the Rust bridge even in this subprocess-only test.
#[path = "../src/cxxqt_object.rs"]
pub mod cxxqt_object;
#[path = "../src/dbus_client.rs"]
mod dbus_client;
#[path = "../src/local_picker.rs"]
mod local_picker;
#[path = "../src/logs.rs"]
mod logs;

use std::path::Path;
use std::process::Command;

#[test]
fn production_ui_survives_startup_without_actions() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let status = Command::new(root.join("scripts/smoke-ui-startup.py"))
        .args(["--bin", env!("CARGO_BIN_EXE_gdrive-ui"), "--artifacts"])
        .arg(root.join("target/startup-smoke"))
        .status()
        .expect("run startup smoke (requires Python 3 and dbus-daemon)");
    assert!(status.success(), "production UI startup smoke failed");
}

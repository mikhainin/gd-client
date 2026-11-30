//! Builds the `SyncManager` `QObject` C++ bridge and the QML module
//! (`org.gclient.gdrive_ui`) containing `qml/main.qml`, then links the
//! result into a plain Cargo binary (no CMake required) - see
//! `cxx-qt`'s `cargo_without_cmake` example, which this mirrors.

use cxx_qt_build::{CxxQtBuilder, QmlModule};

fn main() {
    #[cfg(feature = "test-support")]
    println!("cargo::rerun-if-changed=src/smoke.h");
    let builder = CxxQtBuilder::new_qml_module(
        QmlModule::new("org.gclient.gdrive_ui")
            .qml_file("qml/main.qml")
            .qml_file("qml/TrayPresentation.qml")
            .qml_file("qml/FolderStatusLabel.qml")
            .qml_file("qml/StatusMessageView.qml")
            .qml_file("qml/CopyableMessage.qml")
            .qml_file("qml/LogsDialog.qml")
            .qml_file("qml/AccessibleButton.qml")
            .qml_file("qml/AccessibleToolButton.qml")
            .qml_file("qml/SyncFolderDelegate.qml")
            .qml_file("qml/SyncFolderSwitch.qml")
            .qml_file("qml/DriveFolderPath.qml")
            .qml_file("qml/DriveFolderSelection.qml")
            .qml_file("qml/DriveFolderDialog.qml")
            .qml_file("qml/AddSyncFolderDialog.qml"),
    )
    .files(["src/cxxqt_object.rs"])
    .file("src/app_icon.rs")
    .file("src/application.rs")
    .qt_module("Widgets")
    .qrc_resources([
        "icons/org.gclient.gdrive-ui.svg",
        "icons/syncing.svg",
        "icons/error.svg",
        "icons/disconnected.svg",
    ]);
    #[cfg(feature = "test-support")]
    let builder = builder.file("src/smoke.rs").qt_module("Quick");
    builder.build();
}

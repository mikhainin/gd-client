//! `gdrive-ui`: Qt6/QML front-end for configuring and monitoring the
//! `gdrived` background service. All synchronisation state lives in
//! `gdrived`; this binary only talks to it over D-Bus (see
//! `dbus_client`/`cxxqt_object::SyncManager`) and renders `qml/main.qml`.

mod app_icon;
mod application;
pub mod cxxqt_object;
mod dbus_client;
mod local_picker;
mod logs;
#[cfg(feature = "test-support")]
mod smoke;

use cxx_qt::casting::Upcast;
use cxx_qt_lib::{QGuiApplication, QQmlApplicationEngine, QQmlEngine, QQuickStyle, QString, QUrl};
use std::pin::Pin;

fn main() {
    if std::env::args().any(|arg| arg == "--test-smoke")
        && (!cfg!(feature = "test-support")
            || std::env::var("GDRIVE_UI_TEST_BUS").as_deref() != Ok("1"))
    {
        eprintln!("--test-smoke requires test-support and an isolated test bus");
        std::process::exit(2);
    }
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    // Fall back to the Fusion style (rather than Controls' "Basic" default)
    // unless the user overrides it (`-style`/`QT_QUICK_CONTROLS_STYLE`):
    // Fusion draws every control from the QML `palette` property, which
    // `qml/main.qml` sets to a dark palette when the desktop portal reports
    // a dark color-scheme preference (`SyncManager.darkMode`); Basic mostly
    // ignores `palette` for its backgrounds, so it wouldn't follow suit.
    // Must happen before any QML importing Qt Quick Controls is loaded.
    QQuickStyle::set_fallback_style(&QString::from("Fusion"));

    let mut app = application::new();
    QGuiApplication::set_desktop_file_name(&QString::from("org.gclient.gdrive-ui"));
    app_icon::configure();
    let mut engine = QQmlApplicationEngine::new();

    if let Some(mut engine) = engine.as_mut() {
        engine.as_mut().load(&QUrl::from(
            "qrc:/qt/qml/org/gclient/gdrive_ui/qml/main.qml",
        ));
        if !application::has_visible_window(&engine) {
            tracing::error!("gdrive-ui failed to create its main window");
            std::process::exit(1);
        }
        tracing::info!("gdrive-ui startup complete");
        #[cfg(feature = "test-support")]
        smoke::observe(engine.as_mut());
    }

    if let Some(engine) = engine.as_mut() {
        let engine: Pin<&mut QQmlEngine> = engine.upcast_pin();
        engine
            .on_quit(|_| {
                tracing::info!("gdrive-ui quitting");
            })
            .release();
    }

    if let Some(app) = app.as_mut() {
        app.exec();
    }
}

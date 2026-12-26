use gtk4::{Application, glib, prelude::*};

mod actions;
mod preferences;
mod session;
#[cfg(test)]
#[path = "sources/tests.rs"]
mod source_tests;
mod sources;
mod ui;

const APP_ID: &str = "com.junkyard.studio.JunkyardStudio";

fn main() -> glib::ExitCode {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    log::info!("Starting Junkyard Studio");

    if let Err(error) = gstreamer::init() {
        log::error!("Could not initialize GStreamer: {error}");
        return glib::ExitCode::FAILURE;
    }
    log::info!("GStreamer initialized");

    let app = Application::builder().application_id(APP_ID).build();
    app.connect_activate(ui::build_ui);
    let exit_code = app.run();
    log::info!("Application exited with {exit_code:?}");
    exit_code
}

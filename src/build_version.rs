use crate::AppWindow;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub fn new_window() -> Result<AppWindow, slint::PlatformError> {
    let ui = AppWindow::new()?;
    ui.set_build_version(VERSION.into());
    Ok(ui)
}

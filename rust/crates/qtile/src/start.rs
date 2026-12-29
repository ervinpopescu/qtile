use std::{error::Error, io, path::Path};

pub fn headless(path: &Path) -> Result<(), Box<dyn Error>> {
    let config = super::config(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let [size] = config.screens.as_slice() else {
        return Err("headless mode requires one configured screen".into());
    };
    qtile_wayland::display::run(*size, io::stdout().lock())
}

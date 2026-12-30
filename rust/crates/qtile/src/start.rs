use qtile_config::Layout;
use qtile_core::Core;
use std::{error::Error, io, path::Path};

pub fn headless(path: &Path) -> Result<(), Box<dyn Error>> {
    let config = super::config(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let [size] = config.screens.as_slice() else {
        return Err("headless mode requires one configured screen".into());
    };
    let groups = config.groups.iter().map(|g| {
        let layouts = config.layouts.iter().map(Layout::build).collect();
        (g.name.clone(), layouts, g.layout_index)
    });
    let core = Core::with_groups(*size, groups).ok_or("invalid groups")?;
    qtile_wayland::display::run(*size, core, io::stdout().lock())
}

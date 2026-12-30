use qtile_config::{KeyBinding, Layout};
use qtile_core::{Core, keys::KeyMatcher};
use std::{error::Error, io, path::Path};

pub fn run(nested: bool, path: &Path) -> Result<(), Box<dyn Error>> {
    let config = super::config(path)?;
    let [size] = config.screens.as_slice() else {
        let mode = if nested { "nested" } else { "headless" };
        return Err(format!("{mode} mode requires one configured screen").into());
    };
    let groups = config.groups.iter().map(|g| {
        let layouts = config.layouts.iter().map(Layout::build).collect();
        (g.name.clone(), layouts, g.layout_index)
    });
    let core = Core::with_groups(*size, groups).ok_or("invalid groups")?;
    let bindings = config
        .keys
        .iter()
        .map(KeyBinding::build)
        .collect::<Result<Vec<_>, _>>()?;
    let keys = KeyMatcher::new(bindings);
    let ready = io::stdout().lock();
    if nested {
        qtile_wayland::nested::run(*size, core, keys, ready)
    } else {
        qtile_wayland::display::run(*size, core, keys, ready)
    }
}

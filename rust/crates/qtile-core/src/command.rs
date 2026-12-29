use crate::{Core, Event};
use serde::Deserialize;

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ToScreen {
    pub screen: Option<u32>,
    pub toggle: bool,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ToGroup {
    pub group_name: Option<String>,
    pub switch_group: bool,
    pub toggle: bool,
}

impl Core {
    pub fn toscreen(&self, name: &str, args: ToScreen) -> Result<Event, &'static str> {
        if args.screen.unwrap_or(0) != 0 {
            return Err("unknown screen");
        }
        Ok(Event::ToScreen(self.target(Some(name), args.toggle)?))
    }

    /// Resolve the focused window of the active group, not a hidden group's focus.
    pub fn togroup(&self, args: ToGroup) -> Result<Event, &'static str> {
        Ok(Event::ToGroup {
            window: self.focus().ok_or("no focused window")?,
            group: self.target(args.group_name.as_deref(), args.toggle)?,
            switch_group: args.switch_group,
        })
    }
}

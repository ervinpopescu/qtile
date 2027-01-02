use crate::layout::Layout;
use crate::{Core, Effect, Event, Group, GroupId, InhibitorId, InhibitorKind, ScreenId, WindowId};
use serde::Deserialize;
use serde_json::json;
pub use serde_json::{Map, Value};
use std::fmt;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObjectKind {
    Core,
    Root,
    Group,
    Layout,
    Window,
    Screen,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArgKind {
    Str,
    OptStr,
    Int,
    OptInt,
    Bool,
    VarArgs,
    VarKwargs,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DefaultValue {
    None,
    Null,
    Bool(bool),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArgSpec {
    pub name: &'static str,
    pub kind: ArgKind,
    pub default: DefaultValue,
    pub annotation: Option<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandSpec {
    pub object: ObjectKind,
    /// Layout class name for `ObjectKind::Layout` (e.g. `"Max"`), or `None` when shared.
    pub layout: Option<&'static str>,
    pub name: &'static str,
    pub args: &'static [ArgSpec],
    pub returns: Option<&'static str>,
    pub allow_when_locked: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LayoutKey {
    Index(usize),
    Name(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetStep {
    Group(Option<String>),
    Layout(Option<LayoutKey>),
    Window(Option<WindowId>),
    Screen(Option<usize>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Core,
    Root,
    Group(Option<String>),
    Layout {
        group: Option<String>,
        layout: Option<LayoutKey>,
    },
    Window(Option<WindowId>),
    Screen(Option<usize>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    CommandError,
    Exception,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandError {
    pub kind: ErrorKind,
    pub message: String,
}

impl CommandError {
    pub fn command(msg: impl Into<String>) -> Self {
        Self {
            kind: ErrorKind::CommandError,
            message: msg.into(),
        }
    }

    pub fn exception(msg: impl Into<String>) -> Self {
        Self {
            kind: ErrorKind::Exception,
            message: msg.into(),
        }
    }
}

impl fmt::Display for CommandError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CommandError {}

#[derive(Debug, PartialEq)]
pub struct CommandOutput {
    pub value: Value,
    pub effects: Vec<Effect>,
}

const fn arg(
    name: &'static str,
    kind: ArgKind,
    default: DefaultValue,
    annotation: Option<&'static str>,
) -> ArgSpec {
    ArgSpec {
        name,
        kind,
        default,
        annotation,
    }
}

const fn cmd(
    object: ObjectKind,
    layout: Option<&'static str>,
    name: &'static str,
    args: &'static [ArgSpec],
    returns: Option<&'static str>,
) -> CommandSpec {
    CommandSpec {
        object,
        layout,
        name,
        args,
        returns,
        allow_when_locked: false,
    }
}

const fn cmd_locked(
    object: ObjectKind,
    layout: Option<&'static str>,
    name: &'static str,
    args: &'static [ArgSpec],
    returns: Option<&'static str>,
) -> CommandSpec {
    CommandSpec {
        allow_when_locked: true,
        ..cmd(object, layout, name, args, returns)
    }
}

use ArgKind::{Bool, Int, OptInt, OptStr, Str, VarArgs, VarKwargs};
use DefaultValue::{Bool as DBool, None as Req, Null};
use ObjectKind::{Core as C, Group as G, Layout as L, Root as R, Screen as S, Window as W};

const ITEMS_ARGS: &[ArgSpec] = &[arg("name", Str, Req, Some("str"))];
const OPT_GROUP: &[ArgSpec] = &[arg("name", OptStr, Null, Some("str | None"))];
const TO_SCREEN_ARGS: &[ArgSpec] = &[arg("n", Int, Req, Some("int"))];
const VT_ARGS: &[ArgSpec] = &[arg("vt", Int, Req, Some("int"))];
const RECONFIGURE_ARGS: &[ArgSpec] = &[
    arg("_", VarArgs, Req, Some("list[Any]")),
    arg("__", VarKwargs, Req, Some("dict[Any, Any]")),
];
const TOSCREEN_ARGS: &[ArgSpec] = &[
    arg("screen", OptInt, Null, None),
    arg("toggle", Bool, DBool(false), None),
];
const TOGROUP_ARGS: &[ArgSpec] = &[
    arg("group_name", OptStr, Null, Some("str | None")),
    arg("switch_group", Bool, DBool(false), Some("bool")),
    arg("toggle", Bool, DBool(false), Some("bool")),
];
const ITEMS_RET: Option<&str> = Some("tuple[bool, list[str | int] | None]");
const CMDS_RET: Option<&str> = Some("list[str]");
const DICT_RET: Option<&str> = Some("dict[str, Any]");

const IDLE_INHIBITORS: &[ArgSpec] = &[arg("active_only", Bool, DBool(false), Some("bool"))];
const COMMANDS: &[CommandSpec] = &[
    cmd_locked(C, None, "flush", &[], Some("None")),
    cmd_locked(C, None, "change_vt", VT_ARGS, Some("bool")),
    cmd_locked(C, None, "session_lock_status", &[], Some("bool")),
    cmd_locked(C, None, "commands", &[], CMDS_RET),
    cmd(C, None, "set_idle_inhibitor", &[], Some("None")),
    cmd(C, None, "remove_idle_inhibitor", &[], Some("None")),
    cmd(C, None, "get_idle_inhibitors", IDLE_INHIBITORS, CMDS_RET),
    cmd(R, None, "status", &[], Some("Literal['OK']")),
    cmd(R, None, "windows", &[], Some("list[dict[str, Any]]")),
    cmd(
        R,
        None,
        "get_groups",
        &[],
        Some("dict[str, dict[str, Any]]"),
    ),
    cmd(R, None, "get_screens", &[], Some("list[dict[str, Any]]")),
    cmd(R, None, "next_layout", OPT_GROUP, Some("None")),
    cmd(R, None, "prev_layout", OPT_GROUP, Some("None")),
    cmd(R, None, "to_screen", TO_SCREEN_ARGS, Some("None")),
    cmd(R, None, "next_screen", &[], Some("None")),
    cmd(R, None, "prev_screen", &[], Some("None")),
    cmd(
        R,
        None,
        "reconfigure_screens",
        RECONFIGURE_ARGS,
        Some("None"),
    ),
    cmd(R, None, "reload_config", &[], Some("None")),
    cmd(R, None, "restart", &[], Some("None")),
    cmd_locked(R, None, "commands", &[], CMDS_RET),
    cmd(R, None, "items", ITEMS_ARGS, ITEMS_RET),
    cmd(G, None, "toscreen", TOSCREEN_ARGS, None),
    cmd(G, None, "info", &[], None),
    cmd_locked(G, None, "commands", &[], CMDS_RET),
    cmd(G, None, "items", ITEMS_ARGS, ITEMS_RET),
    cmd(L, Some("Max"), "up", &[], None),
    cmd(L, Some("Max"), "previous", &[], None),
    cmd(L, Some("Max"), "down", &[], None),
    cmd(L, Some("Max"), "next", &[], None),
    cmd(L, Some("Columns"), "up", &[], None),
    cmd(L, Some("Columns"), "down", &[], None),
    cmd(L, Some("Columns"), "left", &[], None),
    cmd(L, Some("Columns"), "right", &[], None),
    cmd(L, Some("Columns"), "toggle_split", &[], None),
    cmd(L, Some("Columns"), "swap_column_left", &[], None),
    cmd(L, Some("Columns"), "swap_column_right", &[], None),
    cmd(L, None, "info", &[], DICT_RET),
    cmd_locked(L, None, "commands", &[], CMDS_RET),
    cmd(L, None, "items", ITEMS_ARGS, ITEMS_RET),
    cmd(W, None, "togroup", TOGROUP_ARGS, Some("None")),
    cmd(W, None, "info", &[], Some("dict")),
    cmd_locked(W, None, "commands", &[], CMDS_RET),
    cmd(W, None, "items", ITEMS_ARGS, ITEMS_RET),
    cmd(S, None, "info", &[], DICT_RET),
    cmd_locked(S, None, "commands", &[], CMDS_RET),
    cmd(S, None, "items", ITEMS_ARGS, ITEMS_RET),
];

pub fn registry() -> &'static [CommandSpec] {
    COMMANDS
}

/// Shared lock-gate check for IPC and key bindings against the command registry.
pub fn is_allowed_when_locked(object: ObjectKind, name: &str) -> bool {
    find_command(object, name, None).is_some_and(|spec| spec.allow_when_locked)
}

fn layout_names(layout: &Layout) -> (&'static str, &'static str) {
    match layout {
        Layout::Max(_) => ("max", "Max"),
        Layout::Columns(_) => ("columns", "Columns"),
    }
}

fn find_command(
    object: ObjectKind,
    name: &str,
    filter: Option<&[&str]>,
) -> Option<&'static CommandSpec> {
    COMMANDS.iter().find(|s| {
        s.object == object
            && s.name == name
            && match (s.layout, filter) {
                (None, _) | (_, None) => true,
                (Some(owner), Some(allowed)) => {
                    allowed.iter().any(|f| f.eq_ignore_ascii_case(owner))
                }
            }
    })
}

fn command_names(object: ObjectKind, layout_class: Option<&str>) -> Value {
    let mut names: Vec<&str> = COMMANDS
        .iter()
        .filter(|s| {
            s.object == object
                && (s.layout.is_none() || layout_class.is_none() || s.layout == layout_class)
        })
        .map(|s| s.name)
        .collect();
    names.sort_unstable();
    names.dedup();
    json!(names)
}

fn coerce_arg(spec: &ArgSpec, raw: Value, lifted: bool) -> Result<Value, CommandError> {
    // Match libqtile lift_args: only annotated parameters are lifted.
    let lifted = lifted && spec.annotation.is_some();
    let err = |msg: &str| CommandError::exception(format!("expected {msg} for {}", spec.name));
    match (spec.kind, raw) {
        (Str, Value::String(s)) => Ok(Value::String(s)),
        (Str, _) => Err(err("str")),
        (OptStr, Value::Null) => Ok(Value::Null),
        (OptStr, Value::String(s)) => Ok(Value::String(s)),
        (OptStr, Value::Number(n)) if lifted && (n.is_u64() || n.is_i64()) => {
            Ok(Value::String(n.to_string()))
        }
        (OptStr, _) => Err(err("str or null")),
        (Int, Value::Number(n)) if n.is_i64() || n.is_u64() => Ok(Value::Number(n)),
        (Int, Value::String(s)) if lifted => s
            .parse::<i64>()
            .map(|n| Value::Number(n.into()))
            .map_err(|_| err("int")),
        (Int, _) => Err(err("int")),
        (OptInt, Value::Null) => Ok(Value::Null),
        (OptInt, Value::String(s)) if lifted && s.is_empty() => Ok(Value::Null),
        (OptInt, Value::Number(n)) if n.is_i64() || n.is_u64() => Ok(Value::Number(n)),
        (OptInt, Value::String(s)) if lifted => s
            .parse::<i64>()
            .map(|n| Value::Number(n.into()))
            .map_err(|_| err("int")),
        (OptInt, _) => Err(err("int or null")),
        (Bool, Value::Bool(b)) => Ok(Value::Bool(b)),
        (Bool, Value::String(s)) if lifted && s == "True" => Ok(Value::Bool(true)),
        (Bool, Value::String(s)) if lifted && s == "False" => Ok(Value::Bool(false)),
        (Bool, _) => Err(err("bool")),
        (VarArgs | VarKwargs, v) => Ok(v),
    }
}

fn bind_args(
    spec: &CommandSpec,
    args: &[Value],
    kwargs: &Map<String, Value>,
    lifted: bool,
) -> Result<Vec<Value>, CommandError> {
    let has_varargs = spec.args.iter().any(|a| a.kind == VarArgs);
    let has_varkwargs = spec.args.iter().any(|a| a.kind == VarKwargs);
    let fixed: Vec<&ArgSpec> = spec
        .args
        .iter()
        .filter(|a| !matches!(a.kind, VarArgs | VarKwargs))
        .collect();
    if !has_varargs && args.len() > fixed.len() {
        return Err(CommandError::exception(format!(
            "{} takes at most {} positional arguments",
            spec.name,
            fixed.len()
        )));
    }
    let mut slots: Vec<Option<Value>> = vec![None; fixed.len()];
    for (val, slot) in args.iter().zip(&mut slots) {
        *slot = Some(val.clone());
    }
    for (key, val) in kwargs {
        let Some(slot) = fixed
            .iter()
            .position(|a| a.name == key.as_str())
            .and_then(|i| slots.get_mut(i))
        else {
            if has_varkwargs {
                continue;
            }
            return Err(CommandError::exception(format!(
                "unexpected keyword argument: {key}"
            )));
        };
        if slot.is_some() {
            return Err(CommandError::exception(format!(
                "duplicate argument: {key}"
            )));
        }
        *slot = Some(val.clone());
    }
    fixed
        .iter()
        .zip(slots)
        .map(|(a, slot)| match slot {
            Some(raw) => coerce_arg(a, raw, lifted),
            None => match a.default {
                Req => Err(CommandError::exception(format!(
                    "missing required argument: {}",
                    a.name
                ))),
                Null => Ok(Value::Null),
                DBool(b) => Ok(Value::Bool(b)),
            },
        })
        .collect()
}

pub fn to_json_value<T: serde::Serialize>(value: &T) -> Result<Value, String> {
    serde_json::to_value(value).map_err(|e| e.to_string())
}

// shortcut: Phase 1 supports only screen index 0; derive from configured screens in Phase 2.
pub fn is_supported_screen(index: u32) -> bool {
    index == 0
}

pub fn validate_command_call(
    target_kind: ObjectKind,
    name: &str,
    args: &[Value],
    layout_filter: Option<&[&str]>,
) -> Result<(), String> {
    let spec = find_command(target_kind, name, layout_filter)
        .ok_or_else(|| format!("no such command: {name}"))?;
    bind_args(spec, args, &Map::new(), false)
        .map(|_| ())
        .map_err(|e| e.message)
}

fn out(value: Value, effects: Vec<Effect>) -> Result<CommandOutput, CommandError> {
    Ok(CommandOutput { value, effects })
}

type Resolved = (
    ObjectKind,
    Option<GroupId>,
    Option<usize>,
    Option<WindowId>,
    Option<usize>,
);

impl Core {
    pub fn toscreen(&self, name: &str, args: ToScreen) -> Result<Event, &'static str> {
        let screen = match args.screen {
            Some(idx) if self.screen_info_data(idx as usize).is_none() => {
                return Err("unknown screen");
            }
            Some(idx) => Some(ScreenId(idx)),
            None => None,
        };
        let target_screen = screen.unwrap_or_else(|| self.current_screen());
        Ok(Event::ToScreen {
            group: self.target_on(target_screen, Some(name), args.toggle)?,
            screen,
        })
    }

    /// Resolve the focused window of the active group, not a hidden group's focus.
    pub fn togroup(&self, args: ToGroup) -> Result<Event, &'static str> {
        Ok(Event::ToGroup {
            window: self.focus().ok_or("no focused window")?,
            group: self.target(args.group_name.as_deref(), args.toggle)?,
            switch_group: args.switch_group,
        })
    }

    fn inspect_target(&self, target: &Target) -> Result<Resolved, CommandError> {
        Ok(match target {
            Target::Core => (C, None, None, None, None),
            Target::Root => (R, None, None, None, None),
            Target::Group(g) => (
                G,
                Some(self.resolve_group_id(g.as_deref())?),
                None,
                None,
                None,
            ),
            Target::Layout { group, layout } => {
                let g = self.resolve_group_id(group.as_deref())?;
                let i = self.resolve_layout_index(g, layout.as_ref())?;
                (L, Some(g), Some(i), None, None)
            }
            Target::Window(w) => {
                let id = self.resolve_window(*w)?;
                (W, self.window_group(id), None, Some(id), None)
            }
            Target::Screen(s) => {
                let (idx, g) = self.resolve_screen(*s)?;
                (S, Some(g), None, None, Some(idx))
            }
        })
    }

    /// Resolve and validate chained selector steps against current state.
    pub fn resolve_target(&self, steps: &[TargetStep]) -> Result<Target, CommandError> {
        let (mut cur, mut kind, mut gid) = (Target::Root, R, None);
        for step in steps {
            cur = match (kind, gid, step) {
                (R, _, TargetStep::Group(name)) => Target::Group(name.clone()),
                (R, _, TargetStep::Layout(layout)) => Target::Layout {
                    group: None,
                    layout: layout.clone(),
                },
                (R, _, TargetStep::Window(id)) => Target::Window(*id),
                (R, _, TargetStep::Screen(idx)) => Target::Screen(*idx),
                (S, Some(g), TargetStep::Group(name)) => {
                    let active = self.group_name(g)?;
                    if let Some(wanted) = name
                        && wanted != &active
                    {
                        return Err(CommandError::command(format!("unknown group: {wanted}")));
                    }
                    Target::Group(Some(active))
                }
                (W | L, Some(g), TargetStep::Group(None)) => {
                    Target::Group(Some(self.group_name(g)?))
                }
                (G | S | W, Some(g), TargetStep::Layout(layout)) => Target::Layout {
                    group: Some(self.group_name(g)?),
                    layout: layout.clone(),
                },
                (G | S, Some(g), TargetStep::Window(id)) => {
                    Target::Window(Some(self.resolve_window_in_group(g, *id)?))
                }
                (G | W | L, Some(g), TargetStep::Screen(None)) => Target::Screen(Some(
                    self.screen_for_group(g)
                        .ok_or_else(|| CommandError::command("group has no screen"))?,
                )),
                _ => return Err(CommandError::command("invalid selector chain")),
            };
            (kind, gid, ..) = self.inspect_target(&cur)?;
        }
        Ok(cur)
    }

    /// Reject commands disallowed while the session is locked or crashed.
    pub fn check_locked(&self, object: ObjectKind, name: &str) -> Result<(), CommandError> {
        if self.is_locked() && !is_allowed_when_locked(object, name) {
            return Err(CommandError::command(format!(
                "{name} cannot be called when session is locked."
            )));
        }
        Ok(())
    }

    pub fn dispatch(
        &mut self,
        target: &Target,
        name: &str,
        args: &[Value],
        kwargs: &Map<String, Value>,
        lifted: bool,
    ) -> Result<CommandOutput, CommandError> {
        let (kind, gid, layout_idx, wid, screen_idx) = self.inspect_target(target)?;
        let layout_class = match (gid, layout_idx) {
            (Some(g), Some(i)) => self
                .group_by_id(g)
                .and_then(|grp| grp.layouts.get(i))
                .map(|l| layout_names(l).1),
            _ => None,
        };
        let filter = layout_class.map(|c| [c]);
        let spec = find_command(kind, name, filter.as_ref().map(|f| f.as_slice()))
            .ok_or_else(|| CommandError::command(format!("no such command: {name}")))?;
        self.check_locked(kind, name)?;
        let bound = bind_args(spec, args, kwargs, lifted)?;
        match name {
            "commands" => return out(command_names(kind, layout_class), vec![]),
            "items" => {
                return out(
                    self.dispatch_items(
                        kind,
                        gid,
                        bound.first().and_then(Value::as_str).unwrap_or_default(),
                    ),
                    vec![],
                );
            }
            _ => {}
        }
        match (kind, name) {
            (C, "set_idle_inhibitor") => out(
                Value::Null,
                self.handle(Event::AddInhibitor {
                    id: InhibitorId(0),
                    kind: InhibitorKind::Manual,
                }),
            ),
            (C, "remove_idle_inhibitor") => out(
                Value::Null,
                self.handle(Event::RemoveInhibitor(InhibitorId(0))),
            ),
            (C, "get_idle_inhibitors") => {
                let active_only = bound.first().and_then(Value::as_bool).unwrap_or_default();
                let inhibitors = self.idle_state().inhibitors().values().filter_map(|&kind| {
                    let active = kind.is_active(self.lock_state(), |id| {
                        self.window_info_data(id)
                            .is_some_and(|(_, _, visible, _)| visible)
                    });
                    let (window, mode) = match kind {
                        InhibitorKind::Manual => ("no window", "global"),
                        InhibitorKind::Application(id) => {
                            (self.window_info_data(id)?.0, "application")
                        }
                        _ => ("no window", "application"),
                    };
                    let status = if active { "ACTIVE" } else { "inactive" };
                    (active || !active_only).then(|| {
                        Value::String(format!("<window={window} type={mode} status={status}>"))
                    })
                });
                out(Value::Array(inhibitors.collect()), vec![])
            }
            (C, "flush") => out(Value::Null, vec![]),
            (C, "session_lock_status") => out(Value::Bool(self.is_locked()), vec![]),
            (C, "change_vt") => {
                let raw = bound
                    .first()
                    .ok_or_else(|| CommandError::exception("missing required argument: vt"))?;
                let vt = raw
                    .as_u64()
                    .and_then(|v| u32::try_from(v).ok())
                    .filter(|&v| v > 0)
                    .ok_or_else(|| CommandError::command(format!("invalid vt: {raw}")))?;
                out(Value::Bool(true), vec![Effect::ChangeVt(vt)])
            }
            (R, "status") => out(json!("OK"), vec![]),
            (R, "windows") => out(
                Value::Array(
                    self.window_ids()
                        .filter_map(|id| self.window_info(id))
                        .collect(),
                ),
                vec![],
            ),
            (R, "get_groups") => {
                let map = self
                    .group_entries()
                    .map(|(id, g)| (g.name.clone(), self.group_info(id, g)))
                    .collect();
                out(Value::Object(map), vec![])
            }
            (R, "get_screens") => out(
                Value::Array(
                    (0..self.screen_count())
                        .filter_map(|i| self.screen_info(i))
                        .collect(),
                ),
                vec![],
            ),
            (R, "next_layout" | "prev_layout") => {
                let g = self.resolve_group_id(bound.first().and_then(Value::as_str))?;
                out(Value::Null, self.cycle_layout(g, name == "prev_layout"))
            }
            (R, "to_screen") => {
                let raw = bound
                    .first()
                    .ok_or_else(|| CommandError::exception("missing required argument: n"))?;
                let idx = raw
                    .as_u64()
                    .and_then(|v| u32::try_from(v).ok())
                    .ok_or_else(|| CommandError::command(format!("unknown screen: {raw}")))?;
                out(Value::Null, self.handle(Event::FocusScreen(ScreenId(idx))))
            }
            (R, "next_screen" | "prev_screen") => {
                let len = self.screen_count();
                let next = if len == 0 {
                    None
                } else {
                    self.screen_id_at(crate::layout::cycle(
                        self.current_screen_index(),
                        len,
                        name == "prev_screen",
                    ))
                };
                out(
                    Value::Null,
                    next.map_or_else(Vec::new, |id| self.handle(Event::FocusScreen(id))),
                )
            }
            (R, "reconfigure_screens") => out(Value::Null, self.reconfigure_screens()),
            (R, "reload_config") => out(Value::Null, vec![Effect::ReloadConfig]),
            (R, "restart") => Err(CommandError::command(
                "Backend does not support restarting: wayland",
            )),
            (G, "toscreen") => {
                let screen = match bound.first() {
                    Some(Value::Null) | None => None,
                    Some(Value::Number(n)) => Some(
                        n.as_u64()
                            .and_then(|v| u32::try_from(v).ok())
                            .ok_or_else(|| CommandError::command(format!("unknown screen: {n}")))?,
                    ),
                    _ => return Err(CommandError::exception("expected int or null for screen")),
                };
                let toggle = bound.get(1).and_then(Value::as_bool).unwrap_or(false);
                let gname =
                    self.group_name(gid.ok_or_else(|| CommandError::command("unknown group"))?)?;
                let event = self
                    .toscreen(&gname, ToScreen { screen, toggle })
                    .map_err(CommandError::command)?;
                out(Value::Null, self.handle(event))
            }
            (G, "info") => {
                let g = gid.ok_or_else(|| CommandError::command("unknown group"))?;
                let grp = self
                    .group_by_id(g)
                    .ok_or_else(|| CommandError::command("unknown group"))?;
                out(self.group_info(g, grp), vec![])
            }
            (L, "info") => {
                let g = gid
                    .and_then(|id| self.group_by_id(id))
                    .ok_or_else(|| CommandError::command("unknown group"))?;
                let l = layout_idx
                    .and_then(|i| g.layouts.get(i))
                    .ok_or_else(|| CommandError::command("unknown layout"))?;
                let clients: Vec<&str> = l
                    .clients()
                    .into_iter()
                    .filter_map(|id| self.title(id))
                    .collect();
                out(
                    json!({"name": layout_names(l).0, "group": g.name, "clients": clients}),
                    vec![],
                )
            }
            (L, _) => {
                let (Some(g), Some(i)) = (gid, layout_idx) else {
                    return Err(CommandError::command("unknown layout"));
                };
                let event = self
                    .group_by_id(g)
                    .and_then(|grp| grp.layouts.get(i))
                    .and_then(|l| l.command(name))
                    .ok_or_else(|| CommandError::command(format!("no such command: {name}")))?;
                out(Value::Null, self.navigate_layout(g, i, event))
            }
            (W, "togroup") => {
                let wid = wid.ok_or_else(|| CommandError::command("unknown window"))?;
                let toggle = bound.get(2).and_then(Value::as_bool).unwrap_or(false)
                    && self.window_group(wid) == self.active_group_id();
                let target_gid = self
                    .target(bound.first().and_then(Value::as_str), toggle)
                    .map_err(CommandError::command)?;
                let switch_group = bound.get(1).and_then(Value::as_bool).unwrap_or(false);
                out(
                    Value::Null,
                    self.move_to_group(wid, target_gid, switch_group),
                )
            }
            (W, "info") => out(
                wid.and_then(|id| self.window_info(id))
                    .ok_or_else(|| CommandError::command("unknown window"))?,
                vec![],
            ),
            (S, "info") => out(
                screen_idx
                    .and_then(|i| self.screen_info(i))
                    .ok_or_else(|| CommandError::command("unknown screen"))?,
                vec![],
            ),
            _ => Err(CommandError::command(format!("no such command: {name}"))),
        }
    }

    fn dispatch_items(&self, kind: ObjectKind, gid: Option<GroupId>, item: &str) -> Value {
        match (kind, item) {
            (R, "group") => json!([
                true,
                self.groups().map(|g| g.name.as_str()).collect::<Vec<_>>()
            ]),
            (R, "layout") => json!([true, (0..self.layouts().len()).collect::<Vec<_>>()]),
            (R, "window") => json!([true, self.window_ids().map(|w| w.0).collect::<Vec<_>>()]),
            (R, "screen") => json!([true, (0..self.screen_count()).collect::<Vec<_>>()]),
            (S, "group") => gid
                .and_then(|g| self.group_by_id(g))
                .map_or_else(|| json!([false, null]), |g| json!([true, [g.name]])),
            (W | L, "group") if gid.is_some() => json!([true, []]),
            (G | S | W, "layout") => gid.and_then(|g| self.group_by_id(g)).map_or_else(
                || json!([false, null]),
                |g| json!([true, (0..g.layouts.len()).collect::<Vec<_>>()]),
            ),
            (G | S, "window") => gid.and_then(|g| self.group_by_id(g)).map_or_else(
                || json!([false, null]),
                |g| {
                    json!([
                        kind == S || !g.focus_history.is_empty(),
                        g.members.iter().map(|w| w.0).collect::<Vec<_>>()
                    ])
                },
            ),
            (G | W | L, "screen") if gid.is_some_and(|g| self.screen_for_group(g).is_some()) => {
                json!([true, []])
            }
            _ => json!([false, null]),
        }
    }

    fn group_name(&self, gid: GroupId) -> Result<String, CommandError> {
        self.group_by_id(gid)
            .map(|g| g.name.clone())
            .ok_or_else(|| CommandError::command("unknown group"))
    }

    fn resolve_group_id(&self, name: Option<&str>) -> Result<GroupId, CommandError> {
        match name {
            Some(n) => self
                .group_id_by_name(n)
                .ok_or_else(|| CommandError::command(format!("unknown group: {n}"))),
            None => self
                .active_group_id()
                .ok_or_else(|| CommandError::command("no active group")),
        }
    }

    fn resolve_screen(&self, index: Option<usize>) -> Result<(usize, GroupId), CommandError> {
        let idx = index.unwrap_or_else(|| self.current_screen_index());
        Ok((
            idx,
            self.screen_info_data(idx)
                .ok_or_else(|| CommandError::command(format!("unknown screen: {idx}")))?
                .0,
        ))
    }

    fn resolve_window(&self, id: Option<WindowId>) -> Result<WindowId, CommandError> {
        match id {
            Some(wid) if self.window_group(wid).is_some() => Ok(wid),
            Some(wid) => Err(CommandError::command(format!("unknown window: {}", wid.0))),
            None => self
                .focus()
                .ok_or_else(|| CommandError::command("no focused window")),
        }
    }

    fn resolve_window_in_group(
        &self,
        gid: GroupId,
        id: Option<WindowId>,
    ) -> Result<WindowId, CommandError> {
        match id {
            Some(wid) if self.window_group(wid) == Some(gid) => Ok(wid),
            Some(wid) => Err(CommandError::command(format!("unknown window: {}", wid.0))),
            None => self
                .group_by_id(gid)
                .and_then(|g| g.focus_history.last().copied())
                .ok_or_else(|| CommandError::command("no focused window")),
        }
    }

    fn resolve_layout_index(
        &self,
        gid: GroupId,
        key: Option<&LayoutKey>,
    ) -> Result<usize, CommandError> {
        let g = self
            .group_by_id(gid)
            .ok_or_else(|| CommandError::command("unknown group"))?;
        match key {
            None => Ok(g.layout_index),
            Some(LayoutKey::Index(i)) if *i < g.layouts.len() => Ok(*i),
            Some(LayoutKey::Index(i)) => Err(CommandError::command(format!("unknown layout: {i}"))),
            Some(LayoutKey::Name(n)) => g
                .layouts
                .iter()
                .position(|l| layout_names(l).0 == n.as_str())
                .ok_or_else(|| CommandError::command(format!("unknown layout: {n}"))),
        }
    }

    // shortcut: info dicts omit wm_class/shell/float and group focus/history fields, expand in phase 2.
    fn group_info(&self, gid: GroupId, g: &Group) -> Value {
        json!({
            "name": g.name,
            "label": g.name,
            "layout": g.layouts.get(g.layout_index).map(|l| layout_names(l).0),
            "layouts": g.layouts.iter().map(|l| layout_names(l).0).collect::<Vec<_>>(),
            "windows": g.members.iter().filter_map(|&id| self.title(id)).collect::<Vec<_>>(),
            "screen": self.screen_for_group(gid),
        })
    }

    fn window_info(&self, id: WindowId) -> Option<Value> {
        let (name, group, visible, placement) = self.window_info_data(id)?;
        let (x, y, width, height) = placement.map_or((0, 0, 0, 0), |p| {
            (p.x, p.y, p.size.dimensions().0, p.size.dimensions().1)
        });
        Some(
            json!({"id": id.0, "name": name, "group": group, "x": x, "y": y, "width": width, "height": height, "visible": visible}),
        )
    }

    fn screen_info(&self, idx: usize) -> Option<Value> {
        let (gid, rect) = self.screen_info_data(idx)?;
        let (width, height) = rect.size.dimensions();
        Some(
            json!({"index": idx, "group": self.group_by_id(gid)?.name, "x": rect.x, "y": rect.y, "width": width, "height": height}),
        )
    }
}

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::Arc,
};

use qtile_core::command::{self, ObjectKind, Target, Value as JsonValue};
pub use qtile_core::keys::Modifier;
use qtile_core::keys::{KeyAction as RuntimeAction, KeyCombo, Modifiers, canonical_keysym_name};
use serde::Deserialize;
use toml::{Spanned, de::DeValue};

fn parse_modifier(token: &str) -> Result<Modifier, String> {
    match token.to_ascii_lowercase().as_str() {
        "shift" => Ok(Modifier::Shift),
        "lock" => Ok(Modifier::Lock),
        "control" | "ctrl" => Ok(Modifier::Control),
        "mod1" | "alt" => Ok(Modifier::Mod1),
        "mod2" => Ok(Modifier::Mod2),
        "mod3" => Ok(Modifier::Mod3),
        "mod4" | "super" => Ok(Modifier::Mod4),
        "mod5" => Ok(Modifier::Mod5),
        _ => Err(format!("unknown modifier `{token}`")),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum KeyAction {
    Command {
        target: String,
        name: String,
        args: Vec<toml::Value>,
        when_layouts: Vec<String>,
    },
    Spawn {
        argv: Vec<String>,
        when_layouts: Vec<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SourceLocation {
    pub(crate) file: Option<Arc<str>>,
    pub(crate) line: usize,
}

impl SourceLocation {
    pub(crate) fn format(&self, message: &str, fallback: Option<&Path>) -> String {
        match (self.file.as_deref(), fallback) {
            (Some(file), _) => format!("{file}: line {}: {message}", self.line),
            (None, Some(path)) => format!("{}: line {}: {message}", path.display(), self.line),
            (None, None) => format!("line {}: {message}", self.line),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct KeyBinding {
    pub modifiers: Vec<Modifier>,
    pub key: String,
    pub desc: Option<String>,
    pub actions: Vec<KeyAction>,
    pub(crate) source: Option<SourceLocation>,
}

impl KeyBinding {
    /// Prefix `message` with this binding's recorded file and line, or `fallback_path`.
    pub fn format_error(&self, message: &str, fallback_path: Option<&Path>) -> String {
        match (&self.source, fallback_path) {
            (Some(loc), fallback) => loc.format(message, fallback),
            (None, Some(path)) => format!("{}: {message}", path.display()),
            (None, None) => message.to_owned(),
        }
    }

    /// Convert a validated binding into the portable runtime representation.
    pub fn build(&self) -> Result<(KeyCombo, Vec<RuntimeAction>), String> {
        let combo = KeyCombo::new(
            Modifiers::from_modifiers(self.modifiers.iter().copied()),
            self.key.clone(),
        );
        Ok((combo, Self::build_actions(&self.actions)?))
    }

    pub(crate) fn build_actions(actions: &[KeyAction]) -> Result<Vec<RuntimeAction>, String> {
        actions
            .iter()
            .map(|action| match action {
                KeyAction::Command {
                    target,
                    name,
                    args,
                    when_layouts,
                } => Ok(RuntimeAction::Command {
                    target: parse_target(target, &format!("{target}.{name}"))?,
                    name: name.clone(),
                    args: to_json_args(args)?,
                    when_layouts: when_layouts.clone(),
                }),
                KeyAction::Spawn { argv, when_layouts } => Ok(RuntimeAction::Spawn {
                    argv: argv.clone(),
                    when_layouts: when_layouts.clone(),
                }),
            })
            .collect()
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct KeyInput {
    bind: Spanned<String>,
    desc: Option<Spanned<String>>,
    run: Spanned<Vec<Spanned<ActionInput>>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ActionInput {
    cmd: Option<Spanned<String>>,
    spawn: Option<Spanned<Vec<Spanned<String>>>>,
    args: Option<Spanned<Vec<Spanned<toml::Value>>>>,
    when: Option<Spanned<WhenInput>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WhenInput {
    layout: Option<Spanned<Vec<Spanned<String>>>>,
}

pub(crate) fn check_action_shapes(
    entries: &[Spanned<DeValue<'_>>],
    prefix: &str,
    at: &impl Fn(usize, &str) -> String,
) -> Result<(), String> {
    for action in entries {
        let Some(fields) = action.get_ref().as_table() else {
            return Err(at(
                action.span().start,
                &format!("expected a {prefix} table"),
            ));
        };
        if let Some(when) = fields.get("when")
            && !when.get_ref().is_table()
        {
            return Err(at(
                when.span().start,
                &format!("{prefix}.when must be a table"),
            ));
        }
    }
    Ok(())
}

pub(crate) fn check_key_shapes(
    entries: &[Spanned<DeValue<'_>>],
    at: impl Fn(usize, &str) -> String,
) -> Result<(), String> {
    for entry in entries {
        let Some(table) = entry.get_ref().as_table() else {
            return Err(at(entry.span().start, "expected a key table"));
        };
        if let Some(run) = table.get("run").and_then(|v| v.get_ref().as_array()) {
            check_action_shapes(run, "key.run", &at)?;
        }
    }
    Ok(())
}

fn push_bounded(out: &mut String, s: &str, budget: &mut usize) -> Result<(), String> {
    *budget = budget
        .checked_sub(s.len())
        .ok_or("expanded config size exceeds limit")?;
    out.push_str(s);
    Ok(())
}

pub(crate) fn expand_vars(
    vars: &BTreeMap<String, String>,
    raw: &str,
    budget: &mut usize,
) -> Result<String, String> {
    let mut out = String::with_capacity(raw.len().min(*budget));
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let Some(rel) = raw.get(i..).and_then(|s| s.find('$')) else {
            if let Some(tail) = raw.get(i..) {
                push_bounded(&mut out, tail, budget)?;
            }
            break;
        };
        let pos = i + rel;
        if let Some(prefix) = raw.get(i..pos) {
            push_bounded(&mut out, prefix, budget)?;
        }
        let name_start = pos + 1;
        let first = bytes.get(name_start).copied();
        if first == Some(b'$') {
            push_bounded(&mut out, "$", budget)?;
            i = name_start + 1;
            continue;
        }
        if !first.is_some_and(|b| b.is_ascii_alphabetic() || b == b'_') {
            return Err("empty or invalid variable reference".into());
        }
        let mut end = name_start + 1;
        while bytes
            .get(end)
            .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
        {
            end += 1;
        }
        let name = raw
            .get(name_start..end)
            .ok_or("invalid variable reference")?;
        let value = vars
            .get(name)
            .ok_or_else(|| format!("unknown variable `${name}`"))?;
        push_bounded(&mut out, value, budget)?;
        i = end;
    }
    Ok(out)
}

fn expand_value(
    vars: &BTreeMap<String, String>,
    value: toml::Value,
    budget: &mut usize,
) -> Result<toml::Value, String> {
    match value {
        toml::Value::String(s) => Ok(toml::Value::String(expand_vars(vars, &s, budget)?)),
        toml::Value::Array(items) => Ok(toml::Value::Array(
            items
                .into_iter()
                .map(|v| expand_value(vars, v, budget))
                .collect::<Result<Vec<_>, _>>()?,
        )),
        toml::Value::Table(map) => Ok(toml::Value::Table(
            map.into_iter()
                .map(|(k, v)| Ok((k, expand_value(vars, v, budget)?)))
                .collect::<Result<_, String>>()?,
        )),
        other => Ok(other),
    }
}

// shortcut: focused portable XKB keysym subset (ASCII alnum, named punctuation,
// F1-F35, nav/mod/KP, common XF86); expand to full XKB keysym table in Phase 2.
fn is_valid_keysym(key: &str) -> bool {
    if matches!(key.as_bytes(), [b] if b.is_ascii_alphanumeric()) {
        return true;
    }
    if matches!(
        key.as_bytes(),
        [b'F', b'1'..=b'9'] | [b'F', b'1'..=b'2', b'0'..=b'9'] | [b'F', b'3', b'0'..=b'5']
    ) {
        return true;
    }
    matches!(
        key,
        // Named ASCII punctuation
        "space"
            | "exclam"
            | "quotedbl"
            | "numbersign"
            | "dollar"
            | "percent"
            | "ampersand"
            | "apostrophe"
            | "quoteright"
            | "parenleft"
            | "parenright"
            | "asterisk"
            | "plus"
            | "comma"
            | "minus"
            | "period"
            | "slash"
            | "colon"
            | "semicolon"
            | "less"
            | "equal"
            | "greater"
            | "question"
            | "at"
            | "bracketleft"
            | "backslash"
            | "bracketright"
            | "asciicircum"
            | "underscore"
            | "grave"
            | "quoteleft"
            | "braceleft"
            | "bar"
            | "braceright"
            | "asciitilde"
            // Navigation, editing, lock, and modifier keysyms
            | "BackSpace"
            | "Tab"
            | "ISO_Left_Tab"
            | "Linefeed"
            | "Clear"
            | "Return"
            | "Pause"
            | "Scroll_Lock"
            | "Sys_Req"
            | "Escape"
            | "Delete"
            | "Multi_key"
            | "Home"
            | "Left"
            | "Up"
            | "Right"
            | "Down"
            | "Prior"
            | "Page_Up"
            | "Next"
            | "Page_Down"
            | "End"
            | "Begin"
            | "Select"
            | "Print"
            | "Execute"
            | "Insert"
            | "Menu"
            | "Break"
            | "Mode_switch"
            | "Num_Lock"
            | "Caps_Lock"
            | "Shift_L"
            | "Shift_R"
            | "Control_L"
            | "Control_R"
            | "Meta_L"
            | "Meta_R"
            | "Alt_L"
            | "Alt_R"
            | "Super_L"
            | "Super_R"
            | "Hyper_L"
            | "Hyper_R"
            // Keypad keysyms
            | "KP_Space"
            | "KP_Tab"
            | "KP_Enter"
            | "KP_F1"
            | "KP_F2"
            | "KP_F3"
            | "KP_F4"
            | "KP_Home"
            | "KP_Left"
            | "KP_Up"
            | "KP_Right"
            | "KP_Down"
            | "KP_Prior"
            | "KP_Page_Up"
            | "KP_Next"
            | "KP_Page_Down"
            | "KP_End"
            | "KP_Begin"
            | "KP_Insert"
            | "KP_Delete"
            | "KP_Equal"
            | "KP_Multiply"
            | "KP_Add"
            | "KP_Separator"
            | "KP_Subtract"
            | "KP_Decimal"
            | "KP_Divide"
            | "KP_0"
            | "KP_1"
            | "KP_2"
            | "KP_3"
            | "KP_4"
            | "KP_5"
            | "KP_6"
            | "KP_7"
            | "KP_8"
            | "KP_9"
            | "KP_BackTab"
            | "hpKP_BackTab"
            // Common XF86 media, laptop, and system keysyms
            | "XF86MonBrightnessUp"
            | "XF86MonBrightnessDown"
            | "XF86KbdBrightnessUp"
            | "XF86KbdBrightnessDown"
            | "XF86MonBrightnessCycle"
            | "XF86AudioLowerVolume"
            | "XF86AudioMute"
            | "XF86AudioRaiseVolume"
            | "XF86AudioPlay"
            | "XF86AudioStop"
            | "XF86AudioPrev"
            | "XF86AudioNext"
            | "XF86HomePage"
            | "XF86Mail"
            | "XF86Search"
            | "XF86AudioRecord"
            | "XF86Calculator"
            | "XF86Back"
            | "XF86Forward"
            | "XF86Refresh"
            | "XF86PowerOff"
            | "XF86Eject"
            | "XF86ScreenSaver"
            | "XF86Sleep"
            | "XF86AudioPause"
            | "XF86AudioMedia"
            | "XF86OpenURL"
            | "XF86AudioRewind"
            | "XF86BackForward"
            | "XF86Close"
            | "XF86Copy"
            | "XF86Cut"
            | "XF86Display"
            | "XF86Explorer"
            | "XF86New"
            | "XF86News"
            | "XF86Open"
            | "XF86Paste"
            | "XF86Save"
            | "XF86Tools"
            | "XF86MailForward"
            | "XF86Battery"
            | "XF86Bluetooth"
            | "XF86WLAN"
            | "XF86AudioForward"
            | "XF86AudioRepeat"
            | "XF86AudioRandomPlay"
            | "XF86AudioCycleTrack"
            | "XF86FrameBack"
            | "XF86FrameForward"
            | "XF86Suspend"
            | "XF86Hibernate"
            | "XF86TouchpadToggle"
            | "XF86TouchpadOn"
            | "XF86TouchpadOff"
            | "XF86AudioMicMute"
            | "XF86AudioPreset"
            | "XF86DisplayOff"
            | "XF86Audio"
            | "XF86DisplayToggle"
            | "XF86AudioDesc"
    )
}

fn parse_bind(raw: &str) -> Result<(Vec<Modifier>, String), String> {
    let mut parts: Vec<&str> = raw.split('+').collect();
    let key = parts.pop().unwrap_or("");
    if key.is_empty() || key.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(format!("invalid key name `{key}`"));
    }
    if !is_valid_keysym(key) {
        return Err(format!("unknown key name `{key}`"));
    }
    let mut seen = BTreeSet::new();
    let mut mods = Vec::with_capacity(parts.len());
    for tok in parts {
        if tok.is_empty() {
            return Err("empty modifier in key.bind".into());
        }
        let m = parse_modifier(tok)?;
        if !seen.insert(m) {
            return Err(format!("duplicate modifier `{tok}`"));
        }
        mods.push(m);
    }
    mods.sort();
    Ok((mods, canonical_keysym_name(key).to_owned()))
}

pub(crate) fn to_json_args(args: &[toml::Value]) -> Result<Vec<JsonValue>, String> {
    args.iter()
        .map(|val| match val {
            toml::Value::Float(f) if !f.is_finite() => {
                Err("non-finite float in command args".into())
            }
            other => command::to_json_value(other),
        })
        .collect()
}

fn parse_target(target: &str, raw: &str) -> Result<Target, String> {
    match target {
        "core" => Ok(Target::Core),
        "root" => Ok(Target::Root),
        "layout" => Ok(Target::Layout {
            group: None,
            layout: None,
        }),
        "window" => Ok(Target::Window(None)),
        "group" => Ok(Target::Group(None)),
        "screen" => Ok(Target::Screen(None)),
        _ if target.starts_with("group[") && target.ends_with(']') => {
            let group = target
                .strip_prefix("group[")
                .and_then(|s| s.strip_suffix(']'))
                .filter(|g| !g.is_empty())
                .ok_or_else(|| format!("invalid group selector in `{raw}`"))?;
            Ok(Target::Group(Some(group.to_owned())))
        }
        _ => Err(format!("unknown command `{raw}`")),
    }
}

fn validate_command(
    raw: &str,
    args: &[toml::Value],
    when_layouts: &[String],
    configured_layouts: &[&str],
    groups: &BTreeSet<String>,
) -> Result<(String, String), String> {
    let (target, name) = raw
        .rsplit_once('.')
        .filter(|(t, n)| !t.is_empty() && !n.is_empty())
        .ok_or_else(|| format!("command `{raw}` must be <target>.<name>"))?;
    let kind = match parse_target(target, raw)? {
        Target::Core => ObjectKind::Core,
        Target::Root => ObjectKind::Root,
        Target::Layout { .. } => ObjectKind::Layout,
        Target::Window(_) => ObjectKind::Window,
        Target::Group(Some(group)) => {
            if !groups.contains(&group) {
                return Err(format!("unknown group `{group}`"));
            }
            ObjectKind::Group
        }
        Target::Group(None) => ObjectKind::Group,
        Target::Screen(_) => ObjectKind::Screen,
    };
    let json_args = to_json_args(args)?;
    if kind == ObjectKind::Layout {
        if when_layouts.is_empty() {
            command::validate_command_call(kind, name, &json_args, Some(configured_layouts))?;
        } else {
            for layout in when_layouts {
                command::validate_command_call(kind, name, &json_args, Some(&[layout.as_str()]))?;
            }
        }
    } else {
        command::validate_command_call(kind, name, &json_args, None)?;
    }
    let checks_group_arg = (kind == ObjectKind::Window && name == "togroup")
        || (kind == ObjectKind::Root && matches!(name, "next_layout" | "prev_layout"));
    if checks_group_arg
        && let Some(toml::Value::String(g)) = args.first()
        && !groups.contains(g)
    {
        return Err(format!("unknown group `{g}`"));
    }
    if kind == ObjectKind::Group
        && name == "toscreen"
        && let Some(toml::Value::Integer(n)) = args.first()
    {
        match u32::try_from(*n) {
            Ok(i) if command::is_supported_screen(i) => {}
            Ok(_) => return Err(format!("unsupported screen index `{n}`")),
            Err(_) => return Err(format!("invalid screen index `{n}`")),
        }
    }
    Ok((target.to_owned(), name.to_owned()))
}

pub(crate) fn build_actions(
    raw_actions: Vec<Spanned<ActionInput>>,
    vars: &BTreeMap<String, String>,
    configured_layouts: &[&str],
    groups: &BTreeSet<String>,
    budget: &mut usize,
    prefix: &str,
    at: &impl Fn(usize, &str) -> String,
) -> Result<Vec<KeyAction>, String> {
    let mut actions = Vec::with_capacity(raw_actions.len());
    for entry in raw_actions {
        let entry_offset = entry.span().start;
        let action = entry.into_inner();
        let when_layouts = match action.when {
            None => Vec::new(),
            Some(w) => {
                let w_offset = w.span().start;
                let Some(list) = w.into_inner().layout else {
                    return Err(at(w_offset, &format!("{prefix}.when requires layout")));
                };
                let l_offset = list.span().start;
                let items = list.into_inner();
                if items.is_empty() {
                    return Err(at(
                        l_offset,
                        &format!("{prefix}.when.layout cannot be empty"),
                    ));
                }
                let mut layouts = Vec::with_capacity(items.len());
                for item in items {
                    let expanded = expand_vars(vars, item.get_ref(), budget)
                        .map_err(|e| at(item.span().start, &e))?;
                    if !matches!(expanded.as_str(), "max" | "columns") {
                        return Err(at(
                            item.span().start,
                            &format!("unknown layout `{expanded}` in when.layout"),
                        ));
                    }
                    layouts.push(expanded);
                }
                layouts
            }
        };
        match (action.cmd, action.spawn, action.args) {
            (Some(cmd), None, raw_args) => {
                let cmd_offset = cmd.span().start;
                let cmd_str =
                    expand_vars(vars, cmd.get_ref(), budget).map_err(|e| at(cmd_offset, &e))?;
                let mut args = Vec::new();
                if let Some(list) = raw_args {
                    for val in list.into_inner() {
                        let v_offset = val.span().start;
                        args.push(
                            expand_value(vars, val.into_inner(), budget)
                                .map_err(|e| at(v_offset, &e))?,
                        );
                    }
                }
                let (target, name) =
                    validate_command(&cmd_str, &args, &when_layouts, configured_layouts, groups)
                        .map_err(|e| at(cmd_offset, &e))?;
                actions.push(KeyAction::Command {
                    target,
                    name,
                    args,
                    when_layouts,
                });
            }
            (None, Some(spawn), None) => {
                let s_offset = spawn.span().start;
                let items = spawn.into_inner();
                if items.is_empty() {
                    return Err(at(s_offset, &format!("{prefix}.spawn cannot be empty")));
                }
                let mut argv = Vec::with_capacity(items.len());
                for item in items {
                    let i_offset = item.span().start;
                    let expanded =
                        expand_vars(vars, item.get_ref(), budget).map_err(|e| at(i_offset, &e))?;
                    if expanded.contains('\0') {
                        return Err(at(
                            i_offset,
                            &format!("{prefix}.spawn cannot contain NUL bytes"),
                        ));
                    }
                    argv.push(expanded);
                }
                if argv.first().is_none_or(|exe| exe.trim().is_empty()) {
                    return Err(at(
                        s_offset,
                        &format!("{prefix}.spawn executable cannot be empty"),
                    ));
                }
                actions.push(KeyAction::Spawn { argv, when_layouts });
            }
            (Some(_), Some(_), _) => {
                return Err(at(
                    entry_offset,
                    &format!("{prefix} cannot set both cmd and spawn"),
                ));
            }
            (None, None, _) => {
                return Err(at(
                    entry_offset,
                    &format!("{prefix} requires either cmd or spawn"),
                ));
            }
            (None, Some(_), Some(args)) => {
                return Err(at(
                    args.span().start,
                    &format!("{prefix}.args is only valid with cmd"),
                ));
            }
        }
    }
    Ok(actions)
}

pub(crate) fn build_key(
    input: KeyInput,
    vars: &BTreeMap<String, String>,
    configured_layouts: &[&str],
    groups: &BTreeSet<String>,
    seen_binds: &mut BTreeSet<(Vec<Modifier>, String)>,
    budget: &mut usize,
    loc: impl Fn(usize) -> SourceLocation,
) -> Result<KeyBinding, String> {
    let at = |offset, msg: &str| loc(offset).format(msg, None);
    let bind_offset = input.bind.span().start;
    let bind_str =
        expand_vars(vars, input.bind.get_ref(), budget).map_err(|e| at(bind_offset, &e))?;
    let (modifiers, key) = parse_bind(&bind_str).map_err(|e| at(bind_offset, &e))?;
    if !seen_binds.insert((modifiers.clone(), key.clone())) {
        return Err(at(
            bind_offset,
            &format!("duplicate key binding `{bind_str}`"),
        ));
    }
    let desc = match input.desc {
        Some(d) => {
            Some(expand_vars(vars, d.get_ref(), budget).map_err(|e| at(d.span().start, &e))?)
        }
        None => None,
    };
    let run_offset = input.run.span().start;
    let raw_actions = input.run.into_inner();
    if raw_actions.is_empty() {
        return Err(at(run_offset, "key.run cannot be empty"));
    }
    let actions = build_actions(
        raw_actions,
        vars,
        configured_layouts,
        groups,
        budget,
        "key.run",
        &at,
    )?;
    Ok(KeyBinding {
        modifiers,
        key,
        desc,
        actions,
        source: Some(loc(bind_offset)),
    })
}

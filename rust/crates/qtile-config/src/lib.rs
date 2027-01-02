#![forbid(unsafe_code)]

mod gestures;
mod input;
mod keys;
mod session;
pub use gestures::{GestureBinding, GestureKind};
pub use input::{
    AccelProfile, ClickMethod, InputConfig, ScrollButton, ScrollButtonName, ScrollMethod,
    TapButtonMap, match_rule,
};
pub use keys::{KeyAction, KeyBinding, Modifier};
pub use session::{
    GeneralConfig, IdleTimerConfig, ReloadDiff, ScreenConfig, Transform, WaylandConfig,
};

use gestures::{DragInput, GestureInput, PointerGestureInput};
use keys::{KeyInput, SourceLocation};
use qtile_core::OutputSize;
use serde::{Deserialize, Serialize};
use session::{IdleTimerInput, ScreenInput};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fs,
    io::Read,
    num::NonZeroU32,
    path::{Component, Path, PathBuf},
    sync::Arc,
};
use toml::{
    Spanned,
    de::{DeTable, DeValue, Deserializer},
};

const MAX_BYTES: usize = 1 << 20;
const MAX_INCLUDE_DEPTH: usize = 8;
const MAX_INCLUDE_FILES: usize = 64;
/// Upper bound on `groups.len() * layouts.len()` to prevent quadratic allocation.
pub const MAX_LAYOUT_INSTANCES: usize = 65_536;
const FUTURE_FIELDS: [&str; 4] = ["chord", "rule", "on", "widget"];

#[derive(Debug)]
pub struct Config {
    pub general: GeneralConfig,
    pub wayland: WaylandConfig,
    pub inputs: BTreeMap<String, InputConfig>,
    pub groups: Vec<Group>,
    pub layouts: Vec<Layout>,
    pub screens: Vec<OutputSize>,
    pub screen_configs: Vec<ScreenConfig>,
    pub keys: Vec<KeyBinding>,
    pub gestures: Vec<GestureBinding>,
    pub idle_timers: Vec<IdleTimerConfig>,
}

impl Config {
    /// Minimal valid built-in config so startup continues when the file fails to load.
    pub fn safe_default(fallback_screen: OutputSize) -> Self {
        let groups = ["a", "b"]
            .into_iter()
            .map(|name| Group {
                name: name.into(),
                layout_index: 0,
                screen_affinity: None,
            })
            .collect();
        let layouts = vec![
            Layout::Max(Max::default()),
            Layout::Columns(Columns::default()),
        ];
        // shortcut: minimal fallback with only Ctrl+Alt+r reload, align with default_config.py in phase 2.
        let keys = vec![KeyBinding {
            modifiers: vec![Modifier::Control, Modifier::Mod1],
            key: "r".into(),
            desc: Some("Reload config".into()),
            actions: vec![KeyAction::Command {
                target: "root".into(),
                name: "reload_config".into(),
                args: Vec::new(),
                when_layouts: Vec::new(),
            }],
            source: None,
        }];
        let (width, height) = fallback_screen.dimensions();
        Self {
            general: GeneralConfig::default(),
            wayland: WaylandConfig::default(),
            inputs: BTreeMap::new(),
            groups,
            layouts,
            screens: vec![fallback_screen],
            screen_configs: vec![ScreenConfig {
                output: None,
                x: None,
                y: None,
                width: Some(width),
                height: Some(height),
                mode: None,
                scale: None,
                transform: None,
            }],
            keys,
            gestures: Vec::new(),
            idle_timers: Vec::new(),
        }
    }

    /// Return the most specific input rule for `identifier` (`vendor:product:name`),
    /// falling back to `type_key` (`type:<kind>`) and then `*`.
    pub fn input_for(&self, identifier: &str, type_key: &str) -> Option<&InputConfig> {
        input::match_rule(&self.inputs, identifier, type_key)
    }

    /// Report config changes that require a session restart on reload.
    pub fn reload_diff(&self, next: &Self) -> ReloadDiff {
        ReloadDiff {
            xwayland_changed: self.wayland.xwayland != next.wayland.xwayland,
        }
    }

    /// Validate portable session rules shared by `check`, `start`, and `reload`.
    ///
    /// [`parse`] and [`parse_file`] already check the portable keysym subset and
    /// normalize its aliases without Smithay or `libxkbcommon`. Linux Wayland
    /// builds also verify keysyms against `libxkbcommon` in `qtile-wayland`.
    pub fn validate_session(&self) -> Result<OutputSize, String> {
        let Some(&screen) = self.screens.first() else {
            return Err("expected at least one configured screen".into());
        };
        if self.screens.len() != self.screen_configs.len() {
            return Err("every configured screen must set both width and height".into());
        }
        if self.layouts.is_empty() {
            return Err("missing or empty layout".into());
        }
        if self.groups.is_empty() {
            return Err("missing or empty group".into());
        }
        if self.groups.len().saturating_mul(self.layouts.len()) > MAX_LAYOUT_INSTANCES {
            return Err(format!(
                "total group layout instances exceed {MAX_LAYOUT_INSTANCES}"
            ));
        }
        let mut names = BTreeSet::new();
        for g in &self.groups {
            let trimmed = g.name.trim();
            if trimmed.is_empty() || !names.insert(trimmed) {
                return Err("empty or duplicate group.name".into());
            }
            if self.layouts.get(g.layout_index).is_none() {
                return Err(format!("group `{}` layout_index out of range", g.name));
            }
        }
        Ok(screen)
    }
}

/// Load a config file, falling back to `Config::safe_default` with the parse diagnostic.
pub fn load_or_default(path: &Path, fallback_screen: OutputSize) -> (Config, Option<String>) {
    match parse_file(path) {
        Ok(cfg) => (cfg, None),
        Err(err) => (Config::safe_default(fallback_screen), Some(err)),
    }
}

#[derive(Debug)]
pub struct Group {
    pub name: String,
    pub layout_index: usize,
    pub screen_affinity: Option<usize>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Layout {
    Max(Max),
    Columns(Columns),
}

impl Layout {
    pub fn build(&self) -> qtile_core::layout::Layout {
        use qtile_core::layout::Layout as Runtime;
        match self {
            Self::Max(m) => Runtime::max(m.only_focused, m.border_width, m.margin.sides()),
            Self::Columns(c) => {
                let single = if c.border_on_single {
                    c.single_border_width.unwrap_or(c.border_width)
                } else {
                    0
                };
                Runtime::columns(
                    c.num_columns,
                    c.border_width,
                    single,
                    c.margin.sides(),
                    c.margin_on_single.unwrap_or(c.margin).sides(),
                )
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Deserialize, Serialize)]
#[serde(
    untagged,
    expecting = "a nonnegative margin or four nonnegative margins [N, E, S, W]"
)]
pub enum Margin {
    All(u32),
    Sides([u32; 4]),
}

impl Margin {
    fn sides(self) -> [u32; 4] {
        match self {
            Self::All(n) => [n; 4],
            Self::Sides(sides) => sides,
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Max {
    pub margin: Margin,
    pub border_width: u32,
    pub only_focused: bool,
}

impl Default for Max {
    fn default() -> Self {
        Self {
            margin: Margin::All(0),
            border_width: 0,
            only_focused: true,
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Columns {
    pub margin: Margin,
    pub margin_on_single: Option<Margin>,
    pub border_width: u32,
    pub num_columns: NonZeroU32,
    pub border_on_single: bool,
    pub single_border_width: Option<u32>,
}

impl Default for Columns {
    fn default() -> Self {
        Self {
            margin: Margin::All(0),
            margin_on_single: None,
            border_width: 2,
            border_on_single: false,
            single_border_width: None,
            num_columns: const { NonZeroU32::new(2).unwrap() },
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GroupInput {
    name: Spanned<String>,
    layout_index: Option<Spanned<usize>>,
    screen_affinity: Option<Spanned<usize>>,
}

struct Source {
    label: Option<Arc<str>>,
    text: String,
    newlines: Vec<usize>,
}

impl Source {
    fn new(label: Option<Arc<str>>, text: String) -> Self {
        let newlines = text
            .bytes()
            .enumerate()
            .filter_map(|(i, b)| (b == b'\n').then_some(i))
            .collect();
        Self {
            label,
            text,
            newlines,
        }
    }

    fn location(&self, offset: usize) -> SourceLocation {
        SourceLocation {
            file: self.label.clone(),
            line: 1 + self.newlines.partition_point(|&i| i < offset),
        }
    }
}

fn format_at(label: Option<&str>, text: &str, offset: usize, message: &str) -> String {
    let line = 1 + text.bytes().take(offset).filter(|&b| b == b'\n').count();
    match label {
        Some(path) => format!("{path}: line {line}: {message}"),
        None => format!("line {line}: {message}"),
    }
}

fn format_toml_err(label: Option<&str>, text: &str, mut err: toml::de::Error) -> String {
    err.set_input(Some(text));
    match label {
        Some(path) => format!("{path}: {err}"),
        None => err.to_string(),
    }
}

fn is_valid_var_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .enumerate()
            .all(|(i, b)| b.is_ascii_alphabetic() || b == b'_' || (i > 0 && b.is_ascii_digit()))
}

pub fn default_config_path(
    xdg_config_home: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Option<PathBuf> {
    if let Some(dir) = xdg_config_home.filter(|v| !v.is_empty() && Path::new(v).is_absolute()) {
        return Some(PathBuf::from(dir).join("qtile").join("config.toml"));
    }
    let home = home.filter(|v| !v.is_empty() && Path::new(v).is_absolute())?;
    Some(
        PathBuf::from(home)
            .join(".config")
            .join("qtile")
            .join("config.toml"),
    )
}

fn resolve_relative_include(rel_dir: &Path, raw: &str) -> Result<PathBuf, &'static str> {
    let p = Path::new(raw);
    if p.is_absolute() {
        return Err("include path must be relative");
    }
    let mut out = PathBuf::new();
    for comp in rel_dir.components().chain(p.components()) {
        match comp {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    return Err("include path escapes config directory");
                }
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err("include path must be relative");
            }
        }
    }
    if out.as_os_str().is_empty() {
        return Err("include path cannot be empty");
    }
    Ok(out)
}

// Reject absolute paths and lexical `..` escapes; allow per-file symlinks (e.g. Nix store links).
fn load_files(
    path: &Path,
    root_dir: &Path,
    rel_dir: &Path,
    depth: usize,
    remaining: &mut usize,
    stack: &mut Vec<PathBuf>,
    out: &mut Vec<Source>,
) -> Result<(), String> {
    let label = path.display().to_string();
    if depth > MAX_INCLUDE_DEPTH {
        return Err(format!(
            "{label}: include depth exceeds {MAX_INCLUDE_DEPTH}"
        ));
    }
    let canonical = fs::canonicalize(path).map_err(|e| format!("{label}: {e}"))?;
    if stack.contains(&canonical) {
        return Err(format!("{label}: include cycle detected"));
    }
    if out.len() + stack.len() >= MAX_INCLUDE_FILES {
        return Err(format!(
            "{label}: total config files exceed {MAX_INCLUDE_FILES}"
        ));
    }
    if !fs::metadata(&canonical)
        .map_err(|e| format!("{label}: {e}"))?
        .is_file()
    {
        return Err(format!("{label}: include path is not a regular file"));
    }
    let file = fs::File::open(&canonical).map_err(|e| format!("{label}: {e}"))?;
    if !file
        .metadata()
        .map_err(|e| format!("{label}: {e}"))?
        .is_file()
    {
        return Err(format!("{label}: include path is not a regular file"));
    }
    let mut bytes = Vec::new();
    let limit = (*remaining).saturating_add(1) as u64;
    file.take(limit)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("{label}: {e}"))?;
    if bytes.len() > *remaining {
        return Err(format!(
            "{label}: total config size exceeds {MAX_BYTES} bytes"
        ));
    }
    *remaining -= bytes.len();
    let text = String::from_utf8(bytes).map_err(|_| format!("{label}: invalid UTF-8"))?;
    let mut table = DeTable::parse(&text).map_err(|e| format_toml_err(Some(&label), &text, e))?;
    let includes = if let Some(val) = table.get_mut().remove("include") {
        let start = val.span().start;
        let DeValue::Array(entries) = val.into_inner() else {
            return Err(format_at(
                Some(&label),
                &text,
                start,
                "include must be an array of paths",
            ));
        };
        let mut list = Vec::with_capacity(entries.len());
        for entry in entries {
            let e_start = entry.span().start;
            let DeValue::String(rel) = entry.into_inner() else {
                return Err(format_at(
                    Some(&label),
                    &text,
                    e_start,
                    "include entries must be strings",
                ));
            };
            if rel.trim().is_empty() {
                return Err(format_at(
                    Some(&label),
                    &text,
                    e_start,
                    "include path cannot be empty",
                ));
            }
            list.push((e_start, rel.into_owned()));
        }
        list
    } else {
        Vec::new()
    };
    stack.push(canonical);
    for (offset, rel) in includes {
        let child_rel = resolve_relative_include(rel_dir, &rel)
            .map_err(|msg| format_at(Some(&label), &text, offset, msg))?;
        let child_rel_dir = child_rel.parent().unwrap_or_else(|| Path::new(""));
        let child = root_dir.join(&child_rel);
        load_files(
            &child,
            root_dir,
            child_rel_dir,
            depth + 1,
            remaining,
            stack,
            out,
        )
        .map_err(|err| {
            if err.starts_with(&format!("{}:", child.display())) {
                format_at(Some(&label), &text, offset, &err)
            } else {
                err
            }
        })?;
    }
    stack.pop();
    out.push(Source::new(Some(Arc::from(label)), text));
    Ok(())
}

pub fn parse_file(path: &Path) -> Result<Config, String> {
    let root_dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut remaining = MAX_BYTES;
    let mut stack = Vec::new();
    let mut sources = Vec::new();
    load_files(
        path,
        root_dir,
        Path::new(""),
        0,
        &mut remaining,
        &mut stack,
        &mut sources,
    )?;
    parse_sources(&sources, true)
}

pub fn parse(text: &str) -> Result<Config, String> {
    if text.len() > MAX_BYTES {
        return Err(format!(
            "line 1: total config size exceeds {MAX_BYTES} bytes"
        ));
    }
    let sources = [Source::new(None, text.to_owned())];
    parse_sources(&sources, false)
}

fn parse_sources(sources: &[Source], from_file: bool) -> Result<Config, String> {
    let mut general = None;
    let mut wayland = None;
    let mut inputs = BTreeMap::new();
    let mut vars = BTreeMap::new();
    let mut raw_layouts = Vec::new();
    let mut raw_groups = Vec::new();
    let mut screens = Vec::new();
    let mut screen_configs = Vec::new();
    let mut raw_keys = Vec::new();
    let mut raw_gestures = Vec::new();
    let mut raw_idle_timers = Vec::new();

    for src in sources {
        let label = src.label.as_deref();
        let text = src.text.as_str();
        let at = |offset, message: &str| format_at(label, text, offset, message);
        let diagnostic = |e: toml::de::Error| format_toml_err(label, text, e);
        let mut root = DeTable::parse(text).map_err(diagnostic)?;
        let fields = root.get_mut();
        if from_file {
            fields.remove("include");
        } else if let Some(inc) = fields.remove("include") {
            return Err(at(inc.span().start, "include requires a file path"));
        }
        if let Some(var_entry) = fields.remove("vars") {
            let v_start = var_entry.span().start;
            let DeValue::Table(entries) = var_entry.into_inner() else {
                return Err(at(v_start, "vars must be a table"));
            };
            for (k, v) in entries {
                let k_start = k.span().start;
                let name = k.into_inner().into_owned();
                if !is_valid_var_name(&name) {
                    return Err(at(k_start, &format!("invalid variable name `{name}`")));
                }
                let DeValue::String(val) = v.into_inner() else {
                    return Err(at(k_start, &format!("variable `{name}` must be a string")));
                };
                if vars.insert(name.clone(), val.into_owned()).is_some() {
                    return Err(at(k_start, &format!("duplicate variable `{name}`")));
                }
            }
        }
        // Defer layout type expansion until all [vars] are collected; serde tags lose spans.
        if let Some(list) = fields.remove("layout") {
            let start = list.span().start;
            let DeValue::Array(entries) = list.into_inner() else {
                return Err(at(start, "layout must be an array"));
            };
            for entry in entries {
                let span = entry.span();
                let DeValue::Table(mut lfields) = entry.into_inner() else {
                    return Err(at(span.start, "expected a layout table"));
                };
                let kind = lfields
                    .remove("type")
                    .ok_or_else(|| at(span.start, "missing layout.type"))?;
                let kind_offset = kind.span().start;
                let DeValue::String(kind_raw) = kind.into_inner() else {
                    return Err(at(kind_offset, "layout.type must be max or columns"));
                };
                raw_layouts.push((src, span, kind_offset, kind_raw.into_owned(), lfields));
            }
        }
        if let Some(list) = fields.remove("group") {
            let start = list.span().start;
            let DeValue::Array(entries) = list.into_inner() else {
                return Err(at(start, "group must be an array"));
            };
            for entry in entries {
                let span = entry.span();
                let DeValue::Table(gfields) = entry.into_inner() else {
                    return Err(at(span.start, "expected a group table"));
                };
                let g = GroupInput::deserialize(Deserializer::from(Spanned::new(span, gfields)))
                    .map_err(diagnostic)?;
                raw_groups.push((src, g));
            }
        }
        if let Some(entry) = fields.remove("general") {
            let span = entry.span();
            if general.is_some() {
                return Err(at(span.start, "duplicate general table"));
            }
            let DeValue::Table(gfields) = entry.into_inner() else {
                return Err(at(span.start, "general must be a table"));
            };
            general = Some(
                GeneralConfig::deserialize(Deserializer::from(Spanned::new(span, gfields)))
                    .map_err(diagnostic)?,
            );
        }
        if let Some(entry) = fields.remove("wayland") {
            let span = entry.span();
            if wayland.is_some() {
                return Err(at(span.start, "duplicate wayland table"));
            }
            let DeValue::Table(wfields) = entry.into_inner() else {
                return Err(at(span.start, "wayland must be a table"));
            };
            wayland = Some(
                WaylandConfig::deserialize(Deserializer::from(Spanned::new(span, wfields)))
                    .map_err(diagnostic)?,
            );
        }
        if let Some(entry) = fields.remove("input") {
            let span = entry.span();
            let DeValue::Table(rules) = entry.into_inner() else {
                return Err(at(span.start, "input must be a table"));
            };
            for (k, v) in rules {
                let k_start = k.span().start;
                let rule = k.into_inner().into_owned();
                if !input::is_valid_rule(&rule) {
                    return Err(at(k_start, &format!("invalid input rule `{rule}`")));
                }
                if inputs.contains_key(&rule) {
                    return Err(at(k_start, &format!("duplicate input rule `{rule}`")));
                }
                let v_span = v.span();
                let DeValue::Table(ifields) = v.into_inner() else {
                    return Err(at(v_span.start, "expected an input rule table"));
                };
                let cfg =
                    InputConfig::deserialize(Deserializer::from(Spanned::new(v_span, ifields)))
                        .map_err(diagnostic)?;
                inputs.insert(rule, cfg);
            }
        }
        if let Some(list) = fields.remove("screen") {
            let start = list.span().start;
            let DeValue::Array(entries) = list.into_inner() else {
                return Err(at(start, "screen must be an array"));
            };
            for entry in entries {
                let span = entry.span();
                let DeValue::Table(sfields) = entry.into_inner() else {
                    return Err(at(span.start, "expected a screen table"));
                };
                let screen =
                    ScreenInput::deserialize(Deserializer::from(Spanned::new(span, sfields)))
                        .map_err(diagnostic)?;
                let (cfg, size) = screen.into_config(at)?;
                if let Some(size) = size {
                    screens.push(size);
                }
                screen_configs.push(cfg);
            }
        }
        if let Some(list) = fields.remove("idle_timer") {
            let start = list.span().start;
            let DeValue::Array(entries) = list.into_inner() else {
                return Err(at(start, "idle_timer must be an array"));
            };
            for entry in &entries {
                let Some(table) = entry.get_ref().as_table() else {
                    return Err(at(entry.span().start, "expected an idle_timer table"));
                };
                for field in ["run", "resume"] {
                    if let Some(actions) = table.get(field).and_then(|v| v.get_ref().as_array()) {
                        keys::check_action_shapes(actions, &format!("idle_timer.{field}"), &at)?;
                    }
                }
            }
            for entry in entries {
                let span = entry.span();
                let start = span.start;
                let DeValue::Table(tfields) = entry.into_inner() else {
                    return Err(at(start, "expected an idle_timer table"));
                };
                let timer =
                    IdleTimerInput::deserialize(Deserializer::from(Spanned::new(span, tfields)))
                        .map_err(diagnostic)?;
                raw_idle_timers.push((src, start, timer));
            }
        }
        if let Some(list) = fields.remove("key") {
            let start = list.span().start;
            let DeValue::Array(entries) = list.into_inner() else {
                return Err(at(start, "key must be an array"));
            };
            keys::check_key_shapes(&entries, at)?;
            for entry in entries {
                let span = entry.span();
                let DeValue::Table(kfields) = entry.into_inner() else {
                    return Err(at(span.start, "expected a key table"));
                };
                let input = KeyInput::deserialize(Deserializer::from(Spanned::new(span, kfields)))
                    .map_err(diagnostic)?;
                raw_keys.push((src, input));
            }
        }
        for (field, kind) in [
            ("swipe", GestureKind::Swipe),
            ("pinch", GestureKind::Pinch),
            ("drag", GestureKind::Drag),
        ] {
            if let Some(list) = fields.remove(field) {
                let start = list.span().start;
                let DeValue::Array(entries) = list.into_inner() else {
                    return Err(at(start, &format!("{field} must be an array")));
                };
                gestures::check_gesture_shapes(&entries, field, at)?;
                for entry in entries {
                    let span = entry.span();
                    let offset = span.start;
                    let DeValue::Table(gfields) = entry.into_inner() else {
                        return Err(at(offset, &format!("expected a {field} table")));
                    };
                    let de = Deserializer::from(Spanned::new(span, gfields));
                    let input = if kind == GestureKind::Drag {
                        GestureInput::Drag(DragInput::deserialize(de).map_err(diagnostic)?)
                    } else {
                        GestureInput::Pointer(
                            PointerGestureInput::deserialize(de).map_err(diagnostic)?,
                        )
                    };
                    raw_gestures.push((src, kind, offset, input));
                }
            }
        }
        if let Some((unknown, _)) = fields.iter().next() {
            let key = unknown.get_ref();
            let msg = if FUTURE_FIELDS.contains(&key.as_ref()) {
                format!("{key} is not supported yet")
            } else {
                format!("unknown field `{key}`")
            };
            return Err(at(unknown.span().start, &msg));
        }
    }

    let root_err = |msg: &str| match sources.last() {
        Some(last) => format_at(last.label.as_deref(), &last.text, 0, msg),
        None => format!("line 1: {msg}"),
    };
    if raw_layouts.is_empty() {
        return Err(root_err("missing or empty layout"));
    }
    if raw_groups.is_empty() {
        return Err(root_err("missing or empty group"));
    }
    if raw_groups.len().saturating_mul(raw_layouts.len()) > MAX_LAYOUT_INSTANCES {
        return Err(root_err(&format!(
            "total group layout instances exceed {MAX_LAYOUT_INSTANCES}"
        )));
    }
    let mut expand_budget = MAX_BYTES;
    let mut layouts = Vec::with_capacity(raw_layouts.len());
    for (src, span, kind_offset, kind_raw, lfields) in raw_layouts {
        let at = |offset, msg: &str| format_at(src.label.as_deref(), &src.text, offset, msg);
        let diagnostic = |e: toml::de::Error| format_toml_err(src.label.as_deref(), &src.text, e);
        let kind = keys::expand_vars(&vars, &kind_raw, &mut expand_budget)
            .map_err(|e| at(kind_offset, &e))?;
        let options = Deserializer::from(Spanned::new(span, lfields));
        layouts.push(match kind.as_str() {
            "max" => Layout::Max(Max::deserialize(options).map_err(diagnostic)?),
            "columns" => Layout::Columns(Columns::deserialize(options).map_err(diagnostic)?),
            _ => return Err(at(kind_offset, "layout.type must be max or columns")),
        });
    }
    let mut names = BTreeSet::new();
    let mut groups = Vec::with_capacity(raw_groups.len());
    for (src, group) in raw_groups {
        let at = |offset, msg: &str| format_at(src.label.as_deref(), &src.text, offset, msg);
        let name = keys::expand_vars(&vars, group.name.get_ref(), &mut expand_budget)
            .map_err(|e| at(group.name.span().start, &e))?
            .trim()
            .to_owned();
        if name.is_empty() || !names.insert(name.clone()) {
            return Err(at(group.name.span().start, "empty or duplicate group.name"));
        }
        if let Some(i) = &group.layout_index
            && *i.get_ref() >= layouts.len()
        {
            return Err(at(i.span().start, "group.layout_index out of range"));
        }
        let layout_index = group.layout_index.as_ref().map_or(0, |i| *i.get_ref());
        let screen_affinity = group.screen_affinity.map(Spanned::into_inner);
        groups.push(Group {
            name,
            layout_index,
            screen_affinity,
        });
    }
    let mut configured_layouts: Vec<&str> = layouts
        .iter()
        .map(|l| match l {
            Layout::Max(_) => "max",
            Layout::Columns(_) => "columns",
        })
        .collect();
    configured_layouts.sort_unstable();
    configured_layouts.dedup();
    let mut seen_binds = BTreeSet::new();
    let mut keys = Vec::with_capacity(raw_keys.len());
    for (src, input) in raw_keys {
        keys.push(keys::build_key(
            input,
            &vars,
            &configured_layouts,
            &names,
            &mut seen_binds,
            &mut expand_budget,
            |offset| src.location(offset),
        )?);
    }
    let mut seen_gestures = BTreeSet::new();
    let mut gestures = Vec::with_capacity(raw_gestures.len());
    for (src, kind, offset, input) in raw_gestures {
        gestures.push(gestures::build_gesture(
            kind,
            offset,
            input,
            &vars,
            &configured_layouts,
            &names,
            &mut seen_gestures,
            &mut expand_budget,
            |pos| src.location(pos),
        )?);
    }
    let mut idle_timers = Vec::with_capacity(raw_idle_timers.len());
    for (src, start, timer) in raw_idle_timers {
        let at = |offset, msg: &str| src.location(offset).format(msg, None);
        if timer.run.is_none() && timer.resume.is_none() {
            return Err(at(
                start,
                "idle_timer requires at least one of run or resume",
            ));
        }
        let build_opt = |field: Option<Spanned<Vec<Spanned<keys::ActionInput>>>>,
                         prefix: &str,
                         budget: &mut usize|
         -> Result<Vec<qtile_core::keys::KeyAction>, String> {
            let Some(list) = field else {
                return Ok(Vec::new());
            };
            let offset = list.span().start;
            let raw = list.into_inner();
            if raw.is_empty() {
                return Err(at(offset, &format!("{prefix} cannot be empty")));
            }
            let actions =
                keys::build_actions(raw, &vars, &configured_layouts, &names, budget, prefix, &at)?;
            KeyBinding::build_actions(&actions).map_err(|err| at(offset, &err))
        };
        let run = build_opt(timer.run, "idle_timer.run", &mut expand_budget)?;
        let resume = build_opt(timer.resume, "idle_timer.resume", &mut expand_budget)?;
        idle_timers.push(IdleTimerConfig {
            timeout: timer.timeout.into_inner(),
            respect_inhibitors: timer.respect_inhibitors,
            run,
            resume,
        });
    }
    Ok(Config {
        general: general.unwrap_or_default(),
        wayland: wayland.unwrap_or_default(),
        inputs,
        groups,
        layouts,
        screens,
        screen_configs,
        keys,
        gestures,
        idle_timers,
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let base = std::env::temp_dir();
            let pid = std::process::id();
            loop {
                let id = NEXT.fetch_add(1, Ordering::Relaxed);
                let path = base.join(format!("qtile-cfg-{pid}-{id}"));
                let mut builder = fs::DirBuilder::new();
                #[cfg(unix)]
                {
                    use std::os::unix::fs::DirBuilderExt;
                    builder.mode(0o700);
                }
                let res = builder.create(&path);
                if matches!(&res, Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists) {
                    continue;
                }
                res.unwrap();
                return Self(path);
            }
        }

        fn write(&self, rel: &str, contents: &[u8]) -> PathBuf {
            let p = self.0.join(rel);
            if let Some(parent) = p.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&p, contents).unwrap();
            p
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn keeps_order_and_distinct_settings_for_repeated_layouts() -> Result<(), String> {
        let config = parse(
            "group = [{name='a', layout_index=1}]\n\
            [[layout]]\ntype='columns'\nnum_columns=3\n\
            [[layout]]\ntype='columns'\nmargin_on_single=[10,20,30,40]",
        )?;
        let [Layout::Columns(first), Layout::Columns(second)] = &config.layouts[..] else {
            return Err("expected both Columns instances".into());
        };
        assert_eq!(config.groups[0].layout_index, 1);
        assert_eq!(first.num_columns.get(), 3);
        assert_eq!(second.num_columns.get(), 2);
        assert_eq!(
            second.margin_on_single,
            Some(Margin::Sides([10, 20, 30, 40]))
        );
        Ok(())
    }

    #[test]
    fn rejects_wrong_options_at_the_offending_line() {
        for (key, value) in [
            ("num_colums", "2"),
            ("only_focused", "false"),
            ("num_columns", "0"),
            ("num_columns", "-1"),
            ("border_width", "4294967296"),
            ("margin", "-1"),
            ("margin_on_single", "[1,2,3]"),
            ("margin", "[1,2,-3,4]"),
        ] {
            let text = format!("group=[{{name='a'}}]\n[[layout]]\ntype='columns'\n{key}={value}");
            let error = parse(&text).unwrap_err();
            assert!(error.contains(key) && error.contains("line 4"), "{error}");
        }
    }

    #[test]
    fn rejects_incomplete_or_ambiguous_configuration() {
        for text in [
            "layout=[{type='max'}]",
            "group=[]\nlayout=[{type='max'}]",
            "group=[{name='a'}]\nlayout=[]",
            "group=[{name='a'}]\nlayout=[{type='unknown'}]",
            "group=[{name='a',layout_index=1}]\nlayout=[{type='max'}]",
            "group=[{name='a'},{name='a'}]\nlayout=[{type='max'}]",
            "group=[{name='a'}]\nlayout=[{type='max',num_columns=1}]",
            "group=[{name='a'}]\nlayout=[{type='max'}]\nscreen=[{width=0,height=1}]",
            "group=[{name='a'}]\nlayout=[{type='max'}]\nunknown=true",
            "group=[{name='a'}]\nlayout=[{type='max'}]\ninclude=['keys.toml']",
            "group=[{name='a'}]\nlayout=[{type='max'}]\n[[chord]]\nbind='mod4+s'",
            "group=[{name='a'}]\nlayout=[{type='max'}]\n[[rule]]\nfloating=true",
            "group=[['a',0]]\nlayout=[{type='max'}]",
            "group=[{name='a'}]\nlayout=[{type='max'}]\nscreen=[[800,600]]",
        ] {
            assert!(parse(text).is_err(), "{text}");
        }
    }

    #[test]
    fn resolves_includes_in_order_and_expands_vars_once() -> Result<(), String> {
        let dir = TempDir::new();
        dir.write(
            "sub/keys.toml",
            b"[vars]\nterm = 'foot'\nloop = '$term'\n\
            [[group]]\nname = 'g1'\n\
            [[layout]]\ntype = 'columns'\n\
            [[key]]\nbind = '$mod+Return'\nrun = [{ spawn = ['$term', '$loop'] }]\n",
        );
        let main = dir.write(
            "main.toml",
            b"include = ['sub/keys.toml']\n[vars]\nmod = 'ctrl+alt'\n\
            [[group]]\nname = 'g2'\n\
            [[layout]]\ntype = 'max'\n\
            [[key]]\nbind = 'mod1+control+space'\nrun = [{ cmd = 'root.next_layout' }]\n",
        );
        let cfg = parse_file(&main)?;
        assert_eq!(
            cfg.groups
                .iter()
                .map(|g| g.name.as_str())
                .collect::<Vec<_>>(),
            ["g1", "g2"]
        );
        assert!(matches!(
            &cfg.layouts[..],
            [Layout::Columns(_), Layout::Max(_)]
        ));
        assert_eq!(cfg.keys.len(), 2);
        assert_eq!(cfg.keys[0].modifiers, [Modifier::Control, Modifier::Mod1]);
        assert_eq!(
            cfg.keys[0].actions,
            [KeyAction::Spawn {
                argv: vec!["foot".into(), "$term".into()],
                when_layouts: vec![],
            }]
        );
        Ok(())
    }

    #[test]
    fn reports_include_errors_with_file_and_line() {
        let dir = TempDir::new();
        dir.write(
            "keys.toml",
            b"[[key]]\nbind = '$missing+h'\nrun = [{ cmd = 'root.next_layout' }]\n",
        );
        let main = dir.write(
            "main.toml",
            b"include = ['keys.toml']\ngroup=[{name='a'}]\nlayout=[{type='max'}]\n",
        );
        let err = parse_file(&main).unwrap_err();
        assert!(
            err.contains("keys.toml") && err.contains("line 2") && err.contains("$missing"),
            "{err}"
        );

        dir.write(
            "typo_keys.toml",
            b"[[key]]\nbind = 'mod4+Returrn'\nrun = [{ cmd = 'root.next_layout' }]\n",
        );
        let typo_main = dir.write(
            "typo_main.toml",
            b"include = ['typo_keys.toml']\ngroup=[{name='a'}]\nlayout=[{type='max'}]\n",
        );
        let typo_err = parse_file(&typo_main).unwrap_err();
        assert!(
            typo_err.contains("typo_keys.toml")
                && typo_err.contains("line 2")
                && typo_err.contains("Returrn"),
            "{typo_err}"
        );

        dir.write("cycle_a.toml", b"include = ['cycle_b.toml']\n");
        let cycle_b = dir.write("cycle_b.toml", b"include = ['cycle_a.toml']\n");
        assert!(parse_file(&cycle_b).unwrap_err().contains("cycle"));

        let utf8 = dir.write("bad.toml", &[0xff, 0xfe]);
        assert!(parse_file(&utf8).unwrap_err().contains("invalid UTF-8"));

        let dup_var = dir.write(
            "dup.toml",
            b"include = ['v.toml']\ngroup=[{name='a'}]\nlayout=[{type='max'}]\n[vars]\nmod = 'mod4'\n",
        );
        dir.write("v.toml", b"[vars]\nmod = 'mod1'\n");
        let dup_err = parse_file(&dup_var).unwrap_err();
        assert!(
            dup_err.contains("dup.toml")
                && dup_err.contains("line 5")
                && dup_err.contains("duplicate variable"),
            "{dup_err}"
        );

        dir.write("half.toml", &vec![b' '; MAX_BYTES / 2 + 1]);
        let split_huge = dir.write(
            "split_huge.toml",
            &[
                b"include = ['half.toml']\n".as_slice(),
                &vec![b' '; MAX_BYTES / 2],
            ]
            .concat(),
        );
        assert!(parse_file(&split_huge).unwrap_err().contains("exceeds"));

        for i in 0..=MAX_INCLUDE_DEPTH {
            let body = format!("include = ['d{}.toml']\n", i + 1);
            dir.write(&format!("d{i}.toml"), body.as_bytes());
        }
        dir.write(
            &format!("d{}.toml", MAX_INCLUDE_DEPTH + 1),
            b"group=[{name='a'}]\nlayout=[{type='max'}]\n",
        );
        assert!(
            parse_file(&dir.0.join("d0.toml"))
                .unwrap_err()
                .contains("depth")
        );

        let abs = dir.write("abs.toml", b"include = ['/etc/passwd']\n");
        assert!(parse_file(&abs).unwrap_err().contains("relative"));
        let esc = dir.write("sub/esc.toml", b"include = ['../../escape.toml']\n");
        assert!(parse_file(&esc).unwrap_err().contains("escapes"));

        dir.write("empty.toml", b"");
        let many_list = vec!["'empty.toml'"; MAX_INCLUDE_FILES].join(",");
        let many = dir.write(
            "many.toml",
            format!("include = [{many_list}]\ngroup=[{{name='a'}}]\nlayout=[{{type='max'}}]\n")
                .as_bytes(),
        );
        assert!(parse_file(&many).unwrap_err().contains("exceed"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let sym_a = dir.0.join("sym_a.toml");
            let sym_b = dir.0.join("sym_b.toml");
            dir.write("real.toml", b"include = ['sym_b.toml']\n");
            symlink(dir.0.join("real.toml"), &sym_a).unwrap();
            symlink(&sym_a, &sym_b).unwrap();
            assert!(parse_file(&sym_a).unwrap_err().contains("cycle"));

            let devnull = dir.write("devnull.toml", b"include = ['null.toml']\n");
            symlink("/dev/null", dir.0.join("null.toml")).unwrap();
            assert!(parse_file(&devnull).unwrap_err().contains("regular file"));

            let fifo_path = dir.0.join("pipe.toml");
            let status = std::process::Command::new("mkfifo")
                .arg(&fifo_path)
                .status()
                .unwrap();
            assert!(status.success());
            let fifo_inc = dir.write("fifo_inc.toml", b"include = ['pipe.toml']\n");
            assert!(parse_file(&fifo_inc).unwrap_err().contains("regular file"));
        }
    }

    #[test]
    fn validates_keybindings_commands_and_conflicts() {
        let base = "group=[{name='a'},{name='b'}]\nlayout=[{type='max'},{type='columns'}]\n";
        let ok = "\
            group=[{name='a'},{name='b'},{name='$g'},{name='1.web'}]\n\
            layout=[{type='max'},{type='$lay'}]\n\
            [vars]\nlay='columns'\ng='web'\n\
            [[key]]\nbind='mod4+h'\nrun=[{cmd='layout.left',when.layout=['$lay']}]\n\
            [[key]]\nbind='mod4+w'\nrun=[{cmd='group[$g].toscreen',args=[0]}]\n\
            [[key]]\nbind='mod4+1'\nrun=[{cmd='group[1.web].toscreen'}]\n\
            [[key]]\nbind='mod4+b'\nrun=[{cmd='group[b].toscreen'}]\n\
            [[key]]\nbind='mod4+shift+b'\nrun=[{cmd='window.togroup',args=['b',true]}]\n\
            [[key]]\nbind='mod4+ctrl+r'\nrun=[{cmd='root.reload_config'}]\n\
            [[key]]\nbind='mod4+e'\nrun=[{spawn=['sh','-c','echo $$HOME']}]\n\
            [[key]]\nbind='mod4+F24'\nrun=[{cmd='root.next_layout'}]\n\
            [[key]]\nbind='mod4+KP_Enter'\nrun=[{cmd='root.prev_layout'}]\n\
            [[key]]\nbind='XF86AudioRaiseVolume'\nrun=[{cmd='root.next_layout'}]\n\
            [[key]]\nbind='mod4+Page_Up'\nrun=[{cmd='root.next_layout'}]\n\
            [[key]]\nbind='mod4+quoteright'\nrun=[{cmd='root.next_layout'}]\n\
            [[key]]\nbind='mod4+KP_BackTab'\nrun=[{cmd='root.next_layout'}]\n";
        let parsed = parse(ok).unwrap();
        assert!(matches!(parsed.layouts[1], Layout::Columns(_)));
        assert_eq!(parsed.groups[2].name, "web");
        assert_eq!(parsed.keys[10].key, "Prior");
        assert_eq!(parsed.keys[11].key, "apostrophe");
        assert_eq!(parsed.keys[12].key, "hpKP_BackTab");
        assert_eq!(
            parsed.keys[6].actions,
            [KeyAction::Spawn {
                argv: vec!["sh".into(), "-c".into(), "echo $HOME".into()],
                when_layouts: vec![],
            }]
        );

        let var_layout = parse(
            "group=[{name='a'}]\n\
            [vars]\nlayout='columns'\n\
            [[layout]]\ntype='$layout'\nnum_columns=3\n",
        )
        .unwrap();
        assert!(matches!(
            &var_layout.layouts[..],
            [Layout::Columns(cols)] if cols.num_columns.get() == 3
        ));
        assert!(
            parse(
                "group=[{name='a'}]\n\
                [vars]\nouter='$inner'\ninner='columns'\n\
                [[layout]]\ntype='$outer'\n"
            )
            .is_err()
        );

        let huge_var = "x".repeat(MAX_BYTES / 2);
        let bomb = format!(
            "{base}[vars]\na='{huge_var}'\n\
            [[key]]\nbind='mod4+h'\ndesc='$a$a$a'\nrun=[{{cmd='root.next_layout'}}]\n"
        );
        let bomb_err = parse(&bomb).unwrap_err();
        assert!(bomb_err.contains("exceeds"), "{bomb_err}");
        assert!(
            parse(&" ".repeat(MAX_BYTES + 1))
                .unwrap_err()
                .contains("exceeds")
        );

        let max_only = "group=[{name='a'}]\nlayout=[{type='max'}]\n";
        assert!(
            parse(&format!(
                "{max_only}[[key]]\nbind='mod4+h'\nrun=[{{cmd='layout.left'}}]"
            ))
            .is_err()
        );
        assert!(
            parse(&format!(
                "{max_only}[[key]]\nbind='mod4+h'\nrun=[{{cmd='layout.info'}}]"
            ))
            .is_ok()
        );
        assert!(
            parse(&format!(
                "{max_only}[[key]]\nbind='mod4+h'\nrun=[{{cmd='layout.left',when.layout=['columns']}}]"
            ))
            .is_ok()
        );

        for bad in [
            "[[key]]\nbind='ctrl+control+h'\nrun=[{cmd='root.next_layout'}]",
            "[[key]]\nbind='ctrl+alt+h'\nrun=[{cmd='root.next_layout'}]\n[[key]]\nbind='alt+control+h'\nrun=[{cmd='root.prev_layout'}]",
            "[[key]]\nbind='mod4+Prior'\nrun=[{cmd='root.next_layout'}]\n[[key]]\nbind='mod4+Page_Up'\nrun=[{cmd='root.prev_layout'}]",
            "[[key]]\nbind='mod4+Next'\nrun=[{cmd='root.next_layout'}]\n[[key]]\nbind='mod4+Page_Down'\nrun=[{cmd='root.prev_layout'}]",
            "[[key]]\nbind='mod4+grave'\nrun=[{cmd='root.next_layout'}]\n[[key]]\nbind='mod4+quoteleft'\nrun=[{cmd='root.prev_layout'}]",
            "[[key]]\nbind='mod4+apostrophe'\nrun=[{cmd='root.next_layout'}]\n[[key]]\nbind='mod4+quoteright'\nrun=[{cmd='root.prev_layout'}]",
            "[[key]]\nbind='mod4+KP_Prior'\nrun=[{cmd='root.next_layout'}]\n[[key]]\nbind='mod4+KP_Page_Up'\nrun=[{cmd='root.prev_layout'}]",
            "[[key]]\nbind='mod4+KP_Next'\nrun=[{cmd='root.next_layout'}]\n[[key]]\nbind='mod4+KP_Page_Down'\nrun=[{cmd='root.prev_layout'}]",
            "[[key]]\nbind='mod4+KP_BackTab'\nrun=[{cmd='root.next_layout'}]\n[[key]]\nbind='mod4+hpKP_BackTab'\nrun=[{cmd='root.prev_layout'}]",
            "[[key]]\nbind='mod4+h'\nrun=[{cmd='layout.left',when.layout=['max']}]",
            "[[key]]\nbind='mod4+h'\nrun=[{cmd='layout.left',when.layout=['max','columns']}]",
            "[[key]]\nbind='mod4+h'\nrun=[{cmd='layout.left',when.layout=['$missing']}]",
            "[[key]]\nbind='mod4+h'\nrun=[{cmd='group[missing].toscreen'}]",
            "[[key]]\nbind='mod4+h'\nrun=[{cmd='group[b].toscreen',args=[-1]}]",
            "[[key]]\nbind='mod4+h'\nrun=[{cmd='group[b].toscreen',args=[1]}]",
            "[[key]]\nbind='mod4+h'\nrun=[{cmd='group[b].toscreen',args=[4294967296]}]",
            "[[key]]\nbind='mod4+Returrn'\nrun=[{cmd='root.next_layout'}]",
            "[[key]]\nbind='mod4+return'\nrun=[{cmd='root.next_layout'}]",
            "[[key]]\nbind='mod4+F0'\nrun=[{cmd='root.next_layout'}]",
            "[[key]]\nbind='mod4+F36'\nrun=[{cmd='root.next_layout'}]",
            "[[key]]\nbind='mod4+,'\nrun=[{cmd='root.next_layout'}]",
            "[[key]]\nbind='mod4+XF86NotAKey'\nrun=[{cmd='root.next_layout'}]",
            "[[key]]\nbind='mod4+h'\nrun=[{cmd='window.togroup',args=['missing']}]",
            "[[key]]\nbind='mod4+h'\nrun=[{cmd='window.togroup',args=['b','yes']}]",
            "[[key]]\nbind='mod4+h'\nrun=[{cmd='window.togroup',args=[nan]}]",
            "[[key]]\nbind='mod4+h'\nrun=[{cmd='root.next_layout',args=['missing']}]",
            "[[key]]\nbind='mod4+h'\nrun=[{cmd='root.reload_config',args=['x']}]",
            "[[key]]\nbind='mod4+h'\nrun=[{cmd='root.next_layout',when.func='nope'}]",
            "[[key]]\nbind='mod4+h'\nrun=[{cmd='root.next_layout',spawn=['foot']}]",
            "[[key]]\nbind='mod4+h'\nrun=[{spawn=['foot'],args=['x']}]",
            "[[key]]\nbind='mod4+h'\nrun=[{spawn=['']}]",
            "[[key]]\nbind='mod4+h'\nrun=[{spawn=[\"foot\\u0000\"]}]",
            "[[key]]\nbind='$+h'\nrun=[{cmd='root.next_layout'}]",
        ] {
            let text = format!("{base}{bad}");
            assert!(parse(&text).is_err(), "{bad}");
        }
    }

    #[test]
    fn slice_fixture_builds_key_matcher_and_dispatches_commands() -> Result<(), String> {
        use qtile_core::command::{Map, Target};
        use qtile_core::keys::{KeyCombo, KeyDecision, KeyMatcher, Modifiers};
        use qtile_core::{Core, Event};

        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/slice.toml");
        let cfg = parse_file(&path)?;
        let groups = cfg.groups.iter().map(|g| {
            (
                g.name.clone(),
                cfg.layouts.iter().map(Layout::build).collect(),
                g.layout_index,
            )
        });
        let mut core = Core::with_groups(cfg.screens[0], groups).ok_or("failed to build core")?;
        core.handle(Event::Map("win".into()));

        let mut matcher = KeyMatcher::new(cfg.keys.iter().map(|b| {
            (
                KeyCombo::new(
                    Modifiers::from_modifiers(b.modifiers.iter().copied()),
                    b.key.clone(),
                ),
                b.actions.clone(),
            )
        }));
        let base = Modifiers::CONTROL | Modifiers::MOD1;
        let dispatch_key = |m: &mut KeyMatcher<KeyAction>,
                            core: &mut Core,
                            code,
                            mods,
                            sym|
         -> Result<usize, String> {
            let layout_name = core
                .dispatch(
                    &Target::Layout {
                        group: None,
                        layout: None,
                    },
                    "info",
                    &[],
                    &Map::new(),
                    false,
                )
                .map_err(|e| format!("layout.info: {e}"))?
                .value
                .get("name")
                .and_then(|v| v.as_str())
                .map(str::to_owned)
                .ok_or_else(|| "layout.info missing name".to_owned())?;
            let KeyDecision::Consume(actions) = m.on_press(code, mods, sym, false) else {
                return Err(format!("expected {sym} to be consumed"));
            };
            let mut dispatched = 0;
            for action in actions {
                if let KeyAction::Command {
                    target,
                    name,
                    args,
                    when_layouts,
                } = action
                {
                    if !when_layouts.is_empty() && !when_layouts.iter().any(|l| l == &layout_name) {
                        continue;
                    }
                    let parsed = match target.as_str() {
                        "root" => Target::Root,
                        "layout" => Target::Layout {
                            group: None,
                            layout: None,
                        },
                        "window" => Target::Window(None),
                        _ => {
                            let group = target
                                .strip_prefix("group[")
                                .and_then(|s| s.strip_suffix(']'))
                                .ok_or_else(|| format!("unexpected target `{target}`"))?;
                            Target::Group(Some(group.to_owned()))
                        }
                    };
                    let json_args = keys::to_json_args(args)?;
                    core.dispatch(&parsed, name, &json_args, &Map::new(), false)
                        .map_err(|e| format!("{target}.{name}: {e}"))?;
                    dispatched += 1;
                }
            }
            Ok(dispatched)
        };

        assert!(matches!(
            &cfg.keys[2].actions[..],
            [KeyAction::Command { when_layouts, .. }] if when_layouts == &["columns"]
        ));
        let KeyDecision::Consume(spawned) = matcher.on_press(1, base, "Return", false) else {
            return Err("expected Return to be consumed".into());
        };
        assert_eq!(
            spawned,
            vec![&KeyAction::Spawn {
                argv: vec!["foot".into()],
                when_layouts: vec![],
            }]
        );
        assert_eq!(dispatch_key(&mut matcher, &mut core, 2, base, "space")?, 1);
        assert_eq!(core.layout_index(), 1);
        assert_eq!(dispatch_key(&mut matcher, &mut core, 3, base, "h")?, 1);
        assert_eq!(dispatch_key(&mut matcher, &mut core, 2, base, "space")?, 1);
        assert_eq!(core.layout_index(), 0);
        assert_eq!(dispatch_key(&mut matcher, &mut core, 3, base, "h")?, 0);
        assert_eq!(
            dispatch_key(&mut matcher, &mut core, 4, base | Modifiers::SHIFT, "b")?,
            1
        );
        assert!(core.members().is_empty());
        assert_eq!(dispatch_key(&mut matcher, &mut core, 5, base, "b")?, 1);
        assert_eq!(core.active_group().map(|g| g.name.as_str()), Some("b"));
        assert_eq!(core.members().len(), 1);
        Ok(())
    }

    #[test]
    fn resolves_default_config_path_from_xdg_or_home() {
        let xdg = default_config_path(Some(OsStr::new("/xdg")), Some(OsStr::new("/home/u")));
        assert_eq!(xdg, Some(PathBuf::from("/xdg/qtile/config.toml")));
        let fallback = default_config_path(Some(OsStr::new("")), Some(OsStr::new("/home/u")));
        assert_eq!(
            fallback,
            Some(PathBuf::from("/home/u/.config/qtile/config.toml"))
        );
        let rel_xdg = default_config_path(Some(OsStr::new("rel")), Some(OsStr::new("/home/u")));
        assert_eq!(
            rel_xdg,
            Some(PathBuf::from("/home/u/.config/qtile/config.toml"))
        );
        assert_eq!(default_config_path(None, Some(OsStr::new("rel"))), None);
        assert_eq!(default_config_path(None, None), None);
    }

    #[test]
    fn load_or_default_falls_back_with_diagnostic() {
        let dir = TempDir::new();
        let bad = dir.write("bad.toml", b"group=[{name='a'}]\nlayout=[\n");
        let screen = OutputSize::new(1280, 720).unwrap();
        let (cfg, err) = load_or_default(&bad, screen);
        let names: Vec<_> = cfg.groups.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(names, ["a", "b"]);
        assert!(matches!(
            &cfg.layouts[..],
            [Layout::Max(_), Layout::Columns(_)]
        ));
        assert_eq!(cfg.screens, [screen]);
        assert_eq!(cfg.keys.len(), 1);
        assert_eq!(cfg.keys[0].modifiers, [Modifier::Control, Modifier::Mod1]);
        assert_eq!(cfg.keys[0].key, "r");
        assert!(cfg.keys[0].build().is_ok());
        let msg = err.unwrap();
        assert!(msg.contains("bad.toml") && msg.contains("line 2"), "{msg}");

        // Group names trim to match Core::with_groups and Core::reload_groups.
        assert!(
            parse("group=[{name='a'},{name=' a '}]\nlayout=[{type='max'}]\n")
                .unwrap_err()
                .contains("duplicate group.name")
        );
        assert!(
            parse(
                "group=[{name=' a '}]\nlayout=[{type='max'}]\n\
                [[key]]\nbind='mod4+1'\nrun=[{cmd='group[ a ].toscreen'}]\n"
            )
            .unwrap_err()
            .contains("unknown group")
        );
        let trimmed = parse(
            "group=[{name=' a '}]\nlayout=[{type='max'}]\n\
            [[key]]\nbind='mod4+1'\nrun=[{cmd='group[a].toscreen'}]\n",
        )
        .unwrap();
        assert_eq!(trimmed.groups[0].name, "a");

        // Core commands validate through Target::Core and reject invalid arguments.
        let core_cfg = parse(
            "group=[{name='a'}]\nlayout=[{type='max'}]\n\
            [[key]]\nbind='ctrl+mod1+F2'\nrun=[{cmd='core.change_vt',args=[2]}]\n\
            [[key]]\nbind='ctrl+mod1+F3'\nrun=[{cmd='core.flush'}]\n",
        )
        .unwrap();
        assert_eq!(core_cfg.keys.len(), 2);
        assert!(core_cfg.keys[0].build().is_ok());
        assert!(core_cfg.keys[1].build().is_ok());
        assert!(
            parse(
                "group=[{name='a'}]\nlayout=[{type='max'}]\n\
                [[key]]\nbind='ctrl+mod1+F2'\nrun=[{cmd='core.change_vt',args=['two']}]\n",
            )
            .is_err()
        );
    }
}

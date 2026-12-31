use crate::keys::{self, ActionInput, KeyAction, KeyBinding, Modifier, SourceLocation};
use qtile_core::keys::{KeyAction as RuntimeAction, Modifiers};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};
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

fn parse_button(token: &str) -> Result<u32, String> {
    match token {
        "Button1" => Ok(0x110),
        "Button2" => Ok(0x112),
        "Button3" => Ok(0x111),
        "Button8" => Ok(0x113),
        "Button9" => Ok(0x114),
        _ => Err(format!("unknown drag button `{token}`")),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum GestureKind {
    Swipe,
    Pinch,
    Drag,
}

impl GestureKind {
    pub(crate) const fn section(self) -> &'static str {
        match self {
            Self::Swipe => "swipe",
            Self::Pinch => "pinch",
            Self::Drag => "drag",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct GestureBinding {
    pub kind: GestureKind,
    /// Finger count for swipe (`3..=4`) and pinch (`2..=4`); `None` for drag.
    pub fingers: Option<u32>,
    /// Linux input-event button code for drag; `None` for swipe and pinch.
    pub button: Option<u32>,
    pub modifiers: Vec<Modifier>,
    pub start: Option<KeyAction>,
    pub run: Vec<KeyAction>,
    pub warp_pointer: bool,
    pub(crate) source: Option<SourceLocation>,
}

impl GestureBinding {
    /// Prefix `message` with this binding's recorded file and line, or `fallback_path`.
    pub fn format_error(&self, message: &str, fallback_path: Option<&Path>) -> String {
        match (&self.source, fallback_path) {
            (Some(loc), fallback) => loc.format(message, fallback),
            (None, Some(path)) => format!("{}: {message}", path.display()),
            (None, None) => message.to_owned(),
        }
    }

    /// Convert validated `start` and `run` actions into portable runtime actions.
    pub fn build_actions(&self) -> Result<(Option<RuntimeAction>, Vec<RuntimeAction>), String> {
        let mut actions = Vec::with_capacity(usize::from(self.start.is_some()) + self.run.len());
        if let Some(start) = &self.start {
            actions.push(start.clone());
        }
        actions.extend(self.run.iter().cloned());
        let dummy = KeyBinding {
            modifiers: Vec::new(),
            key: String::new(),
            desc: None,
            actions,
            source: None,
        };
        let (_, mut built) = dummy.build()?;
        let start = self.start.as_ref().and_then(|_| {
            if built.is_empty() {
                None
            } else {
                Some(built.remove(0))
            }
        });
        Ok((start, built))
    }

    pub fn modifier_mask(&self) -> Modifiers {
        Modifiers::from_modifiers(self.modifiers.iter().copied())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PointerGestureInput {
    fingers: Spanned<u32>,
    modifiers: Option<Spanned<Vec<Spanned<String>>>>,
    start: Option<Spanned<ActionInput>>,
    run: Option<Spanned<Vec<Spanned<ActionInput>>>>,
    #[serde(default)]
    warp_pointer: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DragInput {
    bind: Spanned<String>,
    modifiers: Option<Spanned<Vec<Spanned<String>>>>,
    start: Option<Spanned<ActionInput>>,
    run: Option<Spanned<Vec<Spanned<ActionInput>>>>,
    #[serde(default)]
    warp_pointer: bool,
}

pub(crate) enum GestureInput {
    Pointer(PointerGestureInput),
    Drag(DragInput),
}

pub(crate) fn check_gesture_shapes(
    entries: &[Spanned<DeValue<'_>>],
    section: &str,
    at: impl Fn(usize, &str) -> String,
) -> Result<(), String> {
    for entry in entries {
        let Some(table) = entry.get_ref().as_table() else {
            return Err(at(
                entry.span().start,
                &format!("expected a {section} table"),
            ));
        };
        if let Some(start) = table.get("start") {
            keys::check_action_shapes(
                std::slice::from_ref(start),
                &format!("{section}.start"),
                &at,
            )?;
        }
        if let Some(run) = table.get("run").and_then(|v| v.get_ref().as_array()) {
            keys::check_action_shapes(run, &format!("{section}.run"), &at)?;
        }
    }
    Ok(())
}

fn push_modifier(
    seen: &mut BTreeSet<Modifier>,
    mods: &mut Vec<Modifier>,
    token: &str,
) -> Result<(), String> {
    if token.is_empty() {
        return Err("empty modifier in gesture binding".into());
    }
    let m = parse_modifier(token)?;
    if !seen.insert(m) {
        return Err(format!("duplicate modifier `{token}`"));
    }
    mods.push(m);
    Ok(())
}

fn parse_modifier_list(
    raw: Option<Spanned<Vec<Spanned<String>>>>,
    vars: &BTreeMap<String, String>,
    budget: &mut usize,
    seen: &mut BTreeSet<Modifier>,
    mods: &mut Vec<Modifier>,
    at: &impl Fn(usize, &str) -> String,
) -> Result<(), String> {
    let Some(list) = raw else {
        return Ok(());
    };
    for item in list.into_inner() {
        let offset = item.span().start;
        let tok = keys::expand_vars(vars, item.get_ref(), budget).map_err(|e| at(offset, &e))?;
        push_modifier(seen, mods, &tok).map_err(|e| at(offset, &e))?;
    }
    Ok(())
}

fn parse_drag_bind(
    raw: &str,
    seen: &mut BTreeSet<Modifier>,
    mods: &mut Vec<Modifier>,
) -> Result<u32, String> {
    let mut parts: Vec<&str> = raw.split('+').collect();
    let btn = parts.pop().unwrap_or("");
    if btn.is_empty() {
        return Err("invalid empty drag button".into());
    }
    let code = parse_button(btn)?;
    for tok in parts {
        push_modifier(seen, mods, tok)?;
    }
    Ok(code)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_gesture(
    kind: GestureKind,
    table_offset: usize,
    input: GestureInput,
    vars: &BTreeMap<String, String>,
    configured_layouts: &[&str],
    groups: &BTreeSet<String>,
    seen_binds: &mut BTreeSet<(GestureKind, u32, Vec<Modifier>)>,
    budget: &mut usize,
    loc: impl Fn(usize) -> SourceLocation,
) -> Result<GestureBinding, String> {
    let at = |offset, msg: &str| loc(offset).format(msg, None);
    let section = kind.section();
    let mut seen_mods = BTreeSet::new();
    let mut modifiers = Vec::new();
    let (bind_offset, fingers, button, start_raw, run_raw, warp_pointer) = match input {
        GestureInput::Pointer(p) => {
            let f_offset = p.fingers.span().start;
            let count = p.fingers.into_inner();
            let valid = match kind {
                GestureKind::Swipe => (3..=4).contains(&count),
                GestureKind::Pinch => (2..=4).contains(&count),
                GestureKind::Drag => false,
            };
            if !valid {
                let range = if kind == GestureKind::Swipe {
                    "3 or 4"
                } else {
                    "2, 3, or 4"
                };
                return Err(at(
                    f_offset,
                    &format!("{section}.fingers must be {range}, got {count}"),
                ));
            }
            parse_modifier_list(
                p.modifiers,
                vars,
                budget,
                &mut seen_mods,
                &mut modifiers,
                &at,
            )?;
            (f_offset, Some(count), None, p.start, p.run, p.warp_pointer)
        }
        GestureInput::Drag(d) => {
            let b_offset = d.bind.span().start;
            let bind_str =
                keys::expand_vars(vars, d.bind.get_ref(), budget).map_err(|e| at(b_offset, &e))?;
            let code = parse_drag_bind(&bind_str, &mut seen_mods, &mut modifiers)
                .map_err(|e| at(b_offset, &e))?;
            parse_modifier_list(
                d.modifiers,
                vars,
                budget,
                &mut seen_mods,
                &mut modifiers,
                &at,
            )?;
            (b_offset, None, Some(code), d.start, d.run, d.warp_pointer)
        }
    };
    modifiers.sort();
    let key = fingers.or(button).unwrap_or(0);
    if !seen_binds.insert((kind, key, modifiers.clone())) {
        return Err(at(bind_offset, &format!("duplicate {section} binding")));
    }
    if start_raw.is_none() && run_raw.is_none() {
        return Err(at(
            table_offset,
            &format!("{section} requires at least one of start or run"),
        ));
    }
    let start = match start_raw {
        Some(entry) => {
            let prefix = format!("{section}.start");
            let mut built = keys::build_actions(
                vec![entry],
                vars,
                configured_layouts,
                groups,
                budget,
                &prefix,
                &at,
            )?;
            built.pop()
        }
        None => None,
    };
    let run = match run_raw {
        Some(list) => {
            let r_offset = list.span().start;
            let raw = list.into_inner();
            if raw.is_empty() {
                return Err(at(r_offset, &format!("{section}.run cannot be empty")));
            }
            let prefix = format!("{section}.run");
            keys::build_actions(raw, vars, configured_layouts, groups, budget, &prefix, &at)?
        }
        None => Vec::new(),
    };
    Ok(GestureBinding {
        kind,
        fingers,
        button,
        modifiers,
        start,
        run,
        warp_pointer,
        source: Some(loc(bind_offset)),
    })
}

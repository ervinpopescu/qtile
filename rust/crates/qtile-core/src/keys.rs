use crate::command::{Target, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::BitOr;

/// XKB modifier slots matching `qtile-config`'s binding syntax.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Modifier {
    Shift,
    Lock,
    Control,
    Mod1,
    Mod2,
    Mod3,
    Mod4,
    Mod5,
}

/// Compact bitmask of active or required modifiers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Modifiers(u8);

impl Modifiers {
    pub const EMPTY: Self = Self(0);
    pub const SHIFT: Self = Self(1 << 0);
    pub const LOCK: Self = Self(1 << 1);
    pub const CONTROL: Self = Self(1 << 2);
    pub const MOD1: Self = Self(1 << 3);
    pub const MOD2: Self = Self(1 << 4);
    pub const MOD3: Self = Self(1 << 5);
    pub const MOD4: Self = Self(1 << 6);
    pub const MOD5: Self = Self(1 << 7);

    pub const fn from_modifier(modifier: Modifier) -> Self {
        match modifier {
            Modifier::Shift => Self::SHIFT,
            Modifier::Lock => Self::LOCK,
            Modifier::Control => Self::CONTROL,
            Modifier::Mod1 => Self::MOD1,
            Modifier::Mod2 => Self::MOD2,
            Modifier::Mod3 => Self::MOD3,
            Modifier::Mod4 => Self::MOD4,
            Modifier::Mod5 => Self::MOD5,
        }
    }

    pub fn from_modifiers(modifiers: impl IntoIterator<Item = Modifier>) -> Self {
        modifiers
            .into_iter()
            .fold(Self::EMPTY, |acc, m| acc | Self::from_modifier(m))
    }

    pub const fn without(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }
}

impl BitOr for Modifiers {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

/// Case-sensitive XKB keysym name (normalized across aliases) paired with required modifiers.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct KeyCombo {
    pub modifiers: Modifiers,
    pub keysym: String,
}

/// Normalize accepted XKB keysym aliases to the canonical name returned by `xkb_keysym_get_name`.
pub fn canonical_keysym_name(name: &str) -> &str {
    match name {
        "quoteright" => "apostrophe",
        "quoteleft" => "grave",
        "Page_Up" => "Prior",
        "Page_Down" => "Next",
        "KP_Page_Up" => "KP_Prior",
        "KP_Page_Down" => "KP_Next",
        "KP_BackTab" => "hpKP_BackTab",
        other => other,
    }
}

impl KeyCombo {
    pub fn new(modifiers: Modifiers, keysym: impl Into<String>) -> Self {
        let raw = keysym.into();
        let canonical = canonical_keysym_name(&raw);
        let keysym = if canonical == raw {
            raw
        } else {
            canonical.to_owned()
        };
        Self { modifiers, keysym }
    }
}

/// Executable action step bound to a [`KeyCombo`].
#[derive(Clone, Debug, PartialEq)]
pub enum KeyAction {
    Command {
        target: Target,
        name: String,
        args: Vec<Value>,
        when_layouts: Vec<String>,
    },
    Spawn {
        argv: Vec<String>,
        when_layouts: Vec<String>,
    },
}

impl KeyAction {
    /// Return whether this step applies to the active layout name.
    pub fn matches_layout(&self, layout: Option<&str>) -> bool {
        let when = match self {
            Self::Command { when_layouts, .. } | Self::Spawn { when_layouts, .. } => when_layouts,
        };
        when.is_empty() || layout.is_some_and(|cur| when.iter().any(|w| w == cur))
    }
}

/// Outcome of routing one key press through [`KeyMatcher`].
#[derive(Debug, PartialEq, Eq)]
pub enum KeyDecision<A> {
    Forward,
    Consume(Vec<A>),
    ConsumeSilent,
}

type Bindings<A> = BTreeMap<String, Vec<(Modifiers, Vec<A>)>>;

/// Matches keyboard bindings and tracks pressed keycodes consumed by the compositor.
///
/// `Lock` (CapsLock) and `Mod2` (NumLock) are ignored unless explicitly bound;
/// exact matches take precedence over lock-ignoring matches.
#[derive(Debug)]
pub struct KeyMatcher<A> {
    bindings: Bindings<A>,
    consumed_presses: BTreeSet<u32>,
}

impl<A> Default for KeyMatcher<A> {
    fn default() -> Self {
        Self {
            bindings: BTreeMap::new(),
            consumed_presses: BTreeSet::new(),
        }
    }
}

impl<A> KeyMatcher<A> {
    pub fn new(bindings: impl IntoIterator<Item = (KeyCombo, Vec<A>)>) -> Self {
        let mut matcher = Self::default();
        matcher.replace_bindings(bindings);
        matcher
    }

    /// Atomically replace bindings while keeping consumed release tracking for held keys.
    pub fn replace_bindings(&mut self, bindings: impl IntoIterator<Item = (KeyCombo, Vec<A>)>) {
        let mut next: Bindings<A> = BTreeMap::new();
        for (combo, actions) in bindings {
            let canonical = canonical_keysym_name(&combo.keysym);
            let key = if canonical == combo.keysym {
                combo.keysym
            } else {
                canonical.to_owned()
            };
            let entries = next.entry(key).or_default();
            if let Some((_, existing)) = entries.iter_mut().find(|(m, _)| *m == combo.modifiers) {
                existing.extend(actions);
            } else {
                entries.push((combo.modifiers, actions));
            }
        }
        self.bindings = next;
    }

    /// Swap in prebuilt bindings while keeping consumed release tracking for held keys.
    pub fn replace_from(&mut self, next: Self) {
        self.bindings = next.bindings;
    }

    /// Decide whether to forward or consume a key press or repeat event.
    pub fn on_press(
        &mut self,
        keycode: u32,
        modifiers: Modifiers,
        keysym: &str,
        is_repeat: bool,
    ) -> KeyDecision<&A> {
        self.on_press_if(keycode, modifiers, keysym, is_repeat, |_| true)
    }

    /// Consume a matching press only when at least one bound action satisfies `predicate`.
    pub fn on_press_if(
        &mut self,
        keycode: u32,
        modifiers: Modifiers,
        keysym: &str,
        is_repeat: bool,
        predicate: impl FnMut(&A) -> bool,
    ) -> KeyDecision<&A> {
        if is_repeat {
            return if self.consumed_presses.contains(&keycode) {
                KeyDecision::ConsumeSilent
            } else {
                KeyDecision::Forward
            };
        }
        if let Some(actions) = Self::lookup(&self.bindings, modifiers, keysym, predicate) {
            self.consumed_presses.insert(keycode);
            return KeyDecision::Consume(actions.iter().collect());
        }
        // Clear stale state if a prior release for this keycode was missed.
        self.consumed_presses.remove(&keycode);
        KeyDecision::Forward
    }

    /// Consume the release of a previously consumed press even if modifiers changed first.
    pub fn on_release(&mut self, keycode: u32) -> bool {
        self.consumed_presses.remove(&keycode)
    }

    /// Clear tracked consumed presses on focus loss so no keycode stays stuck.
    pub fn on_focus_lost(&mut self) {
        self.consumed_presses.clear();
    }

    fn lookup<'a>(
        b: &'a Bindings<A>,
        m: Modifiers,
        key: &str,
        mut predicate: impl FnMut(&A) -> bool,
    ) -> Option<&'a [A]> {
        let entries = b.get(canonical_keysym_name(key))?;
        [
            m,
            m.without(Modifiers::MOD2),
            m.without(Modifiers::LOCK),
            m.without(Modifiers::LOCK | Modifiers::MOD2),
        ]
        .into_iter()
        .find_map(|c| {
            entries
                .iter()
                .find(|(m, a)| *m == c && a.iter().any(&mut predicate))
                .map(|(_, a)| a.as_slice())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::KeyDecision::{Consume, ConsumeSilent, Forward};
    use super::{KeyCombo, KeyMatcher, Modifier, Modifiers as M};

    type Matcher = KeyMatcher<&'static str>;

    fn matcher(items: impl IntoIterator<Item = (M, &'static str, Vec<&'static str>)>) -> Matcher {
        KeyMatcher::new(items.into_iter().map(|(m, k, a)| (KeyCombo::new(m, k), a)))
    }

    #[test]
    fn bound_press_repeat_and_release_track_by_keycode() {
        let mods = M::from_modifiers([Modifier::Control, Modifier::Mod1]);
        let mut m = matcher([(mods, "Return", vec!["term", "log"])]);
        let expected = Consume(vec![&"term", &"log"]);
        assert_eq!(m.on_press(36, mods, "Return", false), expected);
        assert_eq!(m.on_press(36, mods, "Return", true), ConsumeSilent);
        assert!(m.on_release(36)); // Consumed by keycode regardless of modifier changes.
        assert!(!m.on_release(36));
    }

    #[test]
    fn unbound_and_missed_release_forward_cleanly() {
        let s = M::MOD4;
        let mut m = matcher([(s, "Return", vec!["spawn"])]);
        assert_eq!(m.on_press(38, M::EMPTY, "a", false), Forward);
        assert_eq!(m.on_press(38, M::EMPTY, "a", true), Forward);
        assert!(!m.on_release(38));
        assert_eq!(m.on_press(36, s, "Return", false), Consume(vec![&"spawn"]));
        assert_eq!(m.on_press(36, M::EMPTY, "Return", false), Forward);
        assert!(!m.on_release(36));
    }

    #[test]
    fn focus_loss_clears_consumed_presses_and_blocks_stale_repeat() {
        let mut m = matcher([(M::MOD4, "h", vec!["left"])]);
        assert_eq!(m.on_press(43, M::MOD4, "h", false), Consume(vec![&"left"]));
        m.on_focus_lost();
        assert_eq!(m.on_press(43, M::MOD4, "h", true), Forward);
        assert!(!m.on_release(43));
    }

    #[test]
    fn lock_and_mod2_ignored_unless_explicitly_bound() {
        let (c, l, n, s) = (M::CONTROL, M::LOCK, M::MOD2, M::SHIFT);
        let mut m = matcher([
            (c, "h", vec!["plain"]),
            (c | l, "h", vec!["locked"]),
            (c | n, "j", vec!["numlocked"]),
        ]);
        for (code, mods, key, want) in [
            (1, c | n, "h", Consume(vec![&"plain"])),
            (2, c | l | n, "h", Consume(vec![&"locked"])),
            (3, c, "j", Forward),
            (4, c | n, "j", Consume(vec![&"numlocked"])),
            (5, c | s, "h", Forward),
        ] {
            assert_eq!(m.on_press(code, mods, key, false), want);
        }
    }

    #[test]
    fn replace_bindings_keeps_in_flight_release_and_merges_duplicates() {
        let s = M::MOD4;
        let mut m = matcher([(s, "Return", vec!["old"])]);
        assert_eq!(m.on_press(36, s, "Return", false), Consume(vec![&"old"]));
        m.replace_bindings([
            (KeyCombo::new(s, "space"), vec!["a"]),
            (KeyCombo::new(s, "space"), vec!["b"]),
        ]);
        assert_eq!(m.on_press(36, s, "Return", true), ConsumeSilent);
        assert!(m.on_release(36));
        assert_eq!(m.on_press(36, s, "Return", false), Forward);
        assert_eq!(m.on_press(65, s, "space", false), Consume(vec![&"a", &"b"]));
        m.replace_from(matcher([(s, "n", vec!["next"])]));
        assert!(m.on_release(65));
        assert_eq!(m.on_press(65, s, "space", false), Forward);
        assert_eq!(m.on_press(57, s, "n", false), Consume(vec![&"next"]));
    }

    #[test]
    fn aliases_normalize_on_bind_lookup_and_merge() {
        let s = M::MOD4;
        let pairs = [
            ("quoteright", "apostrophe"),
            ("quoteleft", "grave"),
            ("Page_Up", "Prior"),
            ("Page_Down", "Next"),
            ("KP_Page_Up", "KP_Prior"),
            ("KP_Page_Down", "KP_Next"),
            ("KP_BackTab", "hpKP_BackTab"),
        ];
        for (idx, (alias, canonical)) in pairs.into_iter().enumerate() {
            let code = u32::try_from(idx + 1).unwrap_or(0);
            let combo = KeyCombo::new(s, alias);
            assert_eq!(combo.keysym, canonical);
            let mut m = KeyMatcher::new([(combo, vec!["hit"])]);
            assert_eq!(m.on_press(code, s, canonical, false), Consume(vec![&"hit"]));
            assert!(m.on_release(code));
            assert_eq!(m.on_press(code, s, alias, false), Consume(vec![&"hit"]));
        }
        // Direct struct literals skip KeyCombo::new, so replace_bindings must normalize too.
        let mut m = KeyMatcher::new([
            (
                KeyCombo {
                    modifiers: s,
                    keysym: "Prior".into(),
                },
                vec!["a"],
            ),
            (
                KeyCombo {
                    modifiers: s,
                    keysym: "Page_Up".into(),
                },
                vec!["b"],
            ),
            (
                KeyCombo {
                    modifiers: s,
                    keysym: "KP_BackTab".into(),
                },
                vec!["tab"],
            ),
        ]);
        assert_eq!(
            m.on_press(10, s, "Page_Up", false),
            Consume(vec![&"a", &"b"])
        );
        assert_eq!(
            m.on_press(11, s, "hpKP_BackTab", false),
            Consume(vec![&"tab"])
        );
    }

    #[test]
    fn predicate_forwards_without_consuming_when_no_action_matches_layout() {
        use super::KeyAction;
        use crate::command::Target;

        let step = KeyAction::Command {
            target: Target::Layout {
                group: None,
                layout: None,
            },
            name: "left".into(),
            args: vec![],
            when_layouts: vec!["columns".into()],
        };
        let mut m = KeyMatcher::new([(KeyCombo::new(M::MOD4, "h"), vec![step.clone()])]);
        assert_eq!(
            m.on_press_if(43, M::MOD4, "h", false, |a| a.matches_layout(Some("max"))),
            Forward
        );
        assert!(!m.on_release(43));
        assert_eq!(
            m.on_press_if(43, M::MOD4, "h", false, |a| a.matches_layout(None)),
            Forward
        );
        assert_eq!(
            m.on_press_if(43, M::MOD4, "h", false, |a| a
                .matches_layout(Some("columns"))),
            Consume(vec![&step])
        );
        assert!(m.on_release(43));

        // A lock-specific binding that fails when.layout falls back to the lock-ignoring one.
        let max_step = KeyAction::Command {
            target: Target::Root,
            name: "next_layout".into(),
            args: vec![],
            when_layouts: vec!["max".into()],
        };
        let mut m = KeyMatcher::new([
            (KeyCombo::new(M::MOD4 | M::LOCK, "h"), vec![step.clone()]),
            (KeyCombo::new(M::MOD4, "h"), vec![max_step.clone()]),
        ]);
        assert_eq!(
            m.on_press_if(43, M::MOD4 | M::LOCK, "h", false, |a| a
                .matches_layout(Some("max"))),
            Consume(vec![&max_step])
        );
        assert!(m.on_release(43));
        assert_eq!(
            m.on_press_if(43, M::MOD4 | M::LOCK, "h", false, |a| a
                .matches_layout(Some("columns"))),
            Consume(vec![&step])
        );
        assert!(m.on_release(43));
    }
}

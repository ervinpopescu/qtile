use serde::de::{DeserializeOwned, Error, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::marker::PhantomData;
use std::{fmt, fs};

pub const BASE: &str = "621e266cf0440fee2d7ceb4e52ae6f59fe26924d";
pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
type Descriptor = Map<String, Value>;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields, bound(deserialize = "T: Deserialize<'de>"))]
pub struct Contract<T> {
    schema: u32,
    baseline: String,
    #[serde(deserialize_with = "unique")]
    pub items: BTreeMap<String, T>,
}

impl<T: DeserializeOwned> Contract<T> {
    pub fn new() -> Self {
        Self {
            schema: 1,
            baseline: BASE.into(),
            items: BTreeMap::new(),
        }
    }

    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let contract: Self = serde_json::from_slice(bytes)?;
        if contract.schema != 1 || contract.baseline != BASE {
            return Err(format!("expected schema 1 and baseline {BASE}").into());
        }
        Ok(contract)
    }
}

// A normal map silently replaces an earlier result with the same ID.
fn unique<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    input: D,
) -> std::result::Result<BTreeMap<String, T>, D::Error> {
    struct Items<T>(PhantomData<T>);
    impl<'de, T: Deserialize<'de>> Visitor<'de> for Items<T> {
        type Value = BTreeMap<String, T>;

        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("unique contract IDs")
        }

        fn visit_map<A: MapAccess<'de>>(
            self,
            mut map: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            let mut items = BTreeMap::new();
            while let Some(id) = map.next_key::<String>()? {
                if id.trim().is_empty() || items.contains_key(&id) {
                    return Err(A::Error::custom(format!("empty or duplicate ID: {id}")));
                }
                items.insert(id, map.next_value()?);
            }
            Ok(items)
        }
    }
    input.deserialize_map(Items(PhantomData))
}

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Passed,
    Open,
    Deviation,
    NotCovered,
}

#[derive(Serialize, Deserialize, PartialEq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Suite {
    Surface,
    Behavior,
    Widget,
    Protocol,
    Extra,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Outcome {
    pub suite: Suite,
    pub status: Status,
    pub reason: String,
    pub source: String,
}

pub fn dump() -> Result<Contract<Descriptor>> {
    let mut contract = Contract::new();
    let layouts = ["Max", "Columns"];
    for layout in layouts {
        contract
            .items
            .insert(format!("layout:{layout}"), Map::new());
    }
    use qtile_core::command::{ArgKind, DefaultValue, ObjectKind, registry};
    for spec in registry() {
        let mut arguments = Vec::with_capacity(spec.args.len());
        for arg in spec.args {
            let kind = match arg.kind {
                ArgKind::VarArgs => "var_positional",
                ArgKind::VarKwargs => "var_keyword",
                _ => "positional_or_keyword",
            };
            let mut field = Map::from_iter([
                ("name".into(), arg.name.into()),
                ("kind".into(), kind.into()),
            ]);
            if !matches!(arg.kind, ArgKind::VarArgs | ArgKind::VarKwargs) {
                match arg.default {
                    DefaultValue::None => {}
                    DefaultValue::Null => {
                        field.insert("default".into(), serde_json::json!({"value": null}));
                    }
                    DefaultValue::Bool(b) => {
                        field.insert("default".into(), serde_json::json!({"value": b}));
                    }
                }
            }
            if let Some(annotation) = arg.annotation {
                field.insert("annotation".into(), annotation.into());
            }
            arguments.push(Value::Object(field));
        }
        let descriptor = Map::from_iter([
            ("arguments".into(), Value::Array(arguments)),
            ("async".into(), Value::Bool(false)),
            (
                "returns".into(),
                spec.returns.map_or(Value::Null, Value::from),
            ),
        ]);
        match (spec.object, spec.layout) {
            (ObjectKind::Core, _) => {
                contract
                    .items
                    .insert(format!("command:core.{}", spec.name), descriptor);
            }
            (ObjectKind::Root, _) => {
                contract
                    .items
                    .insert(format!("command:root.{}", spec.name), descriptor);
            }
            (ObjectKind::Group, _) => {
                contract
                    .items
                    .insert(format!("command:group.{}", spec.name), descriptor);
            }
            (ObjectKind::Window, _) => {
                contract
                    .items
                    .insert(format!("command:window.{}", spec.name), descriptor);
            }
            (ObjectKind::Screen, _) => {
                contract
                    .items
                    .insert(format!("command:screen.{}", spec.name), descriptor);
            }
            (ObjectKind::Layout, Some(layout)) => {
                contract
                    .items
                    .insert(format!("command:layout.{layout}.{}", spec.name), descriptor);
            }
            (ObjectKind::Layout, None) => {
                for layout in layouts {
                    contract.items.insert(
                        format!("command:layout.{layout}.{}", spec.name),
                        descriptor.clone(),
                    );
                }
            }
        }
    }
    for (owner, defaults) in [
        (
            "layout.max.Max",
            serde_json::to_value(qtile_config::Max::default())?,
        ),
        (
            "layout.columns.Columns",
            serde_json::to_value(qtile_config::Columns::default())?,
        ),
        (
            "backend.wayland.inputs.InputConfig",
            serde_json::to_value(qtile_config::InputConfig::default())?,
        ),
    ] {
        for (key, value) in defaults.as_object().ok_or("expected option object")? {
            contract.items.insert(
                format!("option:libqtile.{owner}.{key}"),
                Map::from_iter([("default".into(), serde_json::json!({"value": value}))]),
            );
        }
    }
    Ok(contract)
}

fn semantics(mut row: Descriptor) -> Descriptor {
    // Implementation names and source locations are evidence, not behavior.
    for key in ["source", "line", "owner", "method", "expression"] {
        row.remove(key);
    }
    row
}

pub fn compare(mut actual: Contract<Descriptor>) -> Result<Contract<Outcome>> {
    let reference = Contract::<Descriptor>::parse(&fs::read("contracts/surface.json")?)?;
    if reference.items.is_empty() {
        return Err("empty reference surface".into());
    }
    let mut results = Contract::new();
    for (id, row) in reference.items {
        let file = row
            .get("source")
            .and_then(Value::as_str)
            .ok_or("missing source")?;
        let line = row
            .get("line")
            .and_then(Value::as_u64)
            .ok_or("missing line")?;
        let source = format!("{file}:{line}");
        let (status, reason) = if let Some(reason) = row.get("unresolved").and_then(Value::as_str) {
            (Status::Open, reason.to_owned())
        } else if let Some(found) = actual.items.remove(&id) {
            if semantics(row) == semantics(found) {
                (Status::Passed, "matches".into())
            } else {
                (Status::Open, "descriptor differs".into())
            }
        } else {
            (Status::Open, "not registered".into())
        };
        results.items.insert(
            id,
            Outcome {
                suite: Suite::Surface,
                status,
                reason,
                source,
            },
        );
    }
    Ok(results)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Deviation {
    kind: String,
    reason: String,
}

pub fn apply_deviations(results: &mut Contract<Outcome>) -> Result<()> {
    let rules: BTreeMap<String, Deviation> =
        toml::from_str(&fs::read_to_string("contracts/deviations.toml")?)?;
    // Only the full report can validate IDs across all suites.
    let surface_only = results.items.values().all(|r| r.suite == Suite::Surface);
    let protocol_only = results.items.values().all(|r| r.suite == Suite::Protocol);
    for (id, rule) in rules {
        if surface_only
            && (id.starts_with("test/") || id.starts_with("extra:") || id.starts_with("protocol:"))
        {
            continue;
        }
        if protocol_only && !id.starts_with("protocol:") {
            continue;
        }
        let row = results
            .items
            .get_mut(&id)
            .ok_or_else(|| format!("unknown deviation: {id}"))?;
        if row.status == Status::Passed {
            return Err(format!("stale deviation: {id}").into());
        }
        if rule.reason.trim().is_empty()
            || !matches!(
                rule.kind.as_str(),
                "replaced" | "not_applicable" | "baseline_fault" | "later_phase"
            )
        {
            return Err(format!("invalid deviation: {id}").into());
        }
        row.status = Status::Deviation;
        row.reason = format!("{}: {}", rule.kind, rule.reason);
    }
    Ok(())
}

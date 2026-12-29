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
    contract.items.insert("layout:Max".into(), Map::new());
    contract.items.insert("layout:Columns".into(), Map::new());
    use qtile_core::layout::{COLUMNS_COMMANDS, MAX_COMMANDS};
    for (layout, name) in MAX_COMMANDS
        .map(|(name, _)| ("Max", name))
        .into_iter()
        .chain(COLUMNS_COMMANDS.map(|(name, _)| ("Columns", name)))
    {
        let args = serde_json::json!({"arguments":[],"async":false,"returns":null});
        contract.items.insert(
            format!("command:layout.{layout}.{name}"),
            serde_json::from_value(args)?,
        );
    }
    use qtile_core::command::{ToGroup, ToScreen};
    let screen = ToScreen::default();
    let group = ToGroup::default();
    let arg = |name: &str, value: Value, annotation: Option<&str>| {
        let mut field = Map::from_iter([
            ("name".into(), name.into()),
            ("default".into(), serde_json::json!({"value":value})),
            ("kind".into(), "positional_or_keyword".into()),
        ]);
        if let Some(kind) = annotation {
            field.insert("annotation".into(), kind.into());
        }
        field
    };
    contract.items.insert("command:group.toscreen".into(), serde_json::from_value(serde_json::json!({
        "arguments":[arg("screen",screen.screen.into(),None), arg("toggle",screen.toggle.into(),None)],
        "async":false,"returns":null
    }))?);
    contract.items.insert("command:window.togroup".into(), serde_json::from_value(serde_json::json!({
        "arguments":[arg("group_name",group.group_name.into(),Some("str | None")),
            arg("switch_group",group.switch_group.into(),Some("bool")),arg("toggle",group.toggle.into(),Some("bool"))],
        "async":false,"returns":"None"
    }))?);
    for (owner, defaults) in [
        (
            "max.Max",
            serde_json::to_value(qtile_config::Max::default())?,
        ),
        (
            "columns.Columns",
            serde_json::to_value(qtile_config::Columns::default())?,
        ),
    ] {
        for (key, value) in defaults.as_object().ok_or("expected layout options")? {
            contract.items.insert(
                format!("option:libqtile.layout.{owner}.{key}"),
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
    // Only the full report can validate test and extra IDs.
    let surface_only = results.items.values().all(|r| r.suite == Suite::Surface);
    for (id, rule) in rules {
        if surface_only && (id.starts_with("test/") || id.starts_with("extra:")) {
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

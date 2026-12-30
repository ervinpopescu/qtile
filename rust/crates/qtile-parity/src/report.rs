use crate::surface::{self, BASE, Contract, Outcome, Result, Status, Suite};
use crate::{protocol, replay};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;
use std::fs;
use std::io::{self, Read};
use std::process::Command;

const JSON: &str = "contracts/results.json";
const REPORT: &str = "PARITY.md";
const EXTRAS: [&str; 4] = [
    "Rectangle decorations",
    "Power line decorations",
    "Conditional border width",
    "Close window confirmation popup",
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Case {
    source: String,
    line: u32,
    recorded: bool,
    reason: Option<String>,
    limitation: Option<String>,
}

pub fn traces() -> Result<BTreeSet<String>> {
    let mut nodes = BTreeSet::new();
    for file in fs::read_dir("contracts/behavior")? {
        let trace = fs::read_to_string(file?.path())?;
        let mut lines = trace.lines();
        let data: serde_json::Value = serde_json::from_str(lines.next().ok_or("empty trace")?)?;
        let node = data
            .get("node")
            .and_then(|n| n.as_str())
            .ok_or("missing trace ID")?;
        if data.get("schema").and_then(|v| v.as_u64()) != Some(1)
            || data.get("baseline").and_then(|v| v.as_str()) != Some(BASE)
            || !nodes.insert(node.to_owned())
        {
            return Err(format!("invalid or duplicate trace: {node}").into());
        }
        if let Some(case) = replay::case(node) {
            let spec: toml::Table = toml::from_str(&fs::read_to_string("contracts/pilot.toml")?)?;
            let name = case.split_once('[').ok_or("bad pilot node")?.0;
            let steps = spec.get("steps").and_then(|s| s.get(name));
            let n = steps
                .and_then(toml::Value::as_integer)
                .ok_or("no step count")?;
            replay::verify(&data, lines, usize::try_from(n)?)?;
        }
    }
    Ok(nodes)
}

fn collect() -> Result<Contract<Outcome>> {
    let mut results = surface::compare(surface::dump()?)?;
    let inventory = Contract::<Case>::parse(&fs::read("contracts/inventory.json")?)?;
    let mut recorded = traces()?;
    if inventory.items.is_empty() {
        return Err("empty test inventory".into());
    }
    for (id, case) in inventory.items {
        if case.recorded != recorded.remove(&id) || !id.starts_with("test/") {
            return Err(format!("inconsistent trace inventory: {id}").into());
        }
        let (status, reason) = match (case.recorded, case.reason) {
            (false, Some(reason)) if !reason.trim().is_empty() => (Status::NotCovered, reason),
            (true, None) if replay::case(&id).is_some() => (
                Status::Passed,
                format!("Wayland replay; {}", case.limitation.unwrap_or_default()),
            ),
            (true, None) => {
                let mut reason = String::from("Recorded, not replayed");
                if let Some(limit) = case.limitation {
                    write!(reason, "; {limit}")?;
                }
                (Status::Open, reason)
            }
            _ => return Err(format!("invalid skip reason: {id}").into()),
        };
        let suite = if case.source.starts_with("test/widgets/") {
            Suite::Widget
        } else if case.source.starts_with("test/backend/wayland/") {
            Suite::Protocol
        } else {
            Suite::Behavior
        };
        let source = format!("{}:{}", case.source, case.line);
        results.items.insert(
            id,
            Outcome {
                suite,
                status,
                reason,
                source,
            },
        );
    }
    if let Some(id) = recorded.first() {
        return Err(format!("unknown trace: {id}").into());
    }
    for (id, spec) in protocol::load()?.items {
        let (status, reason) = match spec.version {
            Some(ver) => (
                Status::Open,
                match spec.note {
                    Some(note) => format!("baseline global v{ver}; {note}"),
                    None => format!("baseline global v{ver}; not yet verified"),
                },
            ),
            None => (
                Status::NotCovered,
                spec.note
                    .unwrap_or_else(|| "conditional global absent in headless Pixman".into()),
            ),
        };
        results.items.insert(
            id,
            Outcome {
                suite: Suite::Protocol,
                status,
                reason,
                source: spec.source,
            },
        );
    }
    for extra in EXTRAS {
        results.items.insert(
            format!("extra:{extra}"),
            Outcome {
                suite: Suite::Extra,
                status: Status::Open,
                reason: "Separate acceptance check required".into(),
                source: "Design section 7.4".into(),
            },
        );
    }
    surface::apply_deviations(&mut results)?;
    Ok(results)
}

fn progress(base: &Contract<Outcome>, now: &Contract<Outcome>) -> Result<()> {
    if base.items.is_empty() {
        return Err("empty previous report".into());
    }
    for (id, before) in &base.items {
        let after = now
            .items
            .get(id)
            .ok_or_else(|| format!("dropped ID: {id}"))?;
        if before.status == Status::Passed && after.status != Status::Passed {
            return Err(format!("lost pass: {id}: {}", after.reason).into());
        }
    }
    Ok(())
}

fn markdown(data: &Contract<Outcome>) -> Result<String> {
    let mut text = format!(
        "# Wayland parity\n\nBaseline: `{BASE}`. [All IDs, reasons and sources]({JSON}).\n\n\
        A recording is not a pass. The widget suite is not built; its count is test candidates\n\
        from `test/widgets/`. Protocol tracks `test/backend/wayland/` candidates alongside\n\
        baseline globals from `contracts/protocols.json`. Other collected tests are behavior candidates.\n\n\
        | Suite | Total | Passed | Open | Deviation | Not covered |\n\
        | --- | ---: | ---: | ---: | ---: | ---: |\n"
    );
    for suite in [
        Suite::Surface,
        Suite::Behavior,
        Suite::Widget,
        Suite::Protocol,
        Suite::Extra,
    ] {
        let rows = data.items.values().filter(|row| row.suite == suite);
        let count = |status| rows.clone().filter(|row| row.status == status).count();
        writeln!(
            text,
            "| {suite:?} | {} | {} | {} | {} | {} |",
            rows.clone().count(),
            count(Status::Passed),
            count(Status::Open),
            count(Status::Deviation),
            count(Status::NotCovered)
        )?;
    }
    text.push_str("\n## Why items remain\n\nCount, reason and one example source:\n\n");
    let mut reasons = BTreeMap::new();
    for row in data
        .items
        .values()
        .filter(|row| row.status != Status::Passed && row.suite != Suite::Extra)
    {
        reasons.entry(&row.reason).or_insert((0, &row.source)).0 += 1;
    }
    for (reason, (count, source)) in reasons {
        writeln!(text, "- {count}: {reason} (`{source}`)")?;
    }
    text.push_str("\n## Extras outside the baseline\n\n");
    for extra in EXTRAS {
        writeln!(text, "- {extra}")?;
    }
    Ok(text)
}

pub fn run(args: &[String]) -> Result<()> {
    let data = collect()?;
    let json = serde_json::to_string_pretty(&data)? + "\n";
    let text = markdown(&data)?;
    if args == ["--write"] {
        fs::write(JSON, json)?;
        fs::write(REPORT, text)?;
        return Ok(());
    }
    if args == ["--check", "--base-stdin"] {
        let mut bytes = Vec::new();
        io::stdin().read_to_end(&mut bytes)?;
        progress(&Contract::parse(&bytes)?, &data)?;
    } else if args != ["--check"] {
        return Err("usage: report --write | --check [--base-stdin]".into());
    }
    for (path, expected) in [(JSON, json), (REPORT, text)] {
        if fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))? != expected {
            return Err(format!("stale {path}").into());
        }
    }
    if !Command::new("git")
        .args(["ls-files", "--error-unmatch", "--", JSON, REPORT])
        .output()?
        .status
        .success()
    {
        return Err("both report files must be tracked".into());
    }
    println!("Verified {} parity IDs at {BASE}", data.items.len());
    Ok(())
}

#[test]
fn never_trade_one_pass_for_another_or_drop_an_id() {
    use Status::*;
    let results = |rows: Vec<(&str, Status)>| {
        let mut data = Contract::new();
        for (id, status) in rows {
            let row = Outcome {
                suite: Suite::Surface,
                status,
                source: "x:1".into(),
                reason: "test".into(),
            };
            data.items.insert(id.to_string(), row);
        }
        data
    };
    let base = results(vec![("a", Passed), ("b", Open)]);
    for state in [Open, Deviation, NotCovered] {
        let now = results(vec![("a", state), ("b", Passed)]);
        assert!(progress(&base, &now).is_err());
    }
    assert!(progress(&base, &results(vec![("a", Passed)])).is_err());
    assert!(
        progress(
            &base,
            &results(vec![("a", Passed), ("b", Passed), ("c", Open)])
        )
        .is_ok()
    );
}

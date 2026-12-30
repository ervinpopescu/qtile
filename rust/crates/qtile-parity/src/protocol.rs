use crate::surface::{self, Contract, Outcome, Result, Status, Suite};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{self, Write};

const PROTOCOLS: &str = "contracts/protocols.json";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProtocolSpec {
    pub version: Option<u32>,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ActualGlobal {
    version: u32,
}

pub fn load() -> Result<Contract<ProtocolSpec>> {
    let contract = Contract::<ProtocolSpec>::parse(&fs::read(PROTOCOLS)?)?;
    if contract.items.is_empty() {
        return Err("empty protocol baseline".into());
    }
    for (id, spec) in &contract.items {
        if !id.starts_with("protocol:") || spec.version == Some(0) {
            return Err(format!("invalid baseline global: {id} {:?}", spec.version).into());
        }
    }
    Ok(contract)
}

fn compare(actual: Contract<ActualGlobal>) -> Result<Contract<Outcome>> {
    if actual.items.is_empty() {
        return Err("empty protocol capture".into());
    }
    for (id, entry) in &actual.items {
        if !id.starts_with("protocol:") || entry.version == 0 {
            return Err(format!("invalid actual global: {id} v{}", entry.version).into());
        }
    }
    let baseline = load()?;
    let mut results = Contract::new();
    for (id, spec) in baseline.items {
        let (status, reason) = match spec.version {
            Some(min) => match actual.items.get(&id) {
                Some(found) if found.version > min => {
                    let msg = format!("matches (higher version: v{} >= v{min})", found.version);
                    eprintln!(
                        "protocol upgrade: {id} v{} >= baseline v{min}",
                        found.version
                    );
                    (Status::Passed, msg)
                }
                Some(found) if found.version == min => (Status::Passed, format!("matches v{min}")),
                Some(found) => (
                    Status::Open,
                    format!("version too low: v{} < v{min}", found.version),
                ),
                None => (Status::Open, format!("missing global (baseline v{min})")),
            },
            None => match actual.items.get(&id) {
                Some(found) => {
                    eprintln!("protocol conditional present: {id} v{}", found.version);
                    (
                        Status::Passed,
                        format!("conditional global present: v{}", found.version),
                    )
                }
                None => (
                    Status::NotCovered,
                    spec.note
                        .unwrap_or_else(|| "conditional global absent in headless Pixman".into()),
                ),
            },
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
    surface::apply_deviations(&mut results)?;
    Ok(results)
}

pub fn run(path: &str) -> Result<()> {
    let actual = Contract::<ActualGlobal>::parse(&fs::read(path)?)?;
    let results = compare(actual)?;
    let json = serde_json::to_string(&results)?;
    writeln!(io::stdout().lock(), "{json}")?;
    let failures: Vec<_> = results
        .items
        .iter()
        .filter(|(_, row)| row.status == Status::Open)
        .map(|(id, row)| format!("{id}: {}", row.reason))
        .collect();
    if !failures.is_empty() {
        return Err(format!("protocol parity failed: {}", failures.join("; ")).into());
    }
    Ok(())
}

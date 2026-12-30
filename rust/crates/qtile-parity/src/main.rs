#![forbid(unsafe_code)]

mod drive;
mod protocol;
mod replay;
mod report;
mod surface;

use std::io::{self, Write};
use std::{env, fs};
use surface::{Contract, Result};

fn main() -> Result<()> {
    let args: Vec<_> = env::args().skip(1).collect();
    let json = match args.as_slice() {
        [cmd] if cmd == "dump" => serde_json::to_string(&surface::dump()?)?,
        [cmd, flag, path] if cmd == "compare" && flag == "--actual" => {
            let actual = Contract::parse(&fs::read(path)?)?;
            let mut results = surface::compare(actual)?;
            surface::apply_deviations(&mut results)?;
            serde_json::to_string(&results)?
        }
        [cmd, flag, path] if cmd == "protocol" && flag == "--actual" => {
            return protocol::run(path);
        }
        [cmd, rest @ ..] if cmd == "report" => return report::run(rest),
        [cmd, path] if cmd == "drive" => return drive::run(path),
        [cmd, flag, layout] if cmd == "replay" && flag == "--layout" => {
            return replay::run(layout);
        }
        _ => {
            return Err(
                "usage: qtile-parity dump | compare --actual FILE | protocol --actual FILE | report MODE | drive FILE | replay --layout max|columns"
                    .into(),
            );
        }
    };
    writeln!(io::stdout().lock(), "{json}")?;
    Ok(())
}

mod device;
#[path = "../../src/diagnostics.rs"]
mod diagnostics;
mod firmware;
#[path = "../../src/firmware_wire.rs"]
mod firmware_wire;
mod gip;
mod profile_io;
mod protocol;
mod usb_input;

use std::io::{self, Write};

use anyhow::{Context, Result, bail, ensure};
use elite_profiles::{EditRequest, MAX_REQUEST_BYTES, plan};
use serde::{Serialize, de::DeserializeOwned};

use device::{Startup, Usb};
use profile_io::ProfileDevice;

fn decode<T: DeserializeOwned>(payload: &str) -> Result<T> {
    ensure!(
        !payload.is_empty() && payload.len() <= MAX_REQUEST_BYTES,
        "неверный размер запроса"
    );
    serde_json::from_str(payload).context("неверный формат запроса")
}

fn output(mut writer: impl Write, result: &impl Serialize) -> Result<()> {
    serde_json::to_writer(&mut writer, result)?;
    writer.write_all(b"\n")?;
    writer.flush()?;
    Ok(())
}

fn run<D: ProfileDevice>(
    args: &[String],
    writer: impl Write,
    open: impl FnOnce(Startup) -> Result<D>,
) -> Result<()> {
    match args {
        [command] if command == "read" => {
            output(writer, &profile_io::read(open(Startup::EarlyInit)?)?)
        }
        [command, payload] if command == "preview" => {
            let request = decode::<EditRequest>(payload)?;
            output(writer, &plan(&request)?.preview)
        }
        [command, payload] if command == "apply" => {
            let request = decode(payload).map_err(profile_io::BeforeWrite)?;
            output(
                writer,
                &profile_io::apply(&request, || open(Startup::Listen))?,
            )
        }
        _ => bail!("команда помощника не поддерживается"),
    }
}

fn main() {
    let args: Result<Vec<_>> = std::env::args_os()
        .skip(1)
        .map(|arg| {
            arg.into_string()
                .map_err(|_| anyhow::anyhow!("неверный формат аргумента"))
        })
        .collect();
    let result = args.and_then(|args| match args.as_slice() {
        [command, socket] if command == "usb-input" => usb_input::run(socket),
        [command, payload] if command == "firmware" => {
            let request = decode(payload)?;
            output(
                io::BufWriter::new(io::stdout().lock()),
                &firmware::run(request)?,
            )
        }
        _ => run(&args, io::BufWriter::new(io::stdout().lock()), Usb::open),
    });
    if let Err(error) = result {
        if error.is::<profile_io::BeforeWrite>() {
            eprintln!("ELITE_BEFORE_WRITE: {error:#}");
            std::process::exit(78);
        }
        eprintln!("{error:#}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod transaction_tests;

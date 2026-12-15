//! The macstream client: pairs with a Mac running the host, then shows its screen in a window and
//! sends keyboard and mouse back. Sessions run on Windows; pairing and the host list work anywhere.

pub mod annexb;
pub mod cli;
pub mod data;
pub mod geometry;
pub mod held;
pub mod keymap;
pub mod pointer;
#[cfg(windows)]
mod win;

use anyhow::{Context, Result};
use macstream_net::store::{KnownHost, LookupError};

use crate::cli::{Cli, Command};
use crate::data::Data;

pub fn run(cli: Cli) -> Result<()> {
    let data = Data::open(cli.data_dir)?;
    match cli.command {
        Command::Pair { address, pin } => pair(&data, &address, &pin),
        Command::Hosts => {
            let hosts = data.known_hosts()?;
            if hosts.list().is_empty() {
                println!("No paired hosts. Pair with: macstream pair <address> <pin>");
            }
            for host in hosts.list() {
                println!(
                    "{}  {}  {}",
                    host.name,
                    host.address,
                    host.fingerprint.short()
                );
            }
            Ok(())
        }
        Command::Connect { host } => {
            let known = match data.known_hosts()?.find(&host) {
                Ok(known) => known.clone(),
                Err(error @ LookupError::NotFound(_)) => {
                    anyhow::bail!("{error}; pair with: macstream pair {host} <pin>")
                }
                Err(error) => return Err(error.into()),
            };
            connect(&data, known)
        }
        Command::DecodeTest { file, codec, size } => {
            let codec = match codec {
                Some(codec) => codec.into(),
                None => cli::codec_from_extension(&file)
                    .with_context(|| format!("say the codec of {} with --codec", file.display()))?,
            };
            decode_test(&file, codec, (size.width, size.height))
        }
    }
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("macstream-net")
        .enable_all()
        .build()
        .context("could not start the network runtime")
}

fn pair(data: &Data, address: &str, pin: &[String]) -> Result<()> {
    // The Mac shows the PIN with a space, which a shell splits into two arguments.
    let pin: macstream_net::Pin = pin
        .concat()
        .parse()
        .context("the PIN is the six digits the Mac shows under \"Pair a Device\"")?;
    let identity = data.identity()?;
    let host = runtime()?
        .block_on(macstream_net::pair(
            &identity,
            address,
            &data::client_name(),
            &pin,
        ))
        .with_context(|| format!("could not pair with {address}"))?;
    data.known_hosts()?.add(host.clone())?;
    println!("Paired with {} ({}).", host.name, host.fingerprint.short());
    println!("Connect with: macstream connect {address}");
    Ok(())
}

#[cfg(windows)]
fn connect(data: &Data, host: KnownHost) -> Result<()> {
    win::connect(data, host, runtime()?)
}

#[cfg(not(windows))]
fn connect(_data: &Data, _host: KnownHost) -> Result<()> {
    anyhow::bail!("sessions run on Windows; this build can only pair and list hosts")
}

#[cfg(windows)]
fn decode_test(
    file: &std::path::Path,
    codec: macstream_proto::control::Codec,
    size: (u32, u32),
) -> Result<()> {
    win::decode_test(file, codec, size)
}

#[cfg(not(windows))]
fn decode_test(
    _file: &std::path::Path,
    _codec: macstream_proto::control::Codec,
    _size: (u32, u32),
) -> Result<()> {
    anyhow::bail!("decoding runs on Windows")
}

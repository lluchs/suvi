use std::fmt::Write;
use std::{fs::File, io::Read, path::Path};

use anyhow::{Context, Result};
use colored::Colorize;

pub fn init_addr2line(vmlinux: &Path) -> Result<addr2line::ObjectContext> {
    let mut f = File::open(vmlinux).context("could not open vmlinux file")?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf)?;
    let parsed = addr2line::object::read::File::parse(&*buf)?;
    Ok(addr2line::Context::new(&parsed)?)
}

pub fn print_frame(a2l: &addr2line::ObjectContext, addr: u64) -> String {
    let mut output = String::new();
    write!(output, "{} ", format!("0x{:x}", addr).blue()).unwrap();
    match a2l.find_frames(addr).skip_all_loads() {
        Ok(mut iter) => match iter.next() {
            Ok(Some(frame)) => {
                if let Some(function) = frame.function {
                    write!(output, "{}", function.demangle().unwrap().bright_green()).unwrap();
                } else {
                    write!(output, "??").unwrap();
                }
            }
            Ok(None) => {
                write!(output, "??").unwrap();
            }
            Err(err) => {
                write!(output, "<frame error: {}>", err).unwrap();
            }
        },
        Err(err) => {
            write!(output, "<frame error: {}>", err).unwrap();
        }
    }
    write!(output, " {} ", "at".bright_black()).unwrap();
    match a2l.find_location(addr) {
        Ok(Some(loc)) => {
            write!(
                output,
                "{}\n",
                format!(
                    "{file}:{line}:{column}",
                    file = loc.file.unwrap_or("?"),
                    line = loc.line.unwrap_or(0),
                    column = loc.column.unwrap_or(0)
                )
                .bright_black()
            )
            .unwrap();
        }
        Ok(None) => {
            write!(output, "?\n").unwrap();
        }
        Err(err) => {
            write!(output, "<location error: {}>\n", err).unwrap();
        }
    }

    output
}

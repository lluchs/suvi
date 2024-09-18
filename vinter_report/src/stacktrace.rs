use std::fmt::Write;
use std::{fs::File, io::Read, path::Path};

use anyhow::{Context, Result};

pub fn init_addr2line(vmlinux: &Path) -> Result<addr2line::ObjectContext> {
    let mut f = File::open(vmlinux).context("could not open vmlinux file")?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf)?;
    let parsed = addr2line::object::read::File::parse(&*buf)?;
    Ok(addr2line::Context::new(&parsed)?)
}

pub fn print_frame(a2l: &addr2line::ObjectContext, addr: u64) -> String {
    let mut output = String::new();
    write!(output, "0x{:x} ", addr).unwrap();
    match a2l.find_frames(addr).skip_all_loads() {
        Ok(mut iter) => match iter.next() {
            Ok(Some(frame)) => {
                if let Some(function) = frame.function {
                    write!(output, "{}", function.demangle().unwrap()).unwrap();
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
    write!(output, " at ").unwrap();
    match a2l.find_location(addr) {
        Ok(Some(loc)) => {
            write!(
                output,
                "{file}:{line}:{column}\n",
                file = loc.file.unwrap_or("?"),
                line = loc.line.unwrap_or(0),
                column = loc.column.unwrap_or(0)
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

#[macro_export]
macro_rules! get_kernel_stacktrace {
    ($metadata:expr; $a2l:expr; $output:expr; $padding:expr) => {
        if let Some(a2l) = &$a2l {
            if $metadata.in_kernel {
                write!(
                    $output,
                    "{}pc: {}",
                    $padding,
                    $crate::stacktrace::print_frame(a2l, $metadata.pc)
                )
                .unwrap();
                if !$metadata.kernel_stacktrace.is_empty() {
                    write!($output, "{}stack trace:\n", $padding).unwrap();
                    for (i, addr) in $metadata.kernel_stacktrace.iter().enumerate() {
                        write!(
                            $output,
                            "{}#{}: {}",
                            $padding,
                            i + 1,
                            $crate::stacktrace::print_frame(a2l, *addr)
                        )
                        .unwrap();
                    }
                }
            }
        }
    };
}

use super::concat_osstr;
use super::pipe::Pipe;
use crate::WorkDir;
use anyhow::{Context, Result};
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use vinter_common::config::VMConfig;
use vinter_common::trace::{QEMUBeginWhere, TcgPluginConfig, TraceOption};

const QEMU_BIN_DIR: &str = "qemu_bin";
const QEMU_SYSTEM_BIN: &str = "qemu-system-x86_64";

pub struct TraceVM {
    pipe: Pipe,
    process: Child,
    pipe_path: PathBuf,
    io_log_file: File,
}

fn relative_path(config_dir: &PathBuf, pathstring: &String) -> String {
    let path = Path::new(pathstring);
    if !path.is_absolute() {
        return config_dir
            .parent()
            .unwrap()
            .join(path)
            .to_str()
            .unwrap()
            .to_string();
    }
    return pathstring.to_string();
}

impl TraceVM {
    // NOTE: we don't need TestConfig here, because we only start the VM (independent of test conf)
    pub fn init(
        vm_config_path: &PathBuf,
        vm_config: &VMConfig,
        trace_config: &WorkDir,
    ) -> Result<Self> {
        let mut io_log_file =
            File::create(&trace_config.io_log_path()).context("Could not create io log file")?;
        let log_file =
            File::create(&trace_config.log_path()).context("Could not create log file")?;

        let qemu_path: PathBuf = [
            std::env::var_os("QEMU_BIN_DIR").unwrap_or(QEMU_BIN_DIR.into()),
            QEMU_SYSTEM_BIN.into(),
        ]
        .iter()
        .collect();
        let mut command = Command::new(&qemu_path);
        // add kernel, initrd
        command.args([
            "-kernel",
            relative_path(vm_config_path, &vm_config.vm.kernel).as_str(),
        ]);
        command.args([
            "-initrd",
            relative_path(vm_config_path, &vm_config.vm.initrd).as_str(),
        ]);

        // pipe interface
        command.arg("-serial");
        command.arg(concat_osstr("pipe:", &trace_config.pipe_path()));
        command.arg("-nographic");

        // add nvme drive, if required
        if vm_config.vm.run_on_nvme {
            command.arg("-drive");
            command.arg(concat_osstr(
                "format=raw,if=none,id=nvm,file=",
                &trace_config.nvme_image_path(),
            ));
            command.args(["-device", "nvme,serial=deadbeef,drive=nvm"]);
        }

        // add plugin information
        let pmem_trace_what =
            TraceOption::PmemWrite | TraceOption::PmemFence | TraceOption::PmemFlush;
        let nvme_trace_what = TraceOption::NvmeWrite | TraceOption::NvmeFlush;
        // Begin trace after hypercall
        let mut begin_where = QEMUBeginWhere::none();
        begin_where.enable(TraceOption::Hypercall).unwrap();
        let plugin_config = TcgPluginConfig {
            pmem_start: vm_config.vm.pmem_start,
            pmem_len: vm_config.vm.pmem_len,
            pmem_base_image_path: vm_config
                .vm
                .run_on_pmem
                .then(|| trace_config.pmem_image_path()),
            //trace_what: match trace_config.trace_type {
            trace_what: {
                //    TraceType::Analyse => {
                let mut opts = TraceOption::Hypercall.into();
                if vm_config.vm.run_on_pmem {
                    opts |= pmem_trace_what;
                }
                if vm_config.vm.run_on_nvme {
                    opts |= nvme_trace_what;
                }
                opts
                //    },
                //    TraceType::PostSuccess => {
                //        let mut opts = TraceOption::Checkpoint.into();
                //        if vm_config.vm.run_on_pmem { opts |= TraceOption::PmemRead; }
                //        if vm_config.vm.run_on_nvme { opts |= TraceOption::NvmeRead; }
                //        opts
                //    },
                //    TraceType::PostFailure { .. } => EnumSet::empty(),
            },
            begin_where,
            out_trace_file: trace_config.trace_path(),
            save_pmem_to_file: true,
            trace_pipe: trace_config.pipe_path(),
        };
        command.arg("-plugin");
        command.arg(
            plugin_config.to_qemu_plugin_arg_string(
                &std::env::var("QEMU_VINTER_PLUGIN")
                    .unwrap_or("target/release/libvinter_plugin.so".into()),
            ),
        );

        // add free-form qemu args
        command.args(vm_config.vm.qemu_args.clone());

        command.stdout(io_log_file.try_clone()?);
        command.stderr(io_log_file.try_clone()?);

        writeln!(io_log_file, "== Start QEMU VM").unwrap_or(());
        writeln!(io_log_file, "{:?}", command).unwrap_or(());

        let child = command.spawn().expect("Could not start qemu vm");

        // TODO lower?
        std::thread::sleep(std::time::Duration::from_millis(2000));
        let mut pipe = Pipe::open(&trace_config.pipe_path(), BufWriter::new(log_file))
            .expect("Could not open control pipe");

        writeln!(
            io_log_file,
            "Pipes opened, Path: {:?}",
            trace_config.pipe_path()
        )
        .unwrap_or(());

        pipe.wait_for(b"can't access tty; job control turned off")
            .unwrap_or_else(|_| {
                panic!(
                    "Pipe {:?} did not receive expected startup message, aborting...",
                    trace_config.pipe_path()
                );
            });

        writeln!(io_log_file, "VM ready").unwrap_or(());

        return Ok(Self {
            pipe,
            process: child,
            pipe_path: trace_config.pipe_path(),
            io_log_file,
        });
    }

    pub fn teardown(&mut self) -> bool {
        let variants = [
            b"HYPERCALL SUCCESS".as_slice(),
            b"HYPERCALL FAIL".as_slice(),
        ];

        let res = self.pipe.wait_for_any(&variants);

        let success = match res {
            Ok(code) => code == 0,
            Err(err) => {
                writeln!(
                    self.io_log_file,
                    "Pipe {:?} received error: {:?}, continuing...",
                    self.pipe_path, err
                )
                .unwrap_or(());
                false
            }
        };
        writeln!(
            self.io_log_file,
            "== Tracing finished {}, stopping QEMU",
            if success {
                "successfully"
            } else {
                "with error"
            }
        )
        .unwrap_or(());
        // make sure we collected all output
        // send SIGTERM for qemu to terminate gracefully
        unsafe {
            libc::kill(self.process.id() as i32, libc::SIGTERM);
        }

        self.process.wait().expect("Could not collect qemu");

        writeln!(self.io_log_file, "== Exit QEMU VM").unwrap_or(());

        return success;
    }

    pub fn send(&mut self, text: &str) -> Result<(), io::Error> {
        writeln!(self.io_log_file, "== sh command: {}", text).unwrap_or(());
        self.pipe.send(text)
    }
}

use crate::pipe::Pipe;
use crate::WorkDir;
use std::fs::File;
use std::io::{self, BufWriter};
use std::os::unix::io::{FromRawFd, IntoRawFd};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use vinter_common::config::Config;
use vinter_common::trace::{QEMUBeginWhere, TcgPluginConfig, TraceOption};
extern crate libc;

const QEMU_BIN_DIR: &str = "qemu_bin";
const QEMU_SYSTEM_BIN: &str = "qemu-system-x86_64";

pub struct TraceVM {
    pipe: Pipe,
    process: Child,
    is_json_output: bool,
    pipe_path: String,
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
        vm_config: &Config,
        trace_config: &WorkDir,
        is_json_output: bool,
    ) -> Self {
        if !is_json_output {
            println!("Create VM");
        }

        let io_log_file =
            File::create(&trace_config.io_log_path()).expect("Could not create io log file");
        let log_file = File::create(&trace_config.log_path()).expect("Could not create log file");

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
        command.args([
            "-serial",
            format!("pipe:{}", &trace_config.pipe_path()).as_str(),
        ]);
        command.arg("-nographic");

        // add nvme drive, if required
        if vm_config.vm.run_on_nvme {
            command.args([
                "-drive",
                format!(
                    "file={},format=raw,if=none,id=nvm",
                    trace_config.nvme_image_path()
                )
                .as_str(),
                "-device",
                "nvme,serial=deadbeef,drive=nvm",
            ]);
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
            is_json_output,
            trace_pipe: trace_config.pipe_path(),
        };
        command.args([
            "-plugin",
            plugin_config
                .to_qemu_plugin_arg_string(
                    &std::env::var("QEMU_VINTER_PLUGIN")
                        .unwrap_or("target/release/libvinter_plugin.so".into()),
                )
                .as_str(),
        ]);

        // add free-form qemu args
        command.args(vm_config.vm.qemu_args.clone());

        command.stderr(unsafe { Stdio::from_raw_fd(io_log_file.into_raw_fd()) });

        if !is_json_output {
            println!("== Start QEMU VM");
            println!("{:?}", command);
        } else {
            command.stdout(Stdio::null());
        }

        let child = command.spawn().expect("Could not start qemu vm");

        // TODO lower?
        std::thread::sleep(std::time::Duration::from_millis(2000));
        let mut pipe = Pipe::open(&trace_config.pipe_path(), BufWriter::new(log_file))
            .expect("Could not open control pipe");

        if !is_json_output {
            println!("Pipes opened, Path: {}", trace_config.pipe_path());
        }

        pipe.wait_for(b"/bin/sh: can't access tty; job control turned off")
            .unwrap_or_else(|_| {
                panic!(
                    "Pipe {} did not receive expected startup message, aborting...",
                    trace_config.pipe_path()
                );
            });

        if !is_json_output {
            println!("VM ready");
        }

        return Self {
            pipe,
            process: child,
            is_json_output,
            pipe_path: trace_config.pipe_path(),
        };
    }

    pub fn teardown(&mut self) -> bool {
        let variants = [
            b"HYPERCALL SUCCESS".as_slice(),
            b"HYPERCALL FAIL".as_slice(),
        ];

        let res = self.pipe.wait_for_any(&variants);

        let success = if res.is_err() {
            if !self.is_json_output {
                println!(
                    "Pipe {} received error: {:?}, continuing...",
                    self.pipe_path,
                    res.as_ref().err().unwrap()
                );
            }
            false
        } else {
            res.unwrap() == 0
        };
        // make sure we collected all output
        // send SIGTERM for qemu to terminate gracefully
        unsafe {
            libc::kill(self.process.id() as i32, libc::SIGTERM);
        }

        self.process.wait().expect("Could not collect qemu");

        if !self.is_json_output {
            println!("== Exit QEMU VM");
        }

        return success;
    }

    pub fn send(&mut self, text: &str) -> Result<(), io::Error> {
        self.pipe.send(text)
    }
}

use std::path::PathBuf;

use vinter_common::config::{Config, Test};

use anyhow::{anyhow, Result};

use crate::pipe::Pipe;
use crate::vm::TraceVM;
use crate::WorkDir;

#[derive(Clone)]
pub enum TraceType {
    Trace,
    Recovery {
        pmem_img_path: Option<String>,
        nvme_img_path: Option<String>,
    },
}

pub fn trace_vm(
    work_dir_config: WorkDir,
    vm_config_path: &PathBuf,
    vm_config: Config,
    test_config: Test,
    is_json_output: bool,
    trace_type: TraceType,
) -> Result<bool> {
    // might be a little inefficient, but we can't risk the post recovery to write to NVME.
    // it also writes on mount -oro, in case of recovery.

    match trace_type.clone() {
        TraceType::Trace => {
            if vm_config.vm.run_on_pmem {
                std::fs::copy(
                    work_dir_config.pmem_base_image_path(),
                    work_dir_config.pmem_image_path(),
                )
                .expect("could not copy pmem_base image");
            }
            if vm_config.vm.run_on_nvme {
                std::fs::copy(
                    work_dir_config.nvme_base_image_path(),
                    work_dir_config.nvme_image_path(),
                )
                .expect("could not copy nvme_base image");
            }
        }
        TraceType::Recovery {
            pmem_img_path,
            nvme_img_path,
        } => {
            if vm_config.vm.run_on_pmem {
                std::fs::copy(pmem_img_path.unwrap(), work_dir_config.pmem_image_path())
                    .expect("could not copy pmem crash image");
            }
            if vm_config.vm.run_on_nvme {
                std::fs::copy(nvme_img_path.unwrap(), work_dir_config.nvme_image_path())
                    .expect("could not copy nvme crash image");
            }
        }
    }

    // 2. create pipe
    Pipe::make(&work_dir_config.pipe_path()).expect("Could not create control pipe");

    // 3. init vm & wait for startup
    let mut vm = TraceVM::init(vm_config_path, &vm_config, &work_dir_config, is_json_output);

    // 4. run tests & wait for end
    let text = match trace_type {
        TraceType::Trace => {
            format!(
        "(hypercall start && {prefix} && {suffix} && hypercall success) || hypercall fail\n",
        prefix = vm_config
            .commands
            .get("trace_cmd_prefix")
            .ok_or_else(|| anyhow!("missing trace_cmd_prefix in VM configuration"))?,
        suffix = test_config.trace_cmd_suffix)
        }
        TraceType::Recovery { .. } => {
            format!(
        "(export QEMU_FS_DUMP=1 && hypercall start && {prefix} && {suffix} && hypercall success) || hypercall fail\n",
        prefix = vm_config
            .commands
            .get("dump_cmd_prefix")
            .ok_or_else(|| anyhow!("missing dump_cmd_prefix in VM configuration"))?,
        suffix = test_config.dump_cmd_suffix)
        }
    };
    if !is_json_output {
        println!("== sh command: {}", text);
    }
    vm.send(text.as_str()).unwrap();

    // 5. shutdown vm
    Ok(vm.teardown())
}

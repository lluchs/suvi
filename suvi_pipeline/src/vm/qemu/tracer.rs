use std::path::{Path, PathBuf};

use vinter_common::config::{Test, VMConfig};

use anyhow::{anyhow, Context, Result};

use super::pipe::Pipe;
use super::vm::TraceVM;
use crate::WorkDir;

#[derive(Clone)]
pub enum TraceType {
    Trace,
    Recovery {
        pmem_img_path: Option<PathBuf>,
        nvme_img_path: Option<PathBuf>,
    },
    StateExtraction {
        pmem_img_path: Option<PathBuf>,
        nvme_img_path: Option<PathBuf>,
    },
}

pub fn trace_vm(
    work_dir_config: &WorkDir,
    vm_config_path: &Path,
    vm_config: &VMConfig,
    test_config: &Test,
    trace_type: TraceType,
) -> Result<bool> {
    // might be a little inefficient, but we can't risk the post recovery to write to NVME.
    // it also writes on mount -oro, in case of recovery.

    match &trace_type {
        TraceType::Trace => {
            if vm_config.vm.run_on_pmem {
                std::fs::copy(
                    work_dir_config.pmem_base_image_path(),
                    work_dir_config.pmem_image_path(),
                )
                .context("could not copy pmem_base image")?;
            }
            if vm_config.vm.run_on_nvme {
                std::fs::copy(
                    work_dir_config.nvme_base_image_path(),
                    work_dir_config.nvme_image_path(),
                )
                .context("could not copy nvme_base image")?;
            }
        }
        TraceType::Recovery {
            pmem_img_path,
            nvme_img_path,
        }
        | TraceType::StateExtraction {
            pmem_img_path,
            nvme_img_path,
        } => {
            if let Some(path) = pmem_img_path {
                std::fs::copy(path, work_dir_config.pmem_image_path())
                    .context("could not copy PM crash image")?;
            }
            if let Some(path) = nvme_img_path {
                std::fs::copy(path, work_dir_config.nvme_image_path())
                    .context("could not copy NVMe crash image")?;
            }
        }
    }

    // 2. create pipe
    Pipe::make(&work_dir_config.pipe_path()).context("Could not create control pipe")?;

    // 3. init vm & wait for startup
    let mut vm = TraceVM::init(vm_config_path, vm_config, work_dir_config, &trace_type)?;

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
        TraceType::Recovery { .. } => format!(
            "hypercall start; {}; hypercall success\n",
            vm_config
                .commands
                .get("recovery_cmd")
                .ok_or_else(|| anyhow!("missing recovery_cmd in VM configuration"))?,
        ),
        TraceType::StateExtraction { .. } => {
            format!(
        "(export QEMU_FS_DUMP=1 && hypercall start && {prefix} && {suffix} && hypercall success) || hypercall fail\n",
        prefix = vm_config
            .commands
            .get("dump_cmd_prefix")
            .ok_or_else(|| anyhow!("missing dump_cmd_prefix in VM configuration"))?,
        suffix = test_config.dump_cmd_suffix)
        }
    };
    vm.send(&text)?;

    // 5. shutdown vm
    Ok(vm.teardown())
}

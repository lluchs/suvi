use std::path::PathBuf;

use vinter_common::config::{Config, Test};

use anyhow::{anyhow, Result};

use crate::pipe::Pipe;
use crate::vm::TraceVM;
use crate::WorkDir;

pub fn trace_vm(work_dir_buf: PathBuf, vm_config_path: &PathBuf, vm_config: Config, test_config: Test, is_json_output: bool) -> Result<()> {
    let work_dir_config = WorkDir::new(&work_dir_buf.to_str().unwrap().to_string());
    // might be a little inefficient, but we can't risk the post recovery to write to NVME.
    // it also writes on mount -oro, in case of recovery.

    if vm_config.vm.run_on_pmem {
        std::fs::copy(
            work_dir_config.pmem_base_image_path().as_str(),
            work_dir_config.pmem_image_path().as_str(),
        )
        .expect("could not copy pmem_base image");
    }
    if vm_config.vm.run_on_nvme {
        std::fs::copy(
            work_dir_config.nvme_base_image_path().as_str(),
            work_dir_config.nvme_image_path().as_str(),
        )
        .expect("could not copy nvme_base image");
    }

    // 2. create pipe
    Pipe::make(&work_dir_config.pipe_path()).expect("Could not create control pipe");

    // 3. init vm & wait for startup
    let mut vm = TraceVM::init(vm_config_path, &vm_config, &work_dir_config, is_json_output);

    // 4. run tests & wait for end
    let text = format!(
        "(hypercall start && {prefix} && {suffix} && hypercall success) || hypercall fail\n",
        prefix = vm_config
            .commands
            .get("trace_cmd_prefix")
            .ok_or_else(|| anyhow!("missing trace_cmd_prefix in VM configuration"))?,
        suffix = test_config.trace_cmd_suffix
    );
    if !is_json_output {
        println!("== sh command: {}", text);
    }
    vm.send(text.as_str()).unwrap();

    // 5. shutdown vm
    if !vm.teardown() {
        panic!("trace analyse was not successful! try tracing with a different shell command");
    }
    Ok(())
}

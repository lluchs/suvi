use anyhow::{bail, Context, Result};
use std::{
    os::unix::process::ExitStatusExt,
    path::PathBuf,
    process::{Command, ExitStatus},
};
use tracer::trace_vm;

use vinter_common::{ComboCrashImageHash, SemanticState};

use crate::{concat_osstr, Config, ImageType, WorkDir};

use super::{finish_state_extractor, VMM};

mod pipe;
pub mod tracer;
pub mod vm;

const START_MSG: &'static str = "QEMU_FS_DUMP START";
const END_MSG: &'static str = "QEMU_FS_DUMP END";

pub struct Qemu {
    config: Config,
}

impl VMM for Qemu {
    fn new(config: Config) -> Result<Qemu> {
        let pmem_base_img = config.work_dir.pmem_base_image_path();
        let nvme_base_img = config.work_dir.nvme_base_image_path();
        if config.vm_config.vm.run_on_pmem && !pmem_base_img.exists() {
            let status = Command::new("dd")
                .args(["if=/dev/zero", "seek=1", "count=0"])
                .arg(format!("bs={}", config.vm_config.vm.pmem_len))
                .arg(concat_osstr("of=", &config.work_dir.pmem_base_image_path()))
                .stdout(config.log.try_clone()?)
                .stderr(config.log.try_clone()?)
                .status()?;
            if !status.success() {
                bail!("dd failed with status {}", status);
            }
        }

        if config.vm_config.vm.run_on_nvme && !nvme_base_img.exists() {
            let status = Command::new("dd")
                .args(["if=/dev/zero", "seek=1", "count=0"])
                .arg(format!("bs={}", config.vm_config.vm.pmem_len))
                .arg(concat_osstr("of=", &config.work_dir.nvme_base_image_path()))
                .stdout(config.log.try_clone()?)
                .stderr(config.log.try_clone()?)
                .status()?;
            if !status.success() {
                bail!("dd failed with status {}", status);
            }
        }
        Ok(Qemu { config })
    }

    fn supports_nvme() -> bool {
        true
    }

    fn trace_pre_failure(&self) -> Result<()> {
        let cfg = &self.config;
        let work_dir_config = WorkDir::new(&cfg.output_dir);
        trace_vm(
            &work_dir_config,
            &cfg.vm_config_path,
            &cfg.vm_config,
            &cfg.test_config,
            tracer::TraceType::Trace,
        )
        .context("failed to trace VM")?;
        Ok(())
    }

    fn trace_recovery(&self, crash_img_hash: &ComboCrashImageHash) -> Result<PathBuf> {
        let cfg = &self.config;
        let work_dir = WorkDir::new(&cfg.recovery_trace_dir(crash_img_hash)?);
        let trace_path = work_dir.trace_path();
        if trace_path.exists() {
            return Ok(trace_path);
        }
        let pmem_img_path = crash_img_hash
            .get_pmem_hash()
            .map(|hash| cfg.crash_image_path(&hash, ImageType::Pmem));
        let nvme_img_path = crash_img_hash
            .get_nvme_hash()
            .map(|hash| cfg.crash_image_path(&hash, ImageType::Nvme));

        let trace_ret = trace_vm(
            &work_dir,
            &cfg.vm_config_path,
            &cfg.vm_config,
            &cfg.test_config,
            tracer::TraceType::Recovery {
                pmem_img_path,
                nvme_img_path,
            },
        );

        match trace_ret {
            Ok(true) => {}
            _ => {
                // Ignore errors here, state extraction will most likely also fail later on.
                eprintln!(
                    "{}> Recovery for crash image {} failed",
                    &cfg.test_name, crash_img_hash
                );
            }
        }

        Ok(trace_path)
    }

    fn extract_state(&self, crash_img_hash: &ComboCrashImageHash) -> Result<SemanticState> {
        let cfg = &self.config;

        let pmem_img_path = crash_img_hash
            .get_pmem_hash()
            .map(|hash| cfg.crash_image_path(&hash, ImageType::Pmem));
        let nvme_img_path = crash_img_hash
            .get_nvme_hash()
            .map(|hash| cfg.crash_image_path(&hash, ImageType::Nvme));

        let state_work_dir = cfg.crash_image_state_dir(crash_img_hash)?;
        let state_file_path = state_work_dir.join("state.txt");
        let work_dir = WorkDir::new(state_work_dir);

        let trace_ret = trace_vm(
            &work_dir,
            &cfg.vm_config_path,
            &cfg.vm_config,
            &cfg.test_config,
            tracer::TraceType::StateExtraction {
                pmem_img_path,
                nvme_img_path,
            },
        );

        let (status_code, success) = if let Ok(success) = trace_ret {
            (0, success)
        } else {
            (1, false)
        };

        let log = std::fs::read(work_dir.log_path()).expect("could not read log");

        let state_dump = if success {
            extract_state_dump(log.as_slice())
        } else {
            b"FAILED"
        };

        std::fs::write(state_file_path.clone(), state_dump).expect("could not write state dump");

        finish_state_extractor(
            state_file_path,
            ExitStatus::from_raw(status_code),
            work_dir.trace_path().into(),
        )
    }

    fn try_clone(&self) -> Result<Self> {
        Ok(Qemu {
            config: self.config.try_clone()?,
        })
    }

    fn ensure_boot_snapshot(&self) -> Result<()> {
        // No snapshots with QEMU for now.
        Ok(())
    }
}

fn extract_state_dump(data: &[u8]) -> &[u8] {
    let start_pos = data
        .windows(START_MSG.len())
        .position(|win| win == START_MSG.as_bytes())
        .expect(format!("Cound not find {} in log", START_MSG).as_str())
        + START_MSG.len();
    let end_pos = data
        .windows(END_MSG.len())
        .position(|win| win == END_MSG.as_bytes())
        .expect(format!("Cound not find {} in log", END_MSG).as_str());
    &data[start_pos..end_pos]
}

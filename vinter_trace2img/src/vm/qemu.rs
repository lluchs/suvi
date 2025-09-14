use anyhow::{bail, Context, Result};
use std::{
    os::unix::process::ExitStatusExt,
    path::PathBuf,
    process::{Command, ExitStatus},
    str::FromStr,
};

use vinter_common::{
    config::{Test, VMConfig},
    ComboCrashImageHash, SemanticState,
};
use vinter_trace::{tracer::trace_vm, WorkDir};

use crate::{Config, ImageType};

use super::{finish_state_extractor, VMM};

const START_MSG: &'static str = "QEMU_FS_DUMP START";
const END_MSG: &'static str = "QEMU_FS_DUMP END";

pub struct Qemu {
    config: Config,
}

impl VMM for Qemu {
    fn new(config: Config) -> Result<Qemu> {
        let pmem_base_img = PathBuf::from_str(config.work_dir.pmem_base_image_path().as_str())?;
        let nvme_base_img = PathBuf::from_str(config.work_dir.nvme_base_image_path().as_str())?;
        if config.vm_config.vm.run_on_pmem && !pmem_base_img.exists() {
            let status = Command::new("dd")
                .args(["if=/dev/zero", "seek=1", "count=0"])
                .arg(format!("bs={}", config.vm_config.vm.pmem_len))
                .arg(format!("of={}", config.work_dir.pmem_base_image_path()))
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
                .arg(format!("of={}", config.work_dir.nvme_base_image_path()))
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
        let work_dir_config = WorkDir::new(&cfg.output_dir.to_str().unwrap().to_string());
        let trace_ret = trace_vm(
            work_dir_config,
            &cfg.vm_config_path,
            cfg.vm_config.clone(),
            cfg.test_config.clone(),
            vinter_trace::tracer::TraceType::Trace,
        )
        .context("failed to trace VM");
        match trace_ret {
            Ok(_) => Ok(()),
            Err(e) => Err(e),
        }
    }

    fn trace_recovery(&self, crash_img_hash: &ComboCrashImageHash) -> Result<PathBuf> {
        todo!()
    }

    fn extract_state(&self, crash_img_hash: &ComboCrashImageHash) -> Result<SemanticState> {
        let cfg = &self.config;
        let state_work_dir = cfg.crash_image_state_dir(crash_img_hash);
        let vm_config_path = cfg.vm_config_path.clone();
        let vm_config = cfg.vm_config.clone();
        let test_config = cfg.test_config.clone();
        let test_name = cfg.test_name.clone();

        let pmem_img_path = if cfg.vm_config.vm.run_on_pmem {
            Some(
                cfg.crash_image_path(&crash_img_hash.get_pmem_hash().unwrap(), ImageType::Pmem)
                    .to_str()
                    .unwrap()
                    .to_string(),
            )
        } else {
            None
        };
        let nvme_img_path = if cfg.vm_config.vm.run_on_nvme {
            Some(
                cfg.crash_image_path(&crash_img_hash.get_nvme_hash().unwrap(), ImageType::Nvme)
                    .to_str()
                    .unwrap()
                    .to_string(),
            )
        } else {
            None
        };

        run_qemu_state_extractor(
            state_work_dir,
            vm_config_path,
            vm_config,
            test_config,
            test_name,
            pmem_img_path,
            nvme_img_path,
            crash_img_hash.clone(),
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

fn run_qemu_state_extractor(
    state_work_dir: PathBuf,
    vm_config_path: PathBuf,
    vm_config: VMConfig,
    test_config: Test,
    test_name: String,
    pmem_img_path: Option<String>,
    nvme_img_path: Option<String>,
    hash: ComboCrashImageHash,
) -> Result<SemanticState> {
    let state_file_path = state_work_dir.join("state.txt");
    let work_dir = WorkDir::new(&state_work_dir.to_str().unwrap().to_string());

    let trace_ret = trace_vm(
        work_dir.clone(),
        &vm_config_path,
        vm_config,
        test_config,
        vinter_trace::tracer::TraceType::Recovery {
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
        // Ignore errors here, state extraction will most likely also fail later on.
        eprintln!("{}> Recovery for crash image {} failed", test_name, &hash);
        b"FAILED"
    };

    std::fs::write(state_file_path.clone(), state_dump).expect("could not write state dump");

    finish_state_extractor(
        state_file_path,
        ExitStatus::from_raw(status_code),
        work_dir.trace_path().into(),
    )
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

use std::{
    borrow::Cow,
    ffi::OsStr,
    fs::File,
    io::Write,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{anyhow, bail, Context, Result};
use tempdir::TempDir;
use vinter_common::{ComboCrashImageHash, SemanticState};

use crate::{create_tmp_image, Config, ImageType};

use super::{finish_state_extractor, VMM};

// TODO: Make these command-line parameters.
const COVEXT_DRIVE_SIZE: u64 = 16777216; // 16MB
const COVEXT_CMD: &str =
    "(mount -t debugfs none /sys/kernel/debug; /bin/gcov_gather_on_test.sh /dev/vda)";
const GCOV_TOOL: &str = "gcov-tool";

pub struct Panda {
    config: Config,
}

impl VMM for Panda {
    fn new(config: Config) -> Result<Panda> {
        Ok(Panda { config })
    }

    fn supports_nvme() -> bool {
        false
    }

    fn trace_pre_failure(&self) -> Result<()> {
        let cfg = &self.config;
        let (covext_dir, covext_cmd) = self.create_covext_cmd()?;

        let cmd = format!("cat /proc/uptime; cat /proc/uptime; cat /proc/uptime; hypercall start && {prefix} && {suffix} && hypercall success; cat /proc/uptime; {covext}",
        prefix = cfg.vm_config.commands.get("trace_cmd_prefix").ok_or_else(|| anyhow!("missing trace_cmd_prefix in VM configuration"))?,
        suffix = cfg.test_config.trace_cmd_suffix, covext = covext_cmd);
        let metadata_arg = if cfg.stacktrace {
            Vec::from(["--metadata", "kernel_stacktrace"])
        } else {
            Vec::new()
        };
        let mut procbuild = trace_command()?;
        procbuild
            .arg("--qcow")
            .arg(cfg.output_dir.join("img.qcow2"))
            .arg("--trace")
            .arg(cfg.work_dir.trace_path())
            .args(["--trace-what", "write,fence,flush,hypercall"])
            .args(["--begin-trace", "hypercall"])
            .arg("--run")
            .arg(cmd);

        if let Some(dir) = &covext_dir {
            procbuild.arg("--disk").arg(Self::covext_drive(&dir));
        }

        if let Some(file) = cfg.pmem_file() {
            procbuild.arg("--load-pmem").arg(&file);
        }

        procbuild
            .arg("--save-pmem")
            .arg(cfg.work_dir.pmem_image_path())
            .arg(&cfg.vm_config_path)
            .args(metadata_arg);

        log_command(&cfg.log, &procbuild)?;

        let status = procbuild
            .stderr(cfg.log.try_clone()?)
            .stdout(cfg.log.try_clone()?)
            .status()?;
        if !status.success() {
            bail!(
                "pre-failure tracing failed with status {} for {}",
                status,
                cfg.output_dir.display()
            );
        }

        self.finish_covext(covext_dir)?;
        Ok(())
    }

    fn trace_recovery(&self, crash_img_hash: &ComboCrashImageHash) -> Result<PathBuf> {
        let cfg = &self.config;
        let path = cfg.recovery_trace_path(crash_img_hash);
        if path.exists() {
            return Ok(path);
        }
        writeln!(
            &cfg.log,
            "\n{:=<80}\nImage: {}\n",
            "Recovery tracing ", crash_img_hash
        )?;
        let (covext_dir, covext_cmd) = self.create_covext_cmd()?;

        let cmd = cfg
            .vm_config
            .commands
            .get("recovery_cmd")
            .ok_or_else(|| anyhow!("missing recovery_cmd in VM configuration"))?;
        let full_cmd = format!("{}; {}", cmd, covext_cmd);
        let mut procbuild = trace_command()?;
        procbuild
            .arg("--qcow")
            .arg(cfg.output_dir.join("img.qcow2"))
            .arg("--load-pmem")
            .arg(
                cfg.crash_image_path(
                    &crash_img_hash
                        .get_pmem_hash()
                        .context(format!(
                            "Combo Crash Image Hash {} does not have a PMEM hash",
                            crash_img_hash.get_combo_hash_string()
                        ))
                        .unwrap(),
                    ImageType::Pmem,
                ),
            )
            .arg("--trace")
            .arg(&path);

        if let Some(dir) = &covext_dir {
            procbuild.arg("--disk").arg(Self::covext_drive(dir));
        } else {
            procbuild.args(["--load-snapshot", "boot"]);
        }

        procbuild
            .args(["--trace-what", "read,hypercall"])
            .arg("--run")
            .arg(full_cmd)
            .arg(&cfg.vm_config_path);

        log_command(cfg.log.try_clone()?, &procbuild)?;

        let status = procbuild
            .stdout(cfg.log.try_clone()?)
            .stderr(cfg.log.try_clone()?)
            .status()?;

        if !status.success() {
            bail!(
                "pre-failure tracing failed with status {} for {}",
                status,
                cfg.output_dir.display()
            );
        }
        self.finish_covext(covext_dir)?;
        Ok(path)
    }

    fn extract_state(&self, crash_img_hash: &ComboCrashImageHash) -> Result<SemanticState> {
        let cfg = &self.config;
        let (covext_dir, covext_cmd) = self.create_covext_cmd()?;

        let cmd = format!(
            "{prefix} && {suffix} && hypercall success; {covext}",
            prefix = cfg
                .vm_config
                .commands
                .get("dump_cmd_prefix")
                .ok_or_else(|| anyhow!("missing dump_cmd_prefix in VM configuration"))?,
            suffix = cfg.test_config.dump_cmd_suffix,
            covext = covext_cmd
        );
        let state_file_path = cfg.crash_image_state_path(&crash_img_hash, "state.txt")?;
        let trace_path = cfg.crash_image_state_path(&crash_img_hash, "trace.bin")?;
        let log_path = cfg.crash_image_state_path(&crash_img_hash, "log")?;
        let tmp_image = create_tmp_image(cfg.output_dir.join("img.qcow2"))?;
        let qcow = tmp_image.path();

        let mut log = File::create(log_path).context("could not create log file")?;
        writeln!(
            &log,
            "{:=<80}\nImage: {}\n",
            "State extraction ", crash_img_hash
        )?;

        let mut procbuild = trace_command()?;
        procbuild
            .arg("--qcow")
            .arg(qcow)
            .arg("--load-pmem")
            .arg(
                cfg.crash_image_path(
                    &crash_img_hash
                        .pmem
                        .context(format!(
                            "Combo Crash Image Hash {} does not have a PMEM hash",
                            crash_img_hash
                        ))
                        .unwrap(),
                    ImageType::Pmem,
                ),
            )
            .arg("--trace")
            .arg(&trace_path)
            .args(["--trace-what", "hypercall"])
            .args(["--begin-trace", "hypercall"])
            .arg("--run")
            .arg(cmd)
            .arg("--cmd-output")
            .arg(&state_file_path);

        if let Some(dir) = &covext_dir {
            procbuild.arg("--disk").arg(Self::covext_drive(&dir));
        } else {
            procbuild.args(["--load-snapshot", "boot"]);
        }

        procbuild.arg(&cfg.vm_config_path);

        log_command(&mut log, &procbuild)?;

        let status = procbuild
            .stdout(log.try_clone()?)
            .stderr(log.try_clone()?)
            .status()?;
        tmp_image.close()?;

        self.finish_covext(covext_dir)?;

        finish_state_extractor(state_file_path, status, trace_path)
    }

    fn try_clone(&self) -> Result<Self> {
        Ok(Panda {
            config: self.config.try_clone()?,
        })
    }

    /// Ensures that there is a boot snapshot in img.qcow2.
    fn ensure_boot_snapshot(&self) -> Result<()> {
        use serde_json::{json, Value};
        let cfg = &self.config;
        let img = cfg.output_dir.join("img.qcow2");
        let output = Command::new("qemu-img")
            .args(["info", "--output=json"])
            .arg(&img)
            .output()?;
        let json: Value =
            serde_json::from_slice(&output.stdout).context("could not parse qemu-img output")?;
        if json["snapshots"][0]["name"] != json!("boot") {
            writeln!(
                &cfg.log,
                "Creating boot snapshot for heuristic and recovery...",
            )?;
            let status = trace_command()?
                .arg("--qcow")
                .arg(&img)
                .arg(&cfg.vm_config_path)
                .stdout(cfg.log.try_clone()?)
                .stderr(cfg.log.try_clone()?)
                .status()?;

            if !status.success() {
                bail!(
                    "could not create boot snapshot: {} for {}",
                    status,
                    cfg.output_dir.display()
                );
            }
        }
        Ok(())
    }
}

impl Panda {
    pub fn create_covext_cmd(&self) -> Result<(Option<TempDir>, &str)> {
        if self.config.cov_dir.is_none() {
            return Ok((None, ""));
        }

        let tmp_dir = TempDir::new("vinter-gcov")?;

        let drive_file = File::create(Self::covext_drive(&tmp_dir))?;
        drive_file.set_len(COVEXT_DRIVE_SIZE)?;

        Ok((Some(tmp_dir), COVEXT_CMD))
    }

    pub fn covext_drive(tmp_dir: &TempDir) -> PathBuf {
        tmp_dir.path().join("drive.tar")
    }

    pub fn finish_covext(&self, tmp_dir: Option<TempDir>) -> Result<()> {
        match tmp_dir {
            None => Ok(()),
            Some(dir) => {
                let status = Command::new("tar")
                    .current_dir(&dir)
                    .arg("xf")
                    .arg(Self::covext_drive(&dir))
                    .status()?;
                if !status.success() {
                    bail!("failed to extract gcov tar with status {}\n", status);
                }

                std::fs::remove_file(Self::covext_drive(&dir))?;

                merge_cov(&self.config.output_dir.join("gcov"), (&dir).path())?;

                Ok(())
            }
        }
    }

    pub fn merge_cov_files(&self) -> Result<()> {
        let cfg = &self.config;
        match &cfg.cov_dir {
            None => Ok(()),
            Some(dir) => {
                merge_cov(dir, &cfg.output_dir.join("gcov"))?;

                Ok(())
            }
        }
    }
}

/// Tries to find a file with the given name adjacent to our executable.
fn adjacent_file(name: &OsStr) -> Option<PathBuf> {
    let current_exe = std::env::current_exe().ok()?;
    let dir = current_exe.parent()?;
    let file = dir.join(name);
    if file.exists() {
        Some(file)
    } else {
        None
    }
}

fn trace_command() -> Result<Command> {
    Ok(Command::new(match std::env::var_os("VINTER_TRACE_CMD") {
        Some(path) => PathBuf::from(path),
        None => {
            if let Some(path) = adjacent_file(OsStr::new("vinter_trace.py")) {
                path
            } else {
                bail!("VINTER_TRACE_CMD is not set");
            }
        }
    }))
}

fn cmd_cpy(from: &Path, to: &Path) -> Result<()> {
    if !Command::new("cp")
        .arg("-T")
        .arg("-r")
        .arg(from)
        .arg(to)
        .status()?
        .success()
    {
        bail!("Failed to move file!");
    }

    Ok(())
}

pub fn merge_cov(dest: &Path, other: &Path) -> Result<()> {
    if dest.read_dir().unwrap().next().is_none() {
        cmd_cpy(other, dest)?;

        return Ok(());
    }

    let status = Command::new(GCOV_TOOL)
        .arg("merge")
        .arg("-o")
        .arg(dest)
        .arg(other)
        .arg(dest)
        .status()?;

    if !status.success() {
        bail!("gcov-tool failed: {}\n", status);
    }
    // merge gcna files in dest with other via gcov-tool
    Ok(())
}

// Quotes an argument for shell, if necessary.
fn shell_quote(arg: &str) -> Cow<'_, str> {
    if arg.contains(|c: char| !c.is_alphanumeric() && !"/,._-".contains(c)) {
        format!("'{}'", arg.replace('\'', "'\\''")).into()
    } else {
        Cow::Borrowed(arg)
    }
}

/// Writes the command to the log file.
fn log_command(mut log: impl Write, cmd: &Command) -> std::io::Result<()> {
    write!(
        log,
        "Command: {}",
        shell_quote(&cmd.get_program().to_string_lossy())
    )?;
    for arg in cmd.get_args() {
        write!(log, " {}", shell_quote(&arg.to_string_lossy()))?;
    }
    write!(log, "\n")?;
    Ok(())
}

use itertools::Itertools;
use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{BufRead, BufReader, Error, Read, Write};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::rc::Rc;
use std::str::FromStr;
use std::time::Instant;
use tempdir::TempDir;

use futures_executor::ThreadPool;
use std::sync::Arc;
use tempfile::NamedTempFile;
use tokio::sync::Semaphore;
use vinter_common::trace::{NvmeTraceEntry, PmemTraceEntry};
use vinter_common::{
    ComboCrashImage, ComboCrashImageHash, CrashImageHash, NVMeCrashPersistenceType,
    SemanticStateHash,
};
use vinter_trace::WorkDir;

use std::sync::mpsc::channel;

use anyhow::{anyhow, bail, Context, Result};

use memory_image::{MemoryImage, MemoryImageMmap};
use vinter_common::{
    config::{Config, CrashImageGenerator, CrashImageGeneratorOptions, Test},
    fptree::FailurePointTree,
    trace::{self, TraceEntry},
    CrashMetadata, HeuristicState, IncludeNT, PMCrashPersistenceType, SemanticState,
};
use vinter_trace::tracer::trace_vm;

mod set;

mod pmem;
pub use pmem::{
    AccessedMemory, DisplayDirtyCacheLine, WarningType, X86PersistentMemory, CACHELINE_SIZE,
};

mod nvme;
pub use nvme::NvmeDevice;

const START_MSG: &'static str = "QEMU_FS_DUMP START";
const END_MSG: &'static str = "QEMU_FS_DUMP END";

enum ImageType {
    Pmem,
    Nvme,
}

pub struct MemoryReplayer {
    pub pmem_mem: Rc<RefCell<X86PersistentMemory>>,
    pub nvme_device: Rc<RefCell<NvmeDevice>>,
    has_pmem: bool,
    has_nvme: bool,
}

impl MemoryReplayer {
    pub fn new(
        pmem_option: Option<X86PersistentMemory>,
        nvme_option: Option<NvmeDevice>,
        out_dir: &Path,
    ) -> MemoryReplayer {
        let (has_pmem, pmem_mem) = match pmem_option {
            Some(pmem) => (true, Rc::new(RefCell::new(pmem))),
            None => {
                // generate dummy File to satisfy dependencies
                // this will never be used
                let pmem_image = MemoryImageMmap::new_in(out_dir, 0).unwrap();
                let options = CrashImageGeneratorOptions::default();
                let pmem_mem = X86PersistentMemory::new(pmem_image, options, None).unwrap();
                (false, Rc::new(RefCell::new(pmem_mem)))
            }
        };

        let (has_nvme, nvme_device) = match nvme_option {
            Some(nvme) => (true, Rc::new(RefCell::new(nvme))),
            None => {
                // generate dummy File to satisfy dependencies
                // this will never be used
                (false, Rc::new(RefCell::new(NvmeDevice::new(Vec::new()))))
            }
        };

        MemoryReplayer {
            pmem_mem,
            nvme_device,
            has_pmem,
            has_nvme,
        }
    }

    pub fn process_trace<'a>(
        &'a mut self,
        file: impl BufRead + 'a,
    ) -> impl Iterator<Item = Result<trace::TraceEntry>> + 'a {
        let mut deferred_pmem_fence = None;
        trace::parse_trace_file_bin(file).map(move |entry| {
            if let Some(id) = deferred_pmem_fence {
                if self.has_pmem {
                    self.pmem_mem.borrow_mut().fence(id);
                    deferred_pmem_fence = None;
                } else {
                    panic!("Detected PMEM fence in trace, but VM does not use PMEM");
                }
            }
            match &entry {
                Ok(TraceEntry::Pmem { id, event }) => {
                    if self.has_pmem {
                        match event {
                            PmemTraceEntry::Write {
                                address,
                                size: _,
                                content,
                                non_temporal,
                                metadata: _,
                            } => {
                                self.pmem_mem.borrow_mut().write(
                                    *id,
                                    (*address).try_into().unwrap(),
                                    content,
                                    *non_temporal,
                                );
                            }
                            PmemTraceEntry::Fence { .. } => {
                                // A fence persists all flushed cachelines. For crash image
                                // generation, we still need to see these flushed lines, so
                                // defer the flush until the next iteration.
                                deferred_pmem_fence = Some(*id);
                            }
                            PmemTraceEntry::Clflush { address, .. } => {
                                let mut mem = self.pmem_mem.borrow_mut();
                                mem.clflush(*id, (*address).try_into().unwrap());
                            }
                            PmemTraceEntry::Clflushopt { address, .. }
                            | PmemTraceEntry::Clwb { address, .. } => {
                                let mut mem = self.pmem_mem.borrow_mut();
                                mem.clwb((*address).try_into().unwrap());
                            }
                            PmemTraceEntry::Read { .. } => {}
                            PmemTraceEntry::Wbinvd { .. } => {}
                        }
                    } else {
                        panic!("Detected PMEM event in trace, but VM does not use PMEM");
                    }
                }
                Ok(TraceEntry::Nvme { event, .. }) => {
                    if self.has_nvme {
                        match event {
                            NvmeTraceEntry::Write { offset, data, .. } => {
                                let mut nvme = self.nvme_device.borrow_mut();
                                nvme.write(*offset as usize, data);
                            }
                            NvmeTraceEntry::Read { .. } => {}
                            NvmeTraceEntry::Flush => {
                                let mut nvme = self.nvme_device.borrow_mut();
                                nvme.flush();
                            }
                        }
                    } else {
                        panic!("Detected NVMe event in trace, but VM does not use NVMe");
                    }
                }
                _ => {}
            }
            entry
        })
    }
}

#[derive(Copy, Clone)]
pub struct PartialRerunConfig {
    pub full: bool,
    pub trace: bool,
    pub crash_image: bool,
    pub semantic_state: bool,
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

/// Concatenates two OsStr.
fn concat_osstr<A: Into<OsString>, B: AsRef<OsStr> + ?Sized>(a: A, b: &B) -> OsString {
    let mut str = a.into();
    str.push(b);
    return str;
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

// TODO: Make these command-line parameters.

const COVEXT_DRIVE_SIZE: u64 = 16777216; // 16MB
const COVEXT_CMD: &str =
    "(mount -t debugfs none /sys/kernel/debug; /bin/gcov_gather_on_test.sh /dev/vda)";
const GCOV_TOOL: &str = "gcov-tool";

pub struct GenericCrashImageGenerator {
    vm_config_path: PathBuf,
    vm_config: Config,
    test_config: Test,
    output_dir: PathBuf,
    cov_dir: Option<PathBuf>,
    generator_options: CrashImageGeneratorOptions,
    failure_point_tree: FailurePointTree,
    log: File,
    rng: fastrand::Rng,
    /// Generated partial crash images, to avoid duplicate writes.
    partial_crash_images: HashSet<CrashImageHash>,
    /// Generated crash images, indexed by their hash.
    pub crash_images: HashMap<ComboCrashImageHash, ComboCrashImage>,
    /// Semantic states extracted the crash images, indexed by their hash.
    pub semantic_states: HashMap<SemanticStateHash, SemanticState>,
    /// Warnings happening during crash image generation, with their trace location.
    pub warnings: HashMap<WarningType, Vec<usize>>,
    /// Result of the last reads heuristic.
    last_reads_heuristic: Option<AccessedMemory>,
    /// Enable more warnings.
    additional_warnings: bool,
    is_json_output: bool,
    failed_recovery_count: usize,
    stacktrace: bool,
    qemu_tracer: bool,
    work_dir: WorkDir,
    timing_start_trace: Instant,
    timing_start_crash_image_generation: Instant,
    timing_start_semantic_state_generation: Instant,
    timing_end_semantic_state_generation: Instant,
}

fn check_and_create_dir(path: &PathBuf) -> Result<(), Error> {
    if path.exists() {
        Ok(())
    } else {
        std::fs::create_dir(path)
    }
}

fn check_and_create_dir_all(path: &PathBuf) -> Result<(), Error> {
    if path.exists() {
        Ok(())
    } else {
        std::fs::create_dir_all(path)
    }
}

fn check_and_copy(from: &PathBuf, to: PathBuf) -> Result<u64, Error> {
    if to.exists() {
        Ok(0)
    } else {
        std::fs::copy(from, to)
    }
}

fn check_and_remove_file(path: &PathBuf) -> Result<(), Error> {
    if path.exists() {
        std::fs::remove_file(path)
    } else {
        Ok(())
    }
}

fn check_and_remove_dir(path: &PathBuf) -> Result<(), Error> {
    if path.exists() {
        std::fs::remove_dir_all(path)
    } else {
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

impl GenericCrashImageGenerator {
    pub fn new(
        vm_config_path: PathBuf,
        test_config_path: PathBuf,
        mut output_dir: PathBuf,
        cov_dir: Option<PathBuf>,
        generator_options: CrashImageGeneratorOptions,
        is_json_output: bool,
        generate_stacktrace: bool,
        additional_warnings: bool,
        rerun_config: PartialRerunConfig,
        qemu_tracer: bool,
    ) -> Result<Self> {
        let vm_config: Config = {
            let f = File::open(&vm_config_path).context("could not open VM config file")?;
            serde_yaml::from_reader(f).context("could not parse VM config file")?
        };
        let test_config = {
            let f = File::open(&test_config_path).context("could not open test config file")?;
            serde_yaml::from_reader(f).context("could not parse test config file")?
        };

        if !qemu_tracer && vm_config.vm.run_on_nvme {
            bail!("The Panda tracer does not support NVMe tracing. Use -q to enable QEMU tracing.");
        }

        // Build full output path: <output_dir>/vm_foo/test_bar/
        let vm_name = vm_config_path
            .file_stem()
            .ok_or_else(|| anyhow!("invalid VM config file name"))?;
        output_dir.push(vm_name);
        let test_name = test_config_path
            .file_stem()
            .ok_or_else(|| anyhow!("invalid test config file name"))?;
        output_dir.push(test_name);
        if output_dir.exists() && rerun_config.full {
            bail!("output directory {} already exists", output_dir.display());
        }
        check_and_create_dir_all(&output_dir).context("could not create output directory")?;
        check_and_copy(
            &vm_config_path,
            output_dir.join(concat_osstr(vm_name, ".yaml")),
        )
        .context("could not copy VM config file")?;
        check_and_copy(
            &test_config_path,
            output_dir.join(concat_osstr(test_name, ".yaml")),
        )
        .context("could not copy test config file")?;

        {
            let options_file = File::create(output_dir.join("options.yaml"))?;
            serde_yaml::to_writer(&options_file, &generator_options)
                .context("failed writing crash_images/options.yaml")?;
        }

        let img = output_dir.join("img.qcow2");
        let work_dir_config = WorkDir::new(&output_dir.to_str().unwrap().to_string());
        let pmem_base_img = PathBuf::from_str(work_dir_config.pmem_base_image_path().as_str())
            .context("could not create pmem_base_img path")?;
        let nvme_base_img = PathBuf::from_str(work_dir_config.nvme_base_image_path().as_str())
            .context("could not create nvme_base_img path")?;
        let final_img = PathBuf::from_str(work_dir_config.panda_final_img_path().as_str())
            .context("could not create panda_final_img_path path")?;
        let trace_bin = PathBuf::from_str(work_dir_config.trace_path().as_str())
            .context("could not create trace_path path")?;
        let crash_images_dir = output_dir.join("crash_images");
        let recovery_traces_dir = output_dir.join("recovery_traces");
        let crash_image_states_dir = output_dir.join("crash_image_states");
        let semantic_states_dir = output_dir.join("semantic_states");
        let gcov_dir = output_dir.join("gcov");
        let log_file = output_dir.join("trace2img.log");

        // Cleanup individual Steps
        if rerun_config.trace {
            check_and_remove_file(&img).context("failed to clean up img.qcow2")?;
            check_and_remove_file(&pmem_base_img).context("failed to clean up pmem_base_img")?;
            check_and_remove_file(&nvme_base_img).context("failed to clean up nvme_base_img")?;
            check_and_remove_file(&final_img).context("failed to clean up panda_final.img")?;
            check_and_remove_file(&trace_bin).context("failed to clean up trace.bin")?;
            check_and_remove_dir(&gcov_dir).context("failed to clean up gcov directory")?;
        }
        if rerun_config.crash_image {
            if !trace_bin.exists() && !rerun_config.trace {
                bail!("No trace.bin found. Aborting!");
            }
            check_and_remove_dir(&crash_images_dir)
                .context("failed to clean up crash_images directory")?;
            check_and_remove_dir(&recovery_traces_dir)
                .context("failed to clean up recovery_traces directory")?;
        }
        if rerun_config.semantic_state {
            check_and_remove_dir(&crash_image_states_dir)
                .context("failed to clean up crash_image_states directory")?;
            check_and_remove_dir(&semantic_states_dir)
                .context("failed to clean up semantic_states directory")?;
        }

        if !rerun_config.full {
            if cov_dir.is_some() {
                check_and_remove_dir(&cov_dir.clone().unwrap())
                    .context("failed to clean up cov directory")?;
            }
        }

        let crash_images: HashMap<ComboCrashImageHash, ComboCrashImage> =
            if rerun_config.semantic_state && !rerun_config.crash_image {
                let crash_images_index = output_dir.join("crash_images").join("index.yaml");
                if !crash_images_index.exists() {
                    bail!("No crash images found. Aborting!");
                }
                let index_file =
                    File::open(crash_images_index).expect("Unable to read crash images index file");
                // read the whole file
                let images = serde_yaml::from_reader(&index_file)
                    .expect("Unable to parse crash images index file");
                images
            } else {
                HashMap::new()
            };

        check_and_create_dir(&crash_images_dir)
            .context("could not create crash_images directory")?;
        check_and_create_dir(&recovery_traces_dir)
            .context("could not create recovery_traces directory")?;
        check_and_create_dir(&crash_image_states_dir)
            .context("could not create crash_image_states directory")?;
        check_and_create_dir(&semantic_states_dir)
            .context("could not create semantic_states directory")?;

        check_and_remove_file(&log_file).context("could not delete existing trace2img.log")?;
        let log = File::create(log_file).context("could not create trace2img.log")?;
        writeln!(&log, "{:=<80}\n", "Setup ")?;

        check_and_create_dir(&gcov_dir).context("could not create gcov directory")?;

        if cov_dir.is_some() {
            check_and_create_dir(&cov_dir.clone().unwrap())
                .context("failed to clean up cov directory")?;
        }

        // create a base image for snapshots
        if !img.exists() {
            let status = Command::new("qemu-img")
                .args(["create", "-f", "qcow2"])
                .arg(img.as_os_str())
                .arg("1G")
                .stdout(log.try_clone()?)
                .status()
                .context("could not run qemu-img")?;
            if !status.success() {
                bail!("qemu-img failed with status {}", status);
            }
        }

        if qemu_tracer {
            if vm_config.vm.run_on_pmem && !pmem_base_img.exists() {
                let status = Command::new("dd")
                    .args(["if=/dev/zero", "seek=1", "count=0"])
                    .arg(format!("bs={}", vm_config.vm.pmem_len))
                    .arg(format!("of={}", work_dir_config.pmem_base_image_path()))
                    .stdout(log.try_clone()?)
                    .stderr(log.try_clone()?)
                    .status()?;
                if !status.success() {
                    bail!("dd failed with status {}", status);
                }
            }

            if vm_config.vm.run_on_nvme && !nvme_base_img.exists() {
                let status = Command::new("dd")
                    .args(["if=/dev/zero", "seek=1", "count=0"])
                    .arg(format!("bs={}", vm_config.vm.pmem_len))
                    .arg(format!("of={}", work_dir_config.nvme_base_image_path()))
                    .stdout(log.try_clone()?)
                    .stderr(log.try_clone()?)
                    .status()?;
                if !status.success() {
                    bail!("dd failed with status {}", status);
                }
            }
        }

        let stacktrace = matches!(
            generator_options.algorithm,
            CrashImageGenerator::FailurePointTree
        ) || generate_stacktrace;

        let work_dir = WorkDir::new(&output_dir.to_str().unwrap().to_string());

        Ok(GenericCrashImageGenerator {
            vm_config_path,
            vm_config,
            test_config,
            output_dir,
            cov_dir,
            generator_options,
            failure_point_tree: FailurePointTree::new(),
            log,
            rng: fastrand::Rng::with_seed(1633634632),
            partial_crash_images: HashSet::new(),
            crash_images,
            semantic_states: HashMap::new(),
            warnings: HashMap::new(),
            additional_warnings,
            last_reads_heuristic: None,
            is_json_output,
            failed_recovery_count: 0,
            stacktrace,
            qemu_tracer,
            work_dir,
            timing_start_trace: Instant::now(),
            timing_start_crash_image_generation: Instant::now(),
            timing_start_semantic_state_generation: Instant::now(),
            timing_end_semantic_state_generation: Instant::now(),
        })
    }

    pub fn get_output_dir(&self) -> PathBuf {
        self.output_dir.clone()
    }

    pub fn pmem_file(&self) -> Option<&str> {
        match &self.test_config.load_pmem {
            None => self.vm_config.vm.load_pmem.as_deref(),
            Some(file) => Some(file),
        }
    }

    pub fn create_covext_cmd(&self) -> Result<(Option<TempDir>, &str)> {
        if self.cov_dir.is_none() {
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

                merge_cov(&self.output_dir.join("gcov"), (&dir).path())?;

                Ok(())
            }
        }
    }

    /// Start a VM and trace test execution.
    pub fn trace_pre_failure(&mut self) -> Result<()> {
        self.timing_start_trace = Instant::now();
        writeln!(&self.log, "\n{:=<80}\n", "Pre-failure tracing ")?;

        if self.qemu_tracer {
            let work_dir_config = WorkDir::new(&self.output_dir.to_str().unwrap().to_string());
            let trace_ret = trace_vm(
                work_dir_config,
                &(self.vm_config_path),
                self.vm_config.clone(),
                self.test_config.clone(),
                self.is_json_output,
                vinter_trace::tracer::TraceType::Trace,
            )
            .context("failed to trace VM");
            match trace_ret {
                Ok(_) => Ok(()),
                Err(e) => Err(e),
            }
        } else {
            self.trace_pre_failure_panda()
        }
    }

    pub fn trace_pre_failure_panda(&mut self) -> Result<()> {
        let (covext_dir, covext_cmd) = self.create_covext_cmd()?;

        let cmd = format!("cat /proc/uptime; cat /proc/uptime; cat /proc/uptime; hypercall start && {prefix} && {suffix} && hypercall success; cat /proc/uptime; {covext}",
        prefix = self.vm_config.commands.get("trace_cmd_prefix").ok_or_else(|| anyhow!("missing trace_cmd_prefix in VM configuration"))?,
        suffix = self.test_config.trace_cmd_suffix, covext = covext_cmd);
        let metadata_arg = if self.stacktrace {
            Vec::from(["--metadata", "kernel_stacktrace"])
        } else {
            Vec::new()
        };
        let mut procbuild = trace_command()?;
        procbuild
            .arg("--qcow")
            .arg(self.output_dir.join("img.qcow2"))
            .arg("--trace")
            .arg(self.work_dir.trace_path())
            .args(["--trace-what", "write,fence,flush,hypercall"])
            .args(["--begin-trace", "hypercall"])
            .arg("--run")
            .arg(cmd);

        if let Some(dir) = &covext_dir {
            procbuild.arg("--disk").arg(Self::covext_drive(&dir));
        }

        if let Some(file) = self.pmem_file() {
            procbuild.arg("--load-pmem").arg(&file);
        }

        procbuild
            .arg("--save-pmem")
            .arg(self.work_dir.panda_final_img_path())
            .arg(&self.vm_config_path)
            .args(metadata_arg);

        log_command(&mut self.log, &procbuild)?;

        let status = procbuild
            .stderr(self.log.try_clone()?)
            .stdout(self.log.try_clone()?)
            .status()?;
        if !status.success() {
            bail!(
                "pre-failure tracing failed with status {} for {}",
                status,
                self.output_dir.display()
            );
        }

        self.finish_covext(covext_dir)?;
        Ok(())
    }

    /// Ensures that there is a boot snapshot in img.qcow2.
    fn ensure_boot_snapshot(&self) -> Result<()> {
        use serde_json::{json, Value};
        let img = self.output_dir.join("img.qcow2");
        let output = Command::new("qemu-img")
            .args(["info", "--output=json"])
            .arg(&img)
            .output()?;
        let json: Value =
            serde_json::from_slice(&output.stdout).context("could not parse qemu-img output")?;
        if json["snapshots"][0]["name"] != json!("boot") {
            writeln!(
                &self.log,
                "Creating boot snapshot for heuristic and recovery...",
            )?;
            let status = trace_command()?
                .arg("--qcow")
                .arg(&img)
                .arg(&self.vm_config_path)
                .stdout(self.log.try_clone()?)
                .stderr(self.log.try_clone()?)
                .status()?;

            if !status.success() {
                bail!(
                    "could not create boot snapshot: {} for {}",
                    status,
                    self.output_dir.display()
                );
            }
        }
        Ok(())
    }

    /// Trace recovery of a crash image, for use in the cross-failure heuristic.
    pub fn trace_recovery(&self, crash_img_hash: &ComboCrashImageHash) -> Result<PathBuf> {
        writeln!(
            &self.log,
            "\n{:=<80}\nImage: {}\n",
            "Recovery tracing ", crash_img_hash
        )?;
        let (covext_dir, covext_cmd) = self.create_covext_cmd()?;

        let cmd = self
            .vm_config
            .commands
            .get("recovery_cmd")
            .ok_or_else(|| anyhow!("missing recovery_cmd in VM configuration"))?;
        let full_cmd = format!("{}; {}", cmd, covext_cmd);
        let path = self.recovery_trace_path(crash_img_hash);
        let mut procbuild = trace_command()?;
        procbuild
            .arg("--qcow")
            .arg(self.output_dir.join("img.qcow2"))
            .arg("--load-pmem")
            .arg(
                self.crash_image_path(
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
            .arg(&self.vm_config_path);

        log_command(self.log.try_clone()?, &procbuild)?;

        let status = procbuild
            .stdout(self.log.try_clone()?)
            .stderr(self.log.try_clone()?)
            .status()?;

        if !status.success() {
            bail!(
                "pre-failure tracing failed with status {} for {}",
                status,
                self.output_dir.display()
            );
        }
        self.finish_covext(covext_dir)?;
        Ok(path)
    }

    /// Returns the output path to a crash image with the given hash.
    fn crash_image_path(&self, hash: &CrashImageHash, crash_image_type: ImageType) -> PathBuf {
        self.output_dir.join("crash_images").join(format!(
            "{}.{}.img",
            hash.get_hash().to_hex(),
            if let ImageType::Pmem = crash_image_type {
                "pmem"
            } else {
                "nvme"
            },
        ))
    }

    /// Returns the output path to a post-failure recovery trace.
    fn recovery_trace_path(&self, hash: &ComboCrashImageHash) -> PathBuf {
        self.output_dir
            .join("recovery_traces")
            .join(format!("{}.bin", hash.get_combo_hash_string()))
    }

    /// Returns the output path to a semantic state for the given crash image.
    fn crash_image_state_path(&self, hash: &ComboCrashImageHash, ext: &str) -> PathBuf {
        // TODO: enum instead of str for ext?
        self.crash_image_state_dir(hash).join(ext)
    }

    /// Returns the qemu work dir buf for the given crash image.
    fn crash_image_state_dir(&self, hash: &ComboCrashImageHash) -> PathBuf {
        let path = self
            .output_dir
            .join("crash_image_states")
            .join(format!("{}", hash.get_combo_hash_string()));
        check_and_create_dir(&path).expect("could not create crash image state dir");
        path
    }

    /// Returns the output path to a semantic state, indexed by its own hash.
    fn semantic_state_path(&self, hash: &SemanticStateHash) -> PathBuf {
        self.output_dir
            .join("semantic_states")
            .join(format!("{}.txt", hash.get_hash().to_hex()))
    }

    fn run_panda_state_extractor(
        &self,
        crash_img: &ComboCrashImage,
        qcow: &std::path::Path,
    ) -> Result<(PathBuf, PathBuf, std::process::Child, Option<TempDir>)> {
        let (covext_dir, covext_cmd) = self.create_covext_cmd()?;

        let cmd = format!(
            "{prefix} && {suffix} && hypercall success; {covext}",
            prefix = self
                .vm_config
                .commands
                .get("dump_cmd_prefix")
                .ok_or_else(|| anyhow!("missing dump_cmd_prefix in VM configuration"))?,
            suffix = self.test_config.dump_cmd_suffix,
            covext = covext_cmd
        );
        let state_file_path = self.crash_image_state_path(&crash_img.hash, "state.txt");
        let trace_path = self.crash_image_state_path(&crash_img.hash, "trace.bin");
        let log_path = self.crash_image_state_path(&crash_img.hash, "log");

        let mut log = File::create(log_path).context("could not create log file")?;
        writeln!(
            &log,
            "{:=<80}\nImage: {}\n",
            "State extraction ", crash_img.hash
        )?;

        let mut procbuild = trace_command()?;
        procbuild
            .arg("--qcow")
            .arg(qcow)
            .arg("--load-pmem")
            .arg(
                self.crash_image_path(
                    &crash_img
                        .hash
                        .pmem
                        .context(format!(
                            "Combo Crash Image Hash {} does not have a PMEM hash",
                            crash_img.hash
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

        procbuild.arg(&self.vm_config_path);

        log_command(&mut log, &procbuild)?;

        let child = procbuild
            .stdout(log.try_clone()?)
            .stderr(log.try_clone()?)
            .spawn()?;

        return Ok((state_file_path, trace_path, child, covext_dir));
    }

    /// Run recovery on the given crash image to obtain the accessed cache lines.
    fn reads_heuristic(
        &mut self,
        trace_id: usize,
        hash: &ComboCrashImageHash,
        mem: &X86PersistentMemory,
    ) -> Result<AccessedMemory> {
        let trace_path = self.recovery_trace_path(hash);
        // We might have already traced this image.
        if !trace_path.exists() {
            self.trace_recovery(hash).context("recovery trace failed")?;
        }
        let trace_file = File::open(trace_path).context("could not open recovery trace file")?;
        let (success, accessed) = AccessedMemory::from_trace(BufReader::new(trace_file))?;
        if !success {
            if !self.is_json_output {
                // Ignore errors here, state extraction will most likely also fail later on.
                println!("Recovery for crash image {} failed", hash);
            }
            self.failed_recovery_count += 1;
        }
        self.crash_images
            .entry(*hash)
            .and_modify(|img| match &mut img.heuristic {
                HeuristicState::NotConsidered => {
                    img.heuristic = HeuristicState::HeuristicApplied {
                        heuristic_images: Vec::new(),
                        fences: vec![trace_id],
                        read_lines: accessed.lines().len(),
                    };
                }
                HeuristicState::HeuristicApplied { fences, .. } => {
                    fences.push(trace_id);
                }
                _ => {}
            });

        // Include the results from the previous heuristic run to prevent cases where lines were deleted.
        let result = if let Some(last) = self.last_reads_heuristic.take() {
            if self.additional_warnings {
                // Check and print whether there are any dirty lines that were only accessed last time.
                let accessed_set = accessed.lines().collect::<HashSet<usize>>();
                for line in last.lines().filter(|line| !accessed_set.contains(line)) {
                    if let Some(dirty_line) = mem.dirty_lines.get(&line) {
                        if last.line_overlaps_access(dirty_line) {
                            self.push_warning(
                                trace_id,
                                WarningType::HeuristicReadsSetShrinkedButDirty,
                            );
                            writeln!(
                                self.log,
                                "Fence {}: Line {} is dirty, but was not read anymore by recovery",
                                trace_id, line
                            )?;
                        }
                    }
                }
            }
            last.union(&accessed)
        } else {
            accessed.clone()
        };
        self.last_reads_heuristic = Some(accessed);

        Ok(result)
    }

    /// Write a PMEM crash image, if it does not exist yet. Return its hash.
    fn write_pmem_image(&mut self, image: &impl MemoryImage) -> Result<CrashImageHash> {
        let hash = CrashImageHash::new(image.hash().into());
        if self.partial_crash_images.insert(hash) {
            let path = self.crash_image_path(&hash, ImageType::Pmem);
            image.persist(&mut File::create(path)?)?;
        }
        Ok(hash)
    }

    /// Write an NVme crash image, if it does not exist yet. Return its hash.
    fn write_nvme_image(&mut self, image: &[u8]) -> Result<CrashImageHash> {
        let hash = CrashImageHash::new(blake3::hash(image));
        if self.partial_crash_images.insert(hash) {
            let path = self.crash_image_path(&hash, ImageType::Nvme);
            let mut file = File::create(path)?;
            file.write_all(image).context("could not dump NVMe image")?;
        }
        Ok(hash)
    }

    /// Generates no writes and fully persisted PM crash images.
    fn generate_pmem_images(
        &mut self,
        fence_id: usize,
        mem: &mut X86PersistentMemory,
        checkpoint_id: isize,
    ) -> Result<(Option<ComboCrashImage>, Option<ComboCrashImage>)> {
        if !self.vm_config.vm.run_on_pmem {
            return Ok((None, None));
        }

        let no_writes = mem.dirty_lines.is_empty();

        // At each relevant fence, create crash images:
        // 1. with no pending writes persisted
        let no_writes_hash = self.write_pmem_image(&mem.image)?;
        let mut no_writes_img = ComboCrashImage::new(ComboCrashImageHash {
            pmem: Some(no_writes_hash),
            nvme: None,
        });
        no_writes_img.originating_crashes.push(CrashMetadata {
            fence_id,
            pm_persistence_type: if no_writes {
                PMCrashPersistenceType::NoWrites
            } else {
                PMCrashPersistenceType::NothingPersisted
            },
            nvme_persistence_type: NVMeCrashPersistenceType::None,
            checkpoint_id,
        });

        // At a checkpoint, we create images even if there are no pending writes.
        // Skip computing the other images and running the heuristic in this case.
        let fully_persisted_img = if no_writes {
            None
        } else {
            // 2. with all pending writes persisted
            let mut fully_persisted_mem = mem.try_clone()?;
            fully_persisted_mem.persist_unpersisted();
            let fully_persisted_hash = self.write_pmem_image(&fully_persisted_mem.image)?;
            let mut fully_persisted_img = ComboCrashImage::new(ComboCrashImageHash {
                pmem: Some(fully_persisted_hash),
                nvme: None,
            });
            fully_persisted_img.originating_crashes.push(CrashMetadata {
                fence_id,
                pm_persistence_type: PMCrashPersistenceType::FullyPersisted {
                    persisted_lines: mem.dirty_lines.keys().copied().collect(),
                    include_nt: if mem.dirty_lines.values().any(|l| l.has_nt_stores()) {
                        IncludeNT::Full
                    } else {
                        IncludeNT::None
                    },
                },
                nvme_persistence_type: NVMeCrashPersistenceType::None,
                checkpoint_id,
            });
            Some(fully_persisted_img)
        };
        Ok((Some(no_writes_img), fully_persisted_img))
    }

    /// Generates no writes and fully persisted NVMe crash images.
    fn generate_nvme_images(
        &mut self,
        fence_id: usize,
        nvme_device: &mut NvmeDevice,
        checkpoint_id: isize,
    ) -> Result<(Option<ComboCrashImage>, Option<ComboCrashImage>)> {
        if !self.vm_config.vm.run_on_nvme {
            return Ok((None, None));
        }
        let no_writes_hash =
            self.write_nvme_image(nvme_device.generate_nothing_persisted_data())?;
        let mut no_writes_img = ComboCrashImage::new(ComboCrashImageHash {
            pmem: None,
            nvme: Some(no_writes_hash),
        });
        no_writes_img.originating_crashes.push(CrashMetadata {
            fence_id,
            pm_persistence_type: PMCrashPersistenceType::None,
            nvme_persistence_type: NVMeCrashPersistenceType::NothingPersisted,
            checkpoint_id,
        });

        let fully_persisted_img = if nvme_device.unpersisted_content.is_empty() {
            None
        } else {
            let fully_persisted_hash =
                self.write_nvme_image(&nvme_device.generate_everything_persisted_data())?;
            let mut fully_persisted_img = ComboCrashImage::new(ComboCrashImageHash {
                pmem: None,
                nvme: Some(fully_persisted_hash),
            });
            fully_persisted_img.originating_crashes.push(CrashMetadata {
                fence_id,
                pm_persistence_type: PMCrashPersistenceType::None,
                nvme_persistence_type: NVMeCrashPersistenceType::FullyPersisted {
                    persisted_blocks: nvme_device.get_unpersisted_content_addr(),
                },
                checkpoint_id,
            });
            Some(fully_persisted_img)
        };
        Ok((Some(no_writes_img), fully_persisted_img))
    }

    /// Insert a crash image, or its metadata if it already exists.
    fn insert_crash_image_metadata(&mut self, mut img: ComboCrashImage) {
        use std::collections::hash_map::Entry;
        match self.crash_images.entry(img.hash) {
            Entry::Occupied(mut occupied_entry) => {
                occupied_entry
                    .get_mut()
                    .originating_crashes
                    .append(&mut img.originating_crashes);
            }
            Entry::Vacant(vacant_entry) => {
                vacant_entry.insert(img);
            }
        }
    }

    fn insert_crash_images(
        &mut self,
        fence_id: usize,
        crash_image_type: ImageType,
        pmem_mem: &mut X86PersistentMemory,
        nvme_device: &mut NvmeDevice,
        checkpoint_id: isize,
        callstack_option: Option<Vec<u64>>,
    ) -> Result<()> {
        if let CrashImageGenerator::FailurePointTree = self.generator_options.algorithm {
            match callstack_option {
                Some(callstack) => {
                    // Check and bail our trace has no callstack at all
                    if callstack.len() == 0 {
                        bail!("trace.bin does not contain a stacktrace. Aborting!");
                    }
                    // give the stack a common root (0)
                    let zero_vec = FailurePointTree::get_zero_vec(callstack);
                    if !self.failure_point_tree.add(&zero_vec, zero_vec.len()) {
                        // This specific callstack is already included, skip
                        return Ok(());
                    }
                }
                _ => (), // "Hypercalls" provide a "None" callstack, always insert them
            }
        }

        // First, generate the basic images.
        let (pm_no_writes, pm_fully_persisted) =
            self.generate_pmem_images(fence_id, pmem_mem, checkpoint_id)?;
        let (nvme_no_writes, nvme_fully_persisted) =
            self.generate_nvme_images(fence_id, nvme_device, checkpoint_id)?;

        // We might need a fully persisted combo image for the reads heuristic.
        let fully_persisted_img_hash = if let Some(img) = &pm_fully_persisted {
            let combo = ComboCrashImage::combine(
                Some(img),
                nvme_fully_persisted.as_ref().or(nvme_no_writes.as_ref()),
            );
            let hash = combo.hash.clone();
            self.insert_crash_image_metadata(combo);
            Some(hash)
        } else {
            None
        };

        let mut pm_images = Vec::new();
        if let Some(img) = pm_no_writes {
            pm_images.push(img);
        }
        if let Some(img) = pm_fully_persisted {
            pm_images.push(img);
        }

        let mut nvme_images = Vec::new();
        if let Some(img) = nvme_no_writes {
            nvme_images.push(img);
        }
        if let Some(img) = nvme_fully_persisted {
            nvme_images.push(img);
        }

        // Depending on the type of fence, generate subsets.
        match crash_image_type {
            ImageType::Pmem => {
                // 3. with subsets chosen randomly or by heuristic
                let do_subsets = match self.generator_options.algorithm {
                    CrashImageGenerator::Heuristic | CrashImageGenerator::None => true,
                    // Failure Point Tree handling has been done before, so there's nothing to do here
                    CrashImageGenerator::FailurePointTree => false,
                };
                if do_subsets && fully_persisted_img_hash.is_some() {
                    let fully_persisted_img_hash = fully_persisted_img_hash.unwrap();
                    let include_lines =
                        if let CrashImageGenerator::Heuristic = self.generator_options.algorithm {
                            self.reads_heuristic(fence_id, &fully_persisted_img_hash, pmem_mem)?
                        } else {
                            // Without heuristic, consider all modified lines.
                            self.crash_images
                                .get_mut(&fully_persisted_img_hash)
                                .unwrap()
                                .heuristic = HeuristicState::AllConsidered;
                            AccessedMemory::from_lines(pmem_mem.dirty_lines.keys().copied())
                        };
                    // Do we have any unpersisted reads?
                    if !include_lines.is_empty() {
                        let mut heuristic_images = HashSet::new();
                        // Clone and write back rng to avoid double borrow.
                        let mut rng = self.rng.clone();
                        {
                            let yield_image = |image: &MemoryImageMmap,
                                               persistence_types: Vec<PMCrashPersistenceType>|
                             -> Result<()> {
                                let hash = self.write_pmem_image(image)?;
                                let mut img = ComboCrashImage::new(ComboCrashImageHash {
                                    pmem: Some(hash),
                                    nvme: None,
                                });
                                for persistence_type in persistence_types {
                                    img.originating_crashes.push(CrashMetadata {
                                        fence_id,
                                        pm_persistence_type: persistence_type,
                                        nvme_persistence_type: NVMeCrashPersistenceType::None,
                                        checkpoint_id,
                                    });
                                }
                                heuristic_images.insert(img.hash);
                                pm_images.push(img);
                                Ok(())
                            };
                            pmem_mem.generate_crash_images(
                                fence_id,
                                include_lines,
                                &mut rng,
                                yield_image,
                            )?;
                        }
                        self.rng = rng;
                        if let HeuristicState::HeuristicApplied {
                            heuristic_images: imgs,
                            ..
                        } = &mut self
                            .crash_images
                            .get_mut(&fully_persisted_img_hash)
                            .unwrap()
                            .heuristic
                        {
                            *imgs = HashSet::from_iter(imgs.iter().copied())
                                .union(&heuristic_images)
                                .copied()
                                .collect();
                        }
                    }
                }
            }
            ImageType::Nvme => {
                if !nvme_device.unpersisted_content.is_empty() {
                    let random_data = nvme_device.generate_random_data(&mut self.rng);

                    for vec in random_data {
                        let hash = self.write_nvme_image(&vec)?;
                        let mut img = ComboCrashImage::new(ComboCrashImageHash {
                            pmem: None,
                            nvme: Some(hash),
                        });
                        img.originating_crashes.push(CrashMetadata {
                            fence_id,
                            pm_persistence_type: PMCrashPersistenceType::None,
                            nvme_persistence_type: NVMeCrashPersistenceType::NVMeRandomImage,
                            checkpoint_id,
                        });
                        nvme_images.push(img);
                    }
                }
            }
        }

        // Combine PM and NVMe crash images.
        let mut pm_images_ref: Vec<Option<&ComboCrashImage>> =
            pm_images.iter().map(|img| Some(img)).collect();
        if pm_images_ref.is_empty() {
            pm_images_ref.push(None);
        }
        let mut nvme_images_ref: Vec<Option<&ComboCrashImage>> =
            nvme_images.iter().map(|img| Some(img)).collect();
        if nvme_images_ref.is_empty() {
            nvme_images_ref.push(None);
        }

        for (pm, nvme) in pm_images_ref.into_iter().cartesian_product(nvme_images_ref) {
            let combo = ComboCrashImage::combine(pm, nvme);
            if fully_persisted_img_hash
                .map(|h| h != combo.hash)
                .unwrap_or(true)
            {
                self.insert_crash_image_metadata(combo);
            }
        }

        Ok(())
    }

    pub fn replay(&mut self) -> Result<(usize, usize, Vec<String>)> {
        use std::collections::hash_map::Entry;

        let mut pmem_current_writes = false;
        let mut nvme_current_writes = false;
        let mut pmem_fences_or_flushes_with_writes: usize = 0;
        let mut nvme_flushes_with_writes: usize = 0;
        let mut last_hypercall_checkpoint: isize = -1;
        let mut pre_failure_success = false;
        let mut checkpoint_ids: HashMap<isize, usize> = HashMap::new();

        let checkpoint_range = self
            .test_config
            .checkpoint_range
            .map(|(start, end)| start..end);
        let within_checkpoint_range = |checkpoint_id| {
            checkpoint_range.is_none()
                || checkpoint_range.as_ref().unwrap().contains(&checkpoint_id)
        };

        // Make sure that PANDA has a boot snapshot for the Reads heuristic.
        if matches!(
            self.generator_options.algorithm,
            CrashImageGenerator::Heuristic
        ) {
            self.ensure_boot_snapshot()?;
        }

        let mut orig_pmem_img = None;
        if self.pmem_file().is_some() {
            let orig_str = self.pmem_file().clone().unwrap();
            orig_pmem_img = Some(File::open(&orig_str)?);
        }

        let nt_crashes: Option<Vec<CrashMetadata>> =
            if let Ok(file) = File::open(self.output_dir.join("nt_crashes.yaml")) {
                writeln!(&self.log, "Applying nt_crashes.yaml")?;
                Some(serde_yaml::from_reader(&file).context("reading nt_crashes.yaml")?)
            } else {
                None
            };

        // unwrap: PMEM size will always fit in u64/usize
        let pmem_image = MemoryImageMmap::new_from_orig(
            &self.output_dir,
            self.vm_config.vm.pmem_len.try_into().unwrap(),
            orig_pmem_img,
        )?;
        let pmem_mem = if self.vm_config.vm.run_on_pmem {
            Some(X86PersistentMemory::new(
                pmem_image,
                self.generator_options.clone(),
                nt_crashes,
            )?)
        } else {
            None
        };
        let nvme_mem = if self.vm_config.vm.run_on_nvme {
            Some(NvmeDevice::new(std::fs::read(
                self.work_dir.nvme_base_image_path(),
            )?))
        } else {
            None
        };
        let mut replayer = MemoryReplayer::new(pmem_mem, nvme_mem, self.output_dir.as_path());

        // grab a reference to the memory so that we can access it while processing the trace
        let replayer_pmem_mem = replayer.pmem_mem.clone();
        let replayer_nvme_device = replayer.nvme_device.clone();

        let trace_file =
            File::open(self.work_dir.trace_path()).context("could not open trace file")?;

        let processed_trace = replayer.process_trace(BufReader::new(trace_file));

        self.timing_start_crash_image_generation = Instant::now();

        for entry in processed_trace {
            let trace_entry = entry?;
            match trace_entry.clone() {
                TraceEntry::Hypercall {
                    id, action, value, ..
                } => match action.as_ref() {
                    "checkpoint" => {
                        last_hypercall_checkpoint = isize::from(value);
                        match checkpoint_ids.entry(last_hypercall_checkpoint) {
                            Entry::Vacant(e) => {
                                e.insert(id);
                            }
                            _ => {
                                bail!("duplicate checkpoint id {}", last_hypercall_checkpoint);
                            }
                        }
                        // Create a single crash image after the checkpoint range to allow checking for SFS.
                        if within_checkpoint_range(last_hypercall_checkpoint)
                            || self.test_config.checkpoint_range.map(|(_start, end)| end)
                                == Some(last_hypercall_checkpoint)
                        {
                            if self.vm_config.vm.run_on_pmem {
                                self.insert_crash_images(
                                    id,
                                    ImageType::Pmem,
                                    &mut replayer_pmem_mem.borrow_mut(),
                                    &mut replayer_nvme_device.borrow_mut(),
                                    last_hypercall_checkpoint,
                                    None,
                                )?;
                            }
                            if self.vm_config.vm.run_on_nvme {
                                self.insert_crash_images(
                                    id,
                                    ImageType::Nvme,
                                    &mut replayer_pmem_mem.borrow_mut(),
                                    &mut replayer_nvme_device.borrow_mut(),
                                    last_hypercall_checkpoint,
                                    None,
                                )?;
                            }
                        }
                    }
                    "success" => {
                        if pre_failure_success {
                            bail!("multiple success hypercalls");
                        }
                        pre_failure_success = true;
                    }
                    _ => {}
                },
                TraceEntry::Pmem { id, event } => match event {
                    PmemTraceEntry::Clflush { metadata, .. }
                    | PmemTraceEntry::Clflushopt { metadata, .. }
                    | PmemTraceEntry::Clwb { metadata, .. } => {
                        if matches!(
                            self.generator_options.algorithm,
                            CrashImageGenerator::FailurePointTree
                        ) {
                            if pmem_current_writes
                                && within_checkpoint_range(last_hypercall_checkpoint)
                            {
                                self.insert_crash_images(
                                    id,
                                    ImageType::Pmem,
                                    &mut replayer_pmem_mem.borrow_mut(),
                                    &mut replayer_nvme_device.borrow_mut(),
                                    last_hypercall_checkpoint,
                                    Some(metadata.kernel_stacktrace),
                                )?;
                                pmem_current_writes = false;
                                pmem_fences_or_flushes_with_writes += 1;
                            }
                        }
                    }
                    PmemTraceEntry::Fence { metadata, .. } => {
                        if pmem_current_writes && within_checkpoint_range(last_hypercall_checkpoint)
                        {
                            self.insert_crash_images(
                                id,
                                ImageType::Pmem,
                                &mut replayer_pmem_mem.borrow_mut(),
                                &mut replayer_nvme_device.borrow_mut(),
                                last_hypercall_checkpoint,
                                Some(metadata.kernel_stacktrace),
                            )?;
                            pmem_current_writes = false;
                            pmem_fences_or_flushes_with_writes += 1;
                        }
                    }
                    PmemTraceEntry::Write { .. } => {
                        pmem_current_writes = true;
                    }
                    PmemTraceEntry::Read { .. } => {}
                    PmemTraceEntry::Wbinvd { .. } => {
                        if within_checkpoint_range(last_hypercall_checkpoint) {
                            panic!("wbinvd should not appear during normal test execution");
                        }
                    }
                },
                TraceEntry::Nvme { event, id } => match event.clone() {
                    NvmeTraceEntry::Read { .. } => {}
                    NvmeTraceEntry::Write { .. } => {
                        nvme_current_writes = true;
                    }
                    NvmeTraceEntry::Flush => {
                        if nvme_current_writes && within_checkpoint_range(last_hypercall_checkpoint)
                        {
                            self.insert_crash_images(
                                id,
                                ImageType::Nvme,
                                &mut replayer_pmem_mem.borrow_mut(),
                                &mut replayer_nvme_device.borrow_mut(),
                                last_hypercall_checkpoint,
                                None,
                            )?;
                            nvme_current_writes = false;
                            nvme_flushes_with_writes += 1;
                        }
                    }
                },
            }
        }

        let index_file = File::create(self.output_dir.join("crash_images").join("index.yaml"))?;
        serde_yaml::to_writer(&index_file, &self.crash_images)
            .context("failed writing crash_images/index.yaml")?;

        for warning in &replayer_pmem_mem.borrow().warnings {
            self.push_warning(warning.trace_id, warning.what);
        }

        // Check that replay was correct by comparing with panda_final.img from the tracer.

        let mut final_images = Vec::new();

        let mut pmem_mem = replayer_pmem_mem.borrow_mut();
        pmem_mem.persist_unpersisted();
        let nvme_device = replayer_nvme_device.borrow();

        if self.qemu_tracer {
            if self.vm_config.vm.run_on_pmem {
                let hash: blake3::Hash = pmem_mem.image.hash().into();
                final_images.push((
                    hash,
                    PathBuf::from_str(self.work_dir.pmem_image_path().as_str()).unwrap(),
                ));
            }
            if self.vm_config.vm.run_on_nvme {
                let hash: blake3::Hash = nvme_device.get_hash();
                final_images.push((
                    hash,
                    PathBuf::from_str(self.work_dir.nvme_image_path().as_str()).unwrap(),
                ));
            }
        } else {
            let hash: blake3::Hash = pmem_mem.image.hash().into();
            final_images.push((
                hash,
                PathBuf::from_str(self.work_dir.panda_final_img_path().as_str()).unwrap(),
            ));
        }

        let mut replay_image_missmatches = Vec::new();

        for (replay_hash, final_path) in final_images {
            if let Ok(mut final_img) = File::open(final_path.clone()) {
                let mut final_mem = Vec::new();
                final_img.read_to_end(&mut final_mem)?;
                let final_hash = blake3::hash(&final_mem);
                if replay_hash != final_hash {
                    if !self.is_json_output {
                        println!(
                            "BUG: replay result does not match {}",
                            final_path.file_name().unwrap().to_str().unwrap()
                        );
                        println!("     replay: {}", replay_hash);
                        println!("     final:  {}", final_hash);
                    } else {
                        replay_image_missmatches.push(format!(
                            "{}:{}",
                            final_path.file_name().unwrap().to_str().unwrap(),
                            final_hash,
                        ));
                        replay_image_missmatches.push(format!(
                            "{}_replay:{}",
                            final_path.file_name().unwrap().to_str().unwrap(),
                            replay_hash
                        ));
                    }
                }
            } else {
                println!(
                    "Warning: could not open {} to check replay correctness",
                    final_path.file_name().unwrap().to_str().unwrap()
                );
            }
        }

        Ok((
            pmem_fences_or_flushes_with_writes,
            nvme_flushes_with_writes,
            replay_image_missmatches,
        ))
    }

    /// Extract the semantic state of each crash image.
    pub async fn extract_semantic_states(
        &mut self,
        pool: &ThreadPool,
        poolguard: &Arc<Semaphore>,
    ) -> Result<()> {
        // Make sure that PANDA has booted the VM before.
        self.ensure_boot_snapshot()?;

        self.timing_start_semantic_state_generation = Instant::now();

        let (tx, rx) = channel();

        let mut states = HashMap::new();
        for (image_hash, image) in &self.crash_images {
            let tx = tx.clone();
            let localguard = poolguard.clone();
            let permit = localguard.acquire_owned().await.unwrap();

            let crashimage_hash = image_hash.clone();

            if self.qemu_tracer {
                let state_work_dir = self.crash_image_state_dir(&image.hash);
                let vm_config_path = self.vm_config_path.clone();
                let vm_config = self.vm_config.clone();
                let test_config = self.test_config.clone();
                let is_json = self.is_json_output;

                let pmem_img_path = if self.vm_config.vm.run_on_pmem {
                    Some(
                        self.crash_image_path(
                            &image_hash.get_pmem_hash().unwrap(),
                            ImageType::Pmem,
                        )
                        .to_str()
                        .unwrap()
                        .to_string(),
                    )
                } else {
                    None
                };
                let nvme_img_path = if self.vm_config.vm.run_on_nvme {
                    Some(
                        self.crash_image_path(
                            &image_hash.get_nvme_hash().unwrap(),
                            ImageType::Nvme,
                        )
                        .to_str()
                        .unwrap()
                        .to_string(),
                    )
                } else {
                    None
                };

                pool.spawn_ok(async move {
                    let out: Result<(SemanticState, Option<TempDir>)> = run_qemu_state_extractor(
                        state_work_dir,
                        vm_config_path,
                        vm_config,
                        test_config,
                        pmem_img_path,
                        nvme_img_path,
                        is_json,
                        crashimage_hash,
                    );

                    tx.send((crashimage_hash, out)).expect("failed!");
                    drop(permit);
                });
            } else {
                let tmp_image = create_tmp_image(self.output_dir.join("img.qcow2"))?;
                let (state_file_path, trace_path, child, covext_dir) =
                    self.run_panda_state_extractor(image, tmp_image.path())?;

                pool.spawn_ok(async move {
                    let out: Result<(SemanticState, Option<TempDir>)> =
                        finish_panda_state_extractor(
                            state_file_path,
                            trace_path,
                            child,
                            covext_dir,
                            tmp_image,
                        );

                    tx.send((crashimage_hash, out)).expect("failed!");
                    drop(permit);
                });
            };
        }

        for (image_hash, out) in rx.iter().take(self.crash_images.len()) {
            let (state, covext) = out?;

            self.finish_covext(covext)?;

            if !state.successful {
                self.failed_recovery_count += 1;
            }

            states
                .entry(state.hash)
                .or_insert(state)
                .originating_images
                .push(image_hash);
        }

        // copy unique semantic states
        for (state_hash, state) in &states {
            std::fs::copy(
                self.crash_image_state_path(&state.originating_images[0], "state.txt"),
                self.semantic_state_path(state_hash),
            )?;
        }
        let index_file = File::create(self.output_dir.join("semantic_states").join("index.yaml"))?;
        serde_yaml::to_writer(&index_file, &states)
            .context("failed writing semantic_states/index.yaml")?;

        self.semantic_states = states;
        self.timing_end_semantic_state_generation = Instant::now();
        Ok(())
    }

    pub fn get_failed_recovery_count(&self) -> usize {
        self.failed_recovery_count
    }

    pub fn get_timing_trace(&self) -> Instant {
        self.timing_start_trace
    }

    pub fn get_timing_start_crash_image_generation(&self) -> Instant {
        self.timing_start_crash_image_generation
    }

    pub fn get_timing_start_semantic_state_generation(&self) -> Instant {
        self.timing_start_semantic_state_generation
    }

    pub fn get_timing_end_semantic_state_generation(&self) -> Instant {
        self.timing_end_semantic_state_generation
    }

    pub fn merge_cov_files(&self) -> Result<()> {
        match &self.cov_dir {
            None => Ok(()),
            Some(dir) => {
                merge_cov(dir, &self.output_dir.join("gcov"))?;

                Ok(())
            }
        }
    }

    /// Add a warning at the specified trace id.
    fn push_warning(&mut self, trace_id: usize, warning: WarningType) {
        self.warnings
            .entry(warning)
            .or_insert_with(|| Vec::new())
            .push(trace_id);
    }
}

fn create_tmp_image(from: PathBuf) -> Result<tempfile::NamedTempFile> {
    let to = tempfile::NamedTempFile::new()?;
    std::fs::copy(from, &to)?;
    return Ok(to);
}

fn run_qemu_state_extractor(
    state_work_dir: PathBuf,
    vm_config_path: PathBuf,
    vm_config: Config,
    test_config: Test,
    pmem_img_path: Option<String>,
    nvme_img_path: Option<String>,
    is_json: bool,
    hash: ComboCrashImageHash,
) -> Result<(SemanticState, Option<TempDir>)> {
    let state_file_path = state_work_dir.join("state.txt");
    let work_dir = WorkDir::new(&state_work_dir.to_str().unwrap().to_string());

    let trace_ret = trace_vm(
        work_dir.clone(),
        &vm_config_path,
        vm_config,
        test_config,
        is_json,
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
        if !is_json {
            // Ignore errors here, state extraction will most likely also fail later on.
            println!("Recovery for crash image {} failed", &hash);
        }
        b"FAILED"
    };

    std::fs::write(state_file_path.clone(), state_dump).expect("could not write state dump");

    finish_state_extractor(
        state_file_path,
        ExitStatus::from_raw(status_code),
        work_dir.trace_path().into(),
        None,
    )
}

fn finish_panda_state_extractor(
    state_file_path: PathBuf,
    trace_path: PathBuf,
    mut child: std::process::Child,
    covext: Option<TempDir>,
    tmp_image: NamedTempFile,
) -> Result<(SemanticState, Option<TempDir>)> {
    let status = child.wait()?;
    tmp_image.close()?;

    finish_state_extractor(state_file_path, status, trace_path, covext)
}

fn finish_state_extractor(
    state_file_path: PathBuf,
    status: ExitStatus,
    trace_path: PathBuf,
    covext: Option<TempDir>,
) -> Result<(SemanticState, Option<TempDir>)> {
    let hash = SemanticStateHash::new(blake3::hash(&std::fs::read(&state_file_path)?));

    if !status.success() {
        bail!("semantic state extraction failed with status {}", status);
    }

    let mut successful = false;
    for entry in trace::parse_trace_file_bin(BufReader::new(
        File::open(&trace_path).context("could not open trace output file")?,
    )) {
        match entry? {
            TraceEntry::Hypercall { action, .. } if action == "success" => {
                successful = true;
            }
            _ => {}
        }
    }
    Ok((
        SemanticState {
            hash,
            successful,
            // note: creating an empty Vec does not allocate
            originating_images: Vec::new(),
        },
        covext,
    ))
}

pub fn cmd_cpy(from: &Path, to: &Path) -> Result<()> {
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

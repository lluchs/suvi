use anyhow::{bail, Context, Result};
use colored::Colorize;
use itertools::Itertools;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Display;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::Command;
use vinter_common::{
    config::Test, ComboCrashImage, ComboCrashImageHash, CrashMetadata, IncludeNT,
    PMCrashPersistenceType, SemanticState, SemanticStateHash,
};

fn diff(file1: &Path, file2: &Path) {
    let status = Command::new("diff")
        .arg("-a")
        .arg("-u1")
        .arg("--color")
        .arg("--")
        .arg(file1)
        .arg(file2)
        .status()
        .expect("Failed to run diff");
    if status.code().map(|c| c > 1).unwrap_or(true) {
        println!("{}: diff {:?} {:?}", status, file1, file2);
    }
}

fn print_diffs_first(mut files: impl Iterator<Item = PathBuf>) {
    let first = files.next().unwrap();
    files.for_each(|f| diff(&first, &f));
}

fn print_diffs_consecutive(mut files: impl Iterator<Item = PathBuf>) {
    let mut prev = files.next().unwrap();
    files.for_each(|f| {
        diff(&prev, &f);
        prev = f;
    });
}

pub struct CheckpointAnalysis<'a> {
    analyzer: &'a ResultAnalyzer,
    pub checkpoints: Vec<CheckpointSummary>,
}

#[derive(Clone, Debug)]
pub struct CheckpointFence {
    fence_id: usize,
    states: BTreeSet<SemanticStateHash>,
    dirty_lines: BTreeSet<usize>,
}

/// Analysis result for one checkpoint.
#[derive(Debug)]
pub struct CheckpointSummary {
    pub checkpoint_id: isize,
    pub state_hashes: Vec<SemanticStateHash>,
    pub final_states: BTreeSet<SemanticStateHash>,
    pub final_fence: CheckpointFence,
    pub prev_fence: CheckpointFence,
    pub has_fully_persisted: HashSet<SemanticStateHash>,
}

/// Analysis result for NT-dependent states.
pub struct NtAnalysis<'a> {
    analyzer: &'a ResultAnalyzer,
    pub dependent_states: Vec<NtDependent>,
}

#[derive(Debug)]
pub struct NtDependent {
    pub state_hash: SemanticStateHash,
    pub crashes: Vec<CrashMetadata>,
    pub other_states_at_fences: BTreeMap<usize, Vec<SemanticStateHash>>,
}

pub struct ResultAnalyzer {
    results_path: PathBuf,
    test_name: String,
    test: Test,
    crash_images: HashMap<ComboCrashImageHash, ComboCrashImage>,
    semantic_states: HashMap<SemanticStateHash, SemanticState>,
    sorted_states: Vec<SemanticState>,
    state_rename: HashMap<SemanticStateHash, String>,
}

impl ResultAnalyzer {
    pub fn new(results_path: PathBuf) -> Result<Self> {
        let test_name = results_path
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        let test_file_path = results_path.join(format!("{}.yaml", test_name));
        if !test_file_path.exists() {
            bail!("No test file found. Aborting!");
        }

        let test_file = File::open(test_file_path).expect("Unable to read test file");
        // read the whole file
        let test: Test = serde_yaml::from_reader(&test_file).expect("Unable to parse test_file");

        let crash_images_path = results_path.join("crash_images/index.yaml");
        if !crash_images_path.exists() {
            bail!("No crash_images index file found. Aborting!");
        }

        let crash_images_file =
            File::open(crash_images_path).expect("Unable to read crash_images index file");
        let crash_images: HashMap<ComboCrashImageHash, ComboCrashImage> =
            serde_yaml::from_reader(&crash_images_file)
                .expect("Unable to parse crash_images/index.yaml");

        let semantic_states_path = results_path.join("semantic_states/index.yaml");
        if !semantic_states_path.exists() {
            bail!("No semantic_states index file found. Aborting!");
        }

        let semantic_states_file =
            File::open(semantic_states_path).expect("Unable to read semantic_states index file");
        let semantic_states: HashMap<SemanticStateHash, SemanticState> =
            serde_yaml::from_reader(&semantic_states_file)
                .expect("Unable to parse semantic_states/index.yaml");
        let sorted_states = {
            let mut state_vec: Vec<SemanticState> = semantic_states.values().cloned().collect();
            state_vec.sort_by(order_semantic_states(&crash_images));
            state_vec
        };

        Ok(ResultAnalyzer {
            results_path,
            test_name,
            test,
            crash_images,
            semantic_states,
            sorted_states,
            state_rename: HashMap::new(),
        })
    }

    pub fn analyze_checkpoints(&self) -> CheckpointAnalysis<'_> {
        let (start, end) = self.test.checkpoint_range.unwrap();
        let mut checkpoint_states: BTreeMap<isize, BTreeSet<SemanticStateHash>> = BTreeMap::new();
        let mut checkpoint_first_fence: HashMap<isize, CheckpointFence> = HashMap::new();
        let mut state_has_fully_persisted: HashSet<SemanticStateHash> = HashSet::new();

        // populate the raw maps
        for state in &self.sorted_states {
            for img in &state.originating_images {
                for crash in &self.crash_images[img].originating_crashes {
                    if matches!(
                        crash.pm_persistence_type,
                        PMCrashPersistenceType::FullyPersisted { .. }
                    ) {
                        state_has_fully_persisted.insert(state.hash.clone());
                    }
                    let cp = crash.checkpoint_id;
                    checkpoint_states
                        .entry(cp)
                        .or_default()
                        .insert(state.hash.clone());
                    let f = &mut checkpoint_first_fence;
                    if f.get(&cp)
                        .map(|s| s.fence_id > crash.fence_id)
                        .unwrap_or(true)
                    {
                        f.insert(
                            cp,
                            CheckpointFence {
                                fence_id: crash.fence_id,
                                states: BTreeSet::new(),
                                dirty_lines: BTreeSet::new(),
                            },
                        );
                    }
                    let fence = f.get_mut(&cp).unwrap();
                    if fence.fence_id == crash.fence_id {
                        fence.states.insert(state.hash.clone());
                        if let PMCrashPersistenceType::FullyPersisted {
                            persisted_lines, ..
                        } = &crash.pm_persistence_type
                        {
                            fence.dirty_lines.extend(persisted_lines);
                        }
                    }
                }
            }
        }

        // build the summary objects
        let mut summaries = Vec::new();
        for (cp, states) in checkpoint_states {
            if cp < start || cp >= end {
                continue;
            }
            let next_fence = match checkpoint_first_fence.get(&(cp + 1)) {
                Some(f) => f,
                None => continue,
            };
            let prev_fence = &checkpoint_first_fence[&cp];

            // make sure the final states are also in the current list
            let mut state_hashes: Vec<_> = states.iter().cloned().collect();
            for fs in &next_fence.states {
                if !state_hashes.contains(fs) {
                    state_hashes.push(fs.clone());
                }
            }
            let cmp = order_semantic_states(&self.crash_images);
            state_hashes.sort_by(|a, b| cmp(&self.semantic_states[a], &self.semantic_states[b]));

            summaries.push(CheckpointSummary {
                checkpoint_id: cp,
                state_hashes,
                final_states: next_fence.states.clone(),
                final_fence: next_fence.clone(),
                prev_fence: prev_fence.clone(),
                has_fully_persisted: state_has_fully_persisted.clone(),
            });
        }
        CheckpointAnalysis {
            analyzer: self,
            checkpoints: summaries,
        }
    }

    pub fn analyze_nt(&self) -> NtAnalysis<'_> {
        let dependent_states = self
            .find_nt_dependent_states()
            .into_iter()
            .map(|(state, crashes)| {
                let fences = crashes.iter().map(|c| c.fence_id).collect::<HashSet<_>>();
                let mut other_states_at_fences = BTreeMap::new();
                for &f in &fences {
                    let others = self
                        .semantic_states
                        .values()
                        .filter(|s| s.hash != state.hash)
                        .filter(|s| {
                            s.originating_images.iter().any(|img| {
                                self.crash_images[img]
                                    .originating_crashes
                                    .iter()
                                    .any(|c| c.fence_id == f)
                            })
                        })
                        .map(|s| s.hash.clone())
                        .collect();
                    other_states_at_fences.insert(f, others);
                }
                NtDependent {
                    state_hash: state.hash.clone(),
                    crashes: crashes.into_iter().cloned().collect(),
                    other_states_at_fences,
                }
            })
            .collect();
        NtAnalysis {
            analyzer: self,
            dependent_states,
        }
    }

    fn find_nt_dependent_states(&self) -> Vec<(&SemanticState, Vec<&CrashMetadata>)> {
        self.semantic_states
            .values()
            .filter_map(|state| {
                // Collect all crashes for this state, sorted by fence id.
                let crashes: Vec<&CrashMetadata> = state
                    .originating_images
                    .iter()
                    .flat_map(|image| self.crash_images[image].originating_crashes.iter())
                    .sorted_by_key(|crash| crash.fence_id)
                    .collect();
                // Create chunks per fence id and look for NT-only chunks.
                let all_nt_crashes: Vec<&CrashMetadata> = crashes
                    .iter()
                    .chunk_by(|crash| crash.fence_id)
                    .into_iter()
                    .map(|(_, chunk)| chunk.copied().collect::<Vec<&CrashMetadata>>())
                    .filter(|chunk| {
                        chunk.iter().all(|crash| match crash.pm_persistence_type {
                            PMCrashPersistenceType::FullyPersisted { ref include_nt, .. }
                            | PMCrashPersistenceType::StrictSubsetPersisted {
                                ref include_nt,
                                ..
                            } => {
                                matches!(include_nt, IncludeNT::Partial { .. } | IncludeNT::Full)
                            }
                            _ => false,
                        })
                    })
                    .flatten()
                    .collect();
                if all_nt_crashes.is_empty() {
                    None
                } else {
                    Some((state, all_nt_crashes))
                }
            })
            .collect()
    }

    fn format_state_hash(&self, state: &SemanticStateHash) -> String {
        if let Some(rename) = self.state_rename.get(state) {
            rename.clone()
        } else {
            state.get_hash().to_string()
        }
    }

    fn sorted_semantic_state_paths<'a>(
        &'a self,
        hashes: impl Iterator<Item = &'a SemanticStateHash>,
    ) -> impl Iterator<Item = PathBuf> + 'a {
        let cmp = order_semantic_states(&self.crash_images);
        let mut states: Vec<&SemanticState> = hashes.map(|h| &self.semantic_states[&h]).collect();
        states.sort_by(|a, b| cmp(a, b));
        states.into_iter().map(move |s| {
            self.results_path.join("semantic_states").join(format!(
                "{}.txt",
                if let Some(rename) = self.state_rename.get(&s.hash) {
                    rename.clone()
                } else {
                    s.hash.to_string()
                }
            ))
        })
    }

    pub fn rename_states(&mut self) -> Result<()> {
        let width = self.semantic_states.len().checked_ilog10().unwrap_or(0) as usize + 1;
        let mut checkpoint = -1isize;
        let mut ctr = 0usize;
        for state in &self.sorted_states {
            let image = earliest_crash_image(&self.crash_images, state);
            let crash = earliest_crash(image);
            if crash.checkpoint_id != checkpoint {
                checkpoint = crash.checkpoint_id;
                ctr = 0;
            }
            let name = format!("c{}s{:0width$}", checkpoint, ctr, width = width);
            ctr += 1;
            let link_name = self
                .results_path
                .join("semantic_states")
                .join(format!("{}.txt", &name));
            if link_name.is_symlink() {
                std::fs::remove_file(&link_name).context("could not remove old state symlink")?;
            }
            std::os::unix::fs::symlink(
                format!("{}.txt", state.hash.get_hash().to_string()),
                &link_name,
            )
            .context("could not create new state symlink")?;
            self.state_rename.insert(state.hash.clone(), name);
        }
        Ok(())
    }

    pub fn test_name(&self) -> &str {
        &self.test_name
    }

    pub fn print_header(&self) {
        println!("{} {}", "Test:".bold(), self.test_name.bold());
        println!();
        println!(
            "Command: {}",
            self.test
                .trace_cmd_suffix
                .split("hypercall checkpoint ")
                .skip_while(|part| part.is_empty())
                .enumerate()
                .map(|(i, part)| format!(
                    "{}hypercall checkpoint {}",
                    if i > 0 { "         " } else { "" },
                    part
                ))
                .collect::<Vec<String>>()
                .join("\n")
        );
    }

    pub fn print_origins(&self) {
        for state in &self.sorted_states {
            let mut fences: BTreeMap<usize, &CrashMetadata> = BTreeMap::new();
            for image_hash in &state.originating_images {
                for crash in &self.crash_images[image_hash].originating_crashes {
                    let entry = fences.entry(crash.fence_id).or_insert(crash);
                    // Choose "best" image type: Full > Nothing > rest
                    match crash.pm_persistence_type {
                        PMCrashPersistenceType::FullyPersisted { .. } => *entry = crash,
                        PMCrashPersistenceType::NothingPersisted { .. } => {
                            match entry.pm_persistence_type {
                                PMCrashPersistenceType::FullyPersisted { .. } => {}
                                _ => *entry = crash,
                            }
                        }
                        _ => {}
                    }
                }
            }

            println!("{} at fences:", self.format_state_hash(&state.hash).bold());
            for (fence, crash) in fences {
                print!("  ");
                let fence_str = format!("{}", fence);
                match crash.pm_persistence_type {
                    PMCrashPersistenceType::FullyPersisted { .. } => {
                        println!("{}", fence_str.green())
                    }
                    PMCrashPersistenceType::StrictSubsetPersisted {
                        ref dirty_lines, ..
                    } => {
                        println!(
                            "{} (dirty lines: {})",
                            fence_str.purple(),
                            dirty_lines.iter().join(", ")
                        )
                    }
                    PMCrashPersistenceType::NothingPersisted | PMCrashPersistenceType::None => {
                        println!("{}", fence_str.normal())
                    }
                    PMCrashPersistenceType::NoWrites => {
                        println!("{} (no writes)", fence_str.white())
                    }
                }
            }
        }
    }
}

struct CheckpointSummaryFormatter<'a> {
    summary: &'a CheckpointSummary,
    analyzer: &'a ResultAnalyzer,
}

impl<'a> Display for CheckpointSummaryFormatter<'a> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let verbose = f.alternate();
        let format_state = |h: &SemanticStateHash| {
            if self.summary.has_fully_persisted.contains(h) {
                self.analyzer.format_state_hash(h).green()
            } else {
                self.analyzer.format_state_hash(h).magenta()
            }
        };

        writeln!(
            f,
            "\nCheckpoint {} -> {}:",
            self.summary.checkpoint_id,
            self.summary.checkpoint_id + 1
        )?;
        if verbose {
            writeln!(
                f,
                "{}",
                format!(
                    "Trace entries {} -> {}",
                    self.summary.prev_fence.fence_id, self.summary.final_fence.fence_id
                )
                .white()
            )?;
        }
        writeln!(
            f,
            "{} states: {}",
            self.summary.state_hashes.len(),
            self.summary
                .state_hashes
                .iter()
                .map(|h| format_state(h))
                .join(", ")
        )?;

        let final_cnt = self.summary.final_states.len();
        if final_cnt > 1 {
            writeln!(
                f,
                "{} {} {}",
                final_cnt.to_string().red(),
                "final states:".red(),
                self.summary
                    .final_states
                    .iter()
                    .map(|h| format_state(h))
                    .join(", ")
            )?;
            if verbose {
                writeln!(
                    f,
                    "{}",
                    format!(
                        "Dirty cache lines at checkpoint: {}",
                        self.summary.final_fence.dirty_lines.iter().join(", ")
                    )
                    .white()
                )?;
            }
        } else {
            writeln!(
                f,
                "{} {}",
                "Single final state:".green(),
                format_state(self.summary.final_states.first().unwrap()).green()
            )?;
        }

        if self.summary.state_hashes.len() <= 2 {
            if final_cnt > 1 {
                writeln!(f, "{}", "(atomic)".yellow())?;
            } else {
                writeln!(f, "{}", "atomic".green())?;
            };
        } else {
            writeln!(f, "{}", "not atomic".red())?;
        }
        Ok(())
    }
}

impl CheckpointSummary {
    pub fn single_final_state(&self) -> bool {
        self.final_states.len() == 1
    }

    pub fn atomic(&self) -> bool {
        self.state_hashes.len() <= 2
    }
}

impl<'a> CheckpointAnalysis<'a> {
    /// Are all checkpoints single final state and atomic?
    pub fn ok(&self) -> bool {
        self.checkpoints
            .iter()
            .all(|c| c.single_final_state() && c.atomic())
    }

    pub fn print(&self, diff: bool, verbose: bool) -> Result<()> {
        for summary in &self.checkpoints {
            let fmt = CheckpointSummaryFormatter {
                summary,
                analyzer: self.analyzer,
            };
            if verbose {
                print!("{:#}", fmt);
            } else {
                print!("{}", fmt);
            }
            if diff && summary.final_states.len() > 1 {
                print_diffs_first(
                    self.analyzer
                        .sorted_semantic_state_paths(summary.final_states.iter()),
                );
            }
            if diff && summary.state_hashes.len() > 2 {
                print_diffs_consecutive(
                    self.analyzer
                        .sorted_semantic_state_paths(summary.state_hashes.iter()),
                );
            }
        }
        Ok(())
    }
}

impl<'a> Display for NtAnalysis<'a> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let verbose = f.alternate();
        writeln!(
            f,
            "{}",
            if self.dependent_states.is_empty() {
                format!("{} NT-dependent states", self.dependent_states.len()).green()
            } else {
                format!("{} NT-dependent states", self.dependent_states.len()).yellow()
            }
        )?;

        for dep in &self.dependent_states {
            writeln!(f, "{}", self.analyzer.format_state_hash(&dep.state_hash))?;
            if verbose {
                writeln!(f, " └ with crashes at:")?;
                for crash in &dep.crashes {
                    writeln!(
                        f,
                        "    - fence {} {:?}",
                        crash.fence_id, crash.pm_persistence_type
                    )?;
                }
            }
            for (fence, others) in &dep.other_states_at_fences {
                writeln!(
                    f,
                    " └ other states at fence {}: {}",
                    fence,
                    others
                        .iter()
                        .map(|h| self.analyzer.format_state_hash(h))
                        .join(", ")
                )?;
            }
        }
        Ok(())
    }
}

impl<'a> NtAnalysis<'a> {
    pub fn print(&self, verbose: bool) {
        if verbose {
            print!("{:#}", self);
        } else {
            print!("{}", self);
        }
    }

    /// Is the result good (i.e., no NT-dependend states)?
    pub fn ok(&self) -> bool {
        self.dependent_states.is_empty()
    }

    /// Write nt_crashes.yaml
    pub fn write_result(&self) -> Result<()> {
        let crashes: Vec<&CrashMetadata> = self
            .dependent_states
            .iter()
            .flat_map(|d| d.crashes.iter())
            .collect();
        let file = File::create(self.analyzer.results_path.join("nt_crashes.yaml"))
            .context("could not create nt_crashes.yaml")?;
        serde_yaml::to_writer(&file, &crashes).context("failed writing nt_crashes.yaml")?;
        Ok(())
    }
}

fn earliest_crash(crash_image: &ComboCrashImage) -> &CrashMetadata {
    crash_image.originating_crashes.iter().min().unwrap()
}

fn order_crash_images(a: &ComboCrashImage, b: &ComboCrashImage) -> std::cmp::Ordering {
    earliest_crash(a).cmp(earliest_crash(b))
}

fn order_semantic_states<'a>(
    crash_images: &'a HashMap<ComboCrashImageHash, ComboCrashImage>,
) -> impl Fn(&SemanticState, &SemanticState) -> Ordering + 'a {
    move |a, b| {
        let img_a = earliest_crash_image(crash_images, a);
        let img_b = earliest_crash_image(crash_images, b);
        order_crash_images(img_a, img_b)
    }
}

fn earliest_crash_image<'a>(
    crash_images: &'a HashMap<ComboCrashImageHash, ComboCrashImage>,
    state: &SemanticState,
) -> &'a ComboCrashImage {
    state
        .originating_images
        .iter()
        .map(|h| &crash_images[h])
        .min_by(|a, b| order_crash_images(a, b))
        .unwrap()
}
